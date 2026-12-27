//! Storage layer for `/nir` daily logs, SQLite FTS5 checkpoint recall, and session config.

use anyhow::{Context, Result};
use chrono::{NaiveDate, Utc};
use log;
use rand::{Rng, distributions::Alphanumeric};
use serde::{Deserialize, Serialize};
use sqlez::connection::Connection;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct LogEntry {
    pub id: String,
    pub timestamp: String,
    pub content: String,
}

static DB_CACHE: OnceLock<Mutex<Option<(PathBuf, Connection)>>> = OnceLock::new();
static LOG_FILE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn resolve_home_dir() -> PathBuf {
    if cfg!(windows) {
        if let Ok(path) = std::env::var("APPDATA") {
            return PathBuf::from(path);
        }
    }
    if let Ok(path) = std::env::var("HOME") {
        return PathBuf::from(path);
    }
    if let Ok(path) = std::env::var("USERPROFILE") {
        return PathBuf::from(path);
    }
    PathBuf::from(".")
}

pub fn is_valid_iso_date(date: &str) -> bool {
    let bytes = date.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
        && NaiveDate::parse_from_str(date, "%Y-%m-%d").is_ok()
}

pub fn atomic_write(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).context("Failed to create parent directory")?;
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp_path = path.with_file_name(format!(
        ".{file_name}.{}.{stamp}.{seq}.tmp",
        std::process::id()
    ));
    if let Err(err) = fs::write(&tmp_path, content.as_bytes()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err)
            .with_context(|| format!("Failed to write temp file at {}", tmp_path.display()));
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!("Failed to rename {} -> {}", tmp_path.display(), path.display())
        });
    }
    Ok(())
}

pub fn get_brain_dir() -> Result<PathBuf> {
    let mut path = resolve_home_dir();
    path.push(".nir");
    path.push("brain");
    fs::create_dir_all(&path).context("Failed to create brain directory")?;
    Ok(path)
}

pub fn get_logs_dir() -> Result<PathBuf> {
    let mut path = get_brain_dir()?;
    path.push("logs");
    fs::create_dir_all(&path).context("Failed to create logs directory")?;
    Ok(path)
}

pub fn get_state_db_path() -> Result<PathBuf> {
    let mut path = get_brain_dir()?;
    path.push("state.db");
    Ok(path)
}

pub fn get_memory_dir() -> Result<PathBuf> {
    let mut path = get_brain_dir()?;
    path.push("memory");
    fs::create_dir_all(&path).context("Failed to create memory directory")?;
    Ok(path)
}

fn build_entry_id(now: chrono::DateTime<Utc>) -> (String, String) {
    let date_str = now.format("%Y-%m-%d").to_string();
    let compact = now.format("%Y%m%d%H%M%S").to_string();
    let random: String = rand::thread_rng()
        .sample_iter(&Alphanumeric)
        .take(4)
        .map(char::from)
        .collect::<String>()
        .to_lowercase();
    (format!("{date_str}-{compact}-{random}"), date_str)
}

fn append_daily_log_with_id(
    date_str: &str,
    time_str: &str,
    entry_id: &str,
    content: &str,
) -> Result<()> {
    let _guard = LOG_FILE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let logs_dir = get_logs_dir()?;
    let file_path = logs_dir.join(format!("{date_str}.md"));

    let file_exists = file_path.exists();
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file_path)
        .context("Failed to open daily log file")?;

    if !file_exists {
        writeln!(file, "# Daily Log - {date_str}\n")?;
    }

    writeln!(file, "[{time_str}] | ID:{entry_id} | {}", content.trim())?;
    Ok(())
}

pub fn write_daily_log(content: &str) -> Result<String> {
    let now = Utc::now();
    let (entry_id, date_str) = build_entry_id(now);
    let time_str = now.format("%H:%M:%S").to_string();
    append_daily_log_with_id(&date_str, &time_str, &entry_id, content)?;
    Ok(entry_id)
}

/// Inserts a checkpoint into SQLite and appends to the daily markdown log.
/// If the markdown append fails, attempts a compensating delete of the DB row.
/// Returns `Ok(None)` when session history is disabled.
pub fn record_task_completion(summary: &str) -> Result<Option<String>> {
    if !load_session_config().enabled {
        return Ok(None);
    }

    let trimmed = summary.trim();
    if trimmed.is_empty() {
        return Err(anyhow::anyhow!("Task summary must not be empty"));
    }

    let now = Utc::now();
    let (entry_id, date_str) = build_entry_id(now);
    let time_str = now.format("%H:%M:%S").to_string();
    let database_path = get_state_db_path().context("Failed to resolve state database path")?;

    let checkpoint = CheckPointRecord {
        id: entry_id.clone(),
        timestamp: now.timestamp(),
        category: "task_completion".to_string(),
        summary: trimmed.to_string(),
        tags: String::new(),
        error_recovery: false,
    };

    with_cached_connection(&database_path, |connection| {
        insert_checkpoint(connection, &checkpoint)
    })
    .context("Failed to write checkpoint to FTS5 index")?;

    let log_line = format!("Completed Task: {trimmed}");
    if let Err(err) = append_daily_log_with_id(&date_str, &time_str, &entry_id, &log_line) {
        if let Err(rollback_err) = with_cached_connection(&database_path, |connection| {
            delete_checkpoint_row(connection, &entry_id).map(|_| ())
        }) {
            log::warn!(
                "Failed to roll back checkpoint '{entry_id}' after log write error: {rollback_err:#}"
            );
        }
        return Err(err);
    }

    Ok(Some(entry_id))
}

pub fn read_daily_log(date_str: &str, contains_query: Option<&str>) -> Result<Vec<LogEntry>> {
    if !is_valid_iso_date(date_str) {
        return Err(anyhow::anyhow!(
            "Invalid date '{date_str}': expected YYYY-MM-DD"
        ));
    }
    let logs_dir = get_logs_dir()?;
    let file_path = logs_dir.join(format!("{date_str}.md"));

    if !file_path.exists() {
        return Ok(Vec::new());
    }

    let raw_content = fs::read_to_string(&file_path)
        .with_context(|| format!("Failed to read daily log {}", file_path.display()))?;

    let query = contains_query.map(|q| q.to_lowercase());
    let mut entries = Vec::new();

    for line in raw_content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        if let Some(with_id) = parse_line_entry(trimmed) {
            if let Some(ref q) = query {
                if !with_id.content.to_lowercase().contains(q) {
                    continue;
                }
            }
            entries.push(with_id);
        }
    }

    Ok(entries)
}

fn parse_line_entry(line: &str) -> Option<LogEntry> {
    if !line.starts_with('[') {
        return None;
    }

    let close_bracket = line.find(']')?;
    let timestamp = line[1..close_bracket].to_string();

    let id_marker = line.find("ID:")?;
    let remaining = &line[id_marker + 3..];

    let pipe_index = remaining.find('|')?;
    let id = remaining[..pipe_index].trim().to_string();
    let content = remaining[pipe_index + 1..].trim().to_string();

    Some(LogEntry {
        id,
        timestamp,
        content,
    })
}

fn scan_logs_dir(dir: &Path, seen: &mut std::collections::BTreeSet<String>) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() && path.extension().map_or(false, |ext| ext == "md") {
                if let Some(filename) = path.file_name().and_then(|f| f.to_str()) {
                    seen.insert(filename.to_string());
                }
            }
        }
    }
}

pub fn list_log_files() -> Result<Vec<String>> {
    let mut seen = std::collections::BTreeSet::new();
    scan_logs_dir(&get_logs_dir()?, &mut seen);
    let mut files: Vec<String> = seen.into_iter().collect();
    files.sort_by(|a, b| b.cmp(a));
    Ok(files)
}

fn delete_checkpoint_row(connection: &Connection, target_id: &str) -> Result<bool> {
    connection
        .with_savepoint("delete_checkpoint", || {
            let count = connection
                .select_bound::<&str, i32>("SELECT COUNT(*) FROM checkpoints WHERE id = ?")
                .context("Failed to prepare checkpoint count statement")?(target_id)
                .context("Failed to query checkpoint count")?
                .first()
                .copied()
                .unwrap_or(0);

            if count == 0 {
                return Ok(false);
            }

            connection
                .exec_bound(
                    "DELETE FROM checkpoints_fts WHERE rowid IN \
                     (SELECT rowid FROM checkpoints WHERE id = ?)",
                )
                .context("Failed to prepare FTS5 delete statement")?(target_id)
                .context("Failed to delete checkpoint from FTS5 index")?;

            connection
                .exec_bound("DELETE FROM checkpoints WHERE id = ?")
                .context("Failed to prepare checkpoint delete statement")?(target_id)
                .context("Failed to delete checkpoint row")?;

            Ok(true)
        })
        .context("Failed to commit checkpoint delete transaction")
}

/// Removes a log entry by date and ID from both the markdown log and SQLite index.
/// Propagates SQLite failures instead of reporting success when FTS5 stays stale.
pub fn delete_log_entry(date_str: &str, target_id: &str) -> Result<bool> {
    if !is_valid_iso_date(date_str) {
        return Err(anyhow::anyhow!(
            "Invalid date '{date_str}': expected YYYY-MM-DD"
        ));
    }
    let target_id = target_id.trim();
    if target_id.is_empty() {
        return Err(anyhow::anyhow!("entry_id must not be empty"));
    }

    let removed_from_md = {
        let _guard = LOG_FILE_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let logs_dir = get_logs_dir()?;
        let file_path = logs_dir.join(format!("{date_str}.md"));
        if file_path.exists() {
            let raw_content = fs::read_to_string(&file_path)
                .with_context(|| format!("Failed to read daily log {}", file_path.display()))?;
            let mut updated_lines = Vec::new();
            let mut removed = false;
            for line in raw_content.lines() {
                if let Some(entry) = parse_line_entry(line.trim()) {
                    if entry.id == target_id {
                        removed = true;
                        continue;
                    }
                }
                updated_lines.push(line);
            }
            if removed {
                let mut output = updated_lines.join("\n");
                if !output.is_empty() {
                    output.push('\n');
                }
                atomic_write(&file_path, &output)?;
            }
            removed
        } else {
            false
        }
    };

    let db_path = get_state_db_path().context("Failed to resolve state database path")?;
    let removed_from_db = with_cached_connection(&db_path, |connection| {
        delete_checkpoint_row(connection, target_id)
    })
    .with_context(|| {
        if removed_from_md {
            format!(
                "Removed '{target_id}' from {date_str}.md, but failed to remove it from SQLite"
            )
        } else {
            format!("Failed to delete checkpoint '{target_id}' from SQLite")
        }
    })?;

    Ok(removed_from_md || removed_from_db)
}

/// Drops the cached SQLite handle before deleting `state.db` and WAL sidecars.
pub fn reset_state_db() -> Result<()> {
    let db_path = get_state_db_path().context("Failed to resolve state database path")?;
    let cache = DB_CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    *guard = None;

    for candidate in [
        db_path.clone(),
        db_path.with_extension("db-wal"),
        db_path.with_extension("db-shm"),
    ] {
        if let Err(err) = fs::remove_file(&candidate) {
            if err.kind() != std::io::ErrorKind::NotFound {
                return Err(err)
                    .with_context(|| format!("Failed to remove {}", candidate.display()));
            }
        }
    }

    Ok(())
}

// =============================================================================
// SQLite storage layer (state.db at ~/.nir/brain/state.db)
// =============================================================================

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CheckPointRecord {
    pub id: String,
    pub timestamp: i64,
    pub category: String,
    pub summary: String,
    pub tags: String,
    pub error_recovery: bool,
}

const CURRENT_SCHEMA_VERSION: i32 = 1;

fn with_cached_connection<T>(
    database_path: &Path,
    f: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    let cache = DB_CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());

    let needs_open = match guard.as_ref() {
        Some((cached_path, _)) => cached_path != database_path,
        None => true,
    };
    if needs_open {
        let connection = init_storage_engine(database_path)?;
        *guard = Some((database_path.to_path_buf(), connection));
    }

    let (_, connection) = guard.as_ref().expect("connection initialized");
    let result = f(connection);
    if result.is_err() {
        *guard = None;
    }
    result
}

/// Initializes the SQLite database with WAL mode and rejects sqlez's in-memory fallback.
pub fn init_storage_engine(database_path: &Path) -> Result<Connection> {
    if let Some(parent) = database_path.parent() {
        fs::create_dir_all(parent)
            .context("Failed to create parent directory for state database")?;
    }
    let connection = Connection::open_file(&database_path.to_string_lossy());

    if !connection.persistent() {
        log::error!(
            "State database at {} fell back to in-memory storage. Data will not persist.",
            database_path.display()
        );
        return Err(anyhow::anyhow!(
            "State database at {} is ephemeral (in-memory fallback). Data will not persist.",
            database_path.display()
        ));
    }

    for pragma in &[
        "PRAGMA journal_mode = WAL",
        "PRAGMA busy_timeout = 5000",
        "PRAGMA synchronous = NORMAL",
    ] {
        if let Ok(mut exec) = connection.exec(pragma) {
            if let Err(err) = exec() {
                log::warn!("PRAGMA setup failed for '{}': {:?}", pragma, err);
            }
        }
    }

    let current_version: i32 = connection
        .select::<i32>("PRAGMA user_version")
        .context("Failed to read user_version pragma")?()
        .context("PRAGMA user_version did not return a row")?
        .first()
        .copied()
        .unwrap_or(0);

    if current_version < 1 {
        connection
            .exec(
                "CREATE TABLE IF NOT EXISTS checkpoints (\
                id TEXT PRIMARY KEY,\
                timestamp INTEGER,\
                category TEXT,\
                summary TEXT,\
                tags TEXT,\
                error_recovery INTEGER NOT NULL DEFAULT 0 CHECK (error_recovery IN (0, 1))\
            )",
            )
            .context("Failed to prepare checkpoints schema statement")?()
            .context("Failed to create checkpoints table")?;

        connection
            .exec("CREATE VIRTUAL TABLE IF NOT EXISTS checkpoints_fts USING fts5(summary)")
            .context("Failed to prepare FTS5 schema statement")?()
            .context("Failed to create checkpoints_fts virtual table")?;

        if let Ok(mut set_version) =
            connection.exec(&format!("PRAGMA user_version = {CURRENT_SCHEMA_VERSION}"))
        {
            if let Err(err) = set_version() {
                log::warn!("Failed to set user_version: {:?}", err);
            }
        }
    }

    Ok(connection)
}

/// Clears any stale FTS row before `INSERT OR REPLACE` can reassign rowid.
pub fn insert_checkpoint(connection: &Connection, record: &CheckPointRecord) -> Result<()> {
    connection
        .with_savepoint("insert_checkpoint", || {
            connection
                .exec_bound(
                    "DELETE FROM checkpoints_fts WHERE rowid IN \
                     (SELECT rowid FROM checkpoints WHERE id = ?)",
                )
                .context("Failed to prepare FTS5 delete statement")?(record.id.as_str())
                .context("Failed to clear stale FTS5 row")?;

            connection
                .exec_bound(
                    "INSERT OR REPLACE INTO checkpoints (id, timestamp, category, summary, tags, error_recovery) \
                     VALUES (?, ?, ?, ?, ?, ?)",
                )
                .context("Failed to prepare checkpoints insert statement")?((
                    record.id.as_str(),
                    record.timestamp,
                    record.category.as_str(),
                    record.summary.as_str(),
                    record.tags.as_str(),
                    record.error_recovery,
                ))
                .context("Failed to insert into checkpoints table")?;

            connection
                .exec_bound(
                    "INSERT INTO checkpoints_fts (rowid, summary) \
                     VALUES ((SELECT rowid FROM checkpoints WHERE id = ?), ?)",
                )
                .context("Failed to prepare FTS5 insert statement")?((
                    record.id.as_str(),
                    record.summary.as_str(),
                ))
                .context("Failed to insert into checkpoints_fts virtual table")?;

            Ok(())
        })
        .context("Failed to commit checkpoint insert transaction")
}

pub fn update_checkpoint(
    connection: &Connection,
    id: &str,
    record: &CheckPointRecord,
) -> Result<()> {
    connection
        .with_savepoint("update_checkpoint", || {
            connection
                .exec_bound(
                    "UPDATE checkpoints \
                     SET timestamp = ?, category = ?, summary = ?, tags = ?, error_recovery = ? \
                     WHERE id = ?",
                )
                .context("Failed to prepare checkpoints update statement")?((
                    record.timestamp,
                    record.category.as_str(),
                    record.summary.as_str(),
                    record.tags.as_str(),
                    record.error_recovery,
                    id,
                ))
                .context("Failed to update checkpoints table")?;

            connection
                .exec_bound(
                    "UPDATE checkpoints_fts \
                     SET summary = ? \
                     WHERE rowid = (SELECT rowid FROM checkpoints WHERE id = ?)",
                )
                .context("Failed to prepare FTS5 update statement")?((
                    record.summary.as_str(),
                    id,
                ))
                .context("Failed to update checkpoints_fts virtual table")?;

            Ok(())
        })
        .context("Failed to commit checkpoint update transaction")
}

// =============================================================================
// FTS5-accelerated recall queries
// =============================================================================

pub fn count_checkpoints(database_path: &Path) -> Result<usize> {
    with_cached_connection(database_path, |connection| {
        let count = connection
            .select::<i64>("SELECT COUNT(*) FROM checkpoints")
            .context("Failed to prepare checkpoint count statement")?()
            .context("Failed to execute checkpoint count query")?
            .first()
            .copied()
            .unwrap_or(0);
        Ok(count.max(0) as usize)
    })
}

/// FTS5 AND-search over whitespace-separated terms; returns up to 15 matches by rank.
pub fn search_checkpoints_by_text(
    database_path: &Path,
    query: &str,
) -> Result<Vec<CheckPointRecord>> {
    let sanitized = sanitize_fts5_query(query);
    if sanitized.is_empty() {
        return Ok(Vec::new());
    }

    with_cached_connection(database_path, |connection| {
        let rows: Vec<(String, i64, String, String, String, bool)> = connection
            .select_bound::<&str, (String, i64, String, String, String, bool)>(
                "SELECT checkpoints.id, checkpoints.timestamp, checkpoints.category, \
                        checkpoints.summary, checkpoints.tags, checkpoints.error_recovery \
                 FROM checkpoints_fts \
                 JOIN checkpoints ON checkpoints.rowid = checkpoints_fts.rowid \
                 WHERE checkpoints_fts MATCH ? \
                 ORDER BY rank \
                 LIMIT 15",
            )
            .context("Failed to prepare FTS5 search statement")?(sanitized.as_str())
            .context("Failed to execute FTS5 search query")?;

        Ok(rows
            .into_iter()
            .map(
                |(id, timestamp, category, summary, tags, error_recovery)| CheckPointRecord {
                    id,
                    timestamp,
                    category,
                    summary,
                    tags,
                    error_recovery,
                },
            )
            .collect())
    })
}

fn sanitize_fts5_query(query: &str) -> String {
    query
        .split_whitespace()
        .map(|token| {
            let escaped = token.replace('"', "\"\"");
            format!("\"{escaped}\"")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn recent_checkpoints(database_path: &Path) -> Result<Vec<CheckPointRecord>> {
    with_cached_connection(database_path, |connection| {
        let rows: Vec<(String, i64, String, String, String, bool)> = connection
            .select::<(String, i64, String, String, String, bool)>(
                "SELECT id, timestamp, category, summary, tags, error_recovery \
                 FROM checkpoints \
                 ORDER BY timestamp DESC \
                 LIMIT 15",
            )
            .context("Failed to prepare recent checkpoint query statement")?()
            .context("Failed to execute recent checkpoint query")?;

        Ok(rows
            .into_iter()
            .map(
                |(id, timestamp, category, summary, tags, error_recovery)| CheckPointRecord {
                    id,
                    timestamp,
                    category,
                    summary,
                    tags,
                    error_recovery,
                },
            )
            .collect())
    })
}

// =============================================================================
// Session config
// =============================================================================

/// When `enabled = false`, `record_task_completion` is a no-op while recall stays readable.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SessionConfig {
    #[serde(default = "default_session_config_enabled")]
    pub enabled: bool,
}

fn default_session_config_enabled() -> bool {
    true
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            enabled: default_session_config_enabled(),
        }
    }
}

fn get_session_config_path() -> Result<PathBuf> {
    let mut path = get_brain_dir()?;
    path.push("config.json");
    Ok(path)
}

/// Defaults to enabled if the config file is missing or unreadable.
pub fn load_session_config() -> SessionConfig {
    let Ok(path) = get_session_config_path() else {
        return SessionConfig::default();
    };
    let Ok(content) = std::fs::read_to_string(&path) else {
        return SessionConfig::default();
    };
    serde_json::from_str(&content).unwrap_or_default()
}

pub fn save_session_config(config: &SessionConfig) -> Result<()> {
    let path = get_session_config_path()?;
    let serialized =
        serde_json::to_string_pretty(config).context("Failed to serialize session config")?;
    atomic_write(&path, &serialized)
}
