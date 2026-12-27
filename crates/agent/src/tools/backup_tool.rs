use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock};
use chrono::{NaiveDate, Utc};
use regex::Regex;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use agent_client_protocol::schema::v1 as acp;
use gpui::{App, Entity, SharedString, Task};
use project::Project;

use super::brain_memory_tool::{
    atomic_write, brain_dir, ensure_dir, get_today_date, memory_dir, truncate_chars,
};
use crate::{AgentTool, ToolCallEventStream, ToolInput};

const ALL_TARGETS: &[&str] = &["about", "goals", "settings", "bookmark", "projects", "drafts"];

static BACKUP_FILE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(\d{4}-\d{2}-\d{2})-(?:\d+-)?(?:pre-restore-)?(about\.md|goals\.md|settings\.md|bookmark\.md|projects\.md)$",
    )
    .unwrap()
});
static BACKUP_DRAFTS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d{4}-\d{2}-\d{2})-(?:\d+-)?(?:pre-restore-)?drafts$").unwrap()
});
static DATE_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d{4}-\d{2}-\d{2})-(.+)$").unwrap());
static STAGE_SEQ: AtomicU32 = AtomicU32::new(0);

fn backup_dir() -> PathBuf {
    brain_dir().join("backups")
}

fn drafts_dir() -> PathBuf {
    brain_dir().join("drafts")
}

fn get_target_backup_dir(target: &str) -> PathBuf {
    backup_dir().join(target)
}

struct ParsedBackupName {
    date: String,
    target: String,
}

fn parse_backup_name(name: &str) -> Option<ParsedBackupName> {
    if let Some(caps) = BACKUP_FILE_RE.captures(name) {
        return Some(ParsedBackupName {
            date: caps[1].to_string(),
            target: caps[2].trim_end_matches(".md").to_string(),
        });
    }

    if let Some(caps) = BACKUP_DRAFTS_RE.captures(name) {
        return Some(ParsedBackupName {
            date: caps[1].to_string(),
            target: "drafts".to_string(),
        });
    }

    None
}

fn build_unique_backup_path(dir_path: &Path, base_name: &str) -> PathBuf {
    let mut candidate = dir_path.join(base_name);
    if !candidate.exists() {
        return candidate;
    }

    let mut counter = 0;
    while candidate.exists() {
        let stamp = Utc::now().timestamp_millis() + counter;
        let stamped_name = if let Some(caps) = DATE_PREFIX_RE.captures(base_name) {
            format!("{}-{}-{}", &caps[1], stamp, &caps[2])
        } else {
            format!("{stamp}-{base_name}")
        };
        candidate = dir_path.join(stamped_name);
        counter += 1;
    }
    candidate
}

struct BackupEntry {
    target: String,
    name: String,
    full_path: PathBuf,
    is_directory: bool,
    is_legacy_root: bool,
    date: String,
}

fn collect_backup_entries_from_dir(dir_path: &Path, is_legacy_root: bool) -> Vec<BackupEntry> {
    let mut entries = Vec::new();
    if !dir_path.exists() {
        return entries;
    }

    if let Ok(dir_entries) = fs::read_dir(dir_path) {
        for entry in dir_entries.filter_map(|e| e.ok()) {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(parsed) = parse_backup_name(&name) {
                let is_dir = entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
                entries.push(BackupEntry {
                    target: parsed.target,
                    name,
                    full_path: entry.path(),
                    is_directory: is_dir,
                    is_legacy_root,
                    date: parsed.date,
                });
            }
        }
    }
    entries
}

fn collect_all_backup_entries() -> Vec<BackupEntry> {
    let mut entries = Vec::new();
    for target in ALL_TARGETS {
        entries.extend(collect_backup_entries_from_dir(
            &get_target_backup_dir(target),
            false,
        ));
    }
    entries.extend(collect_backup_entries_from_dir(&backup_dir(), true));
    entries.sort_by(|a, b| b.name.cmp(&a.name));
    entries
}

fn prune_entries(entries: Vec<BackupEntry>, keep_days: u32) -> (usize, Vec<String>) {
    let cutoff = if keep_days == 0 {
        None
    } else {
        Some(Utc::now().date_naive() - chrono::Duration::days((keep_days - 1) as i64))
    };

    let mut pruned = 0;
    let mut errors = Vec::new();

    for entry in entries {
        if let Ok(entry_date) = NaiveDate::parse_from_str(&entry.date, "%Y-%m-%d") {
            if let Some(c) = cutoff {
                if entry_date >= c {
                    continue;
                }
            }
            let result = if entry.is_directory {
                fs::remove_dir_all(&entry.full_path)
            } else {
                fs::remove_file(&entry.full_path)
            };
            match result {
                Ok(()) => pruned += 1,
                Err(err) => errors.push(format!("{}: {err}", entry.name)),
            }
        }
    }
    (pruned, errors)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    if !dst.exists() {
        fs::create_dir_all(dst)?;
    }
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let dst_path = dst.join(entry.file_name());
        if ft.is_dir() {
            copy_dir_recursive(&entry.path(), &dst_path)?;
        } else {
            fs::copy(entry.path(), &dst_path)?;
        }
    }
    Ok(())
}

fn is_safe_relative_backup_path(path: &Path) -> bool {
    !path.is_absolute() && path.components().all(|c| matches!(c, Component::Normal(_)))
}

fn resolve_backup_entry(backup_ref: &str) -> Result<BackupEntry, String> {
    if backup_ref.contains('/') || backup_ref.contains('\\') {
        let normalized = backup_ref.replace('\\', "/");
        let rel = Path::new(&normalized);
        if !is_safe_relative_backup_path(rel) {
            return Err(format!("Error: invalid backup path '{backup_ref}'."));
        }
        let full_path = backup_dir().join(rel);
        if !full_path.exists() {
            return Err(format!("Error: backup '{backup_ref}' not found."));
        }
        let name = full_path
            .file_name()
            .ok_or_else(|| format!("Error: invalid backup name '{backup_ref}'."))?
            .to_string_lossy()
            .to_string();
        if let Some(parsed) = parse_backup_name(&name) {
            let is_dir = full_path.is_dir();
            let is_legacy_root = rel.components().count() == 1;
            return Ok(BackupEntry {
                target: parsed.target,
                name,
                full_path,
                is_directory: is_dir,
                is_legacy_root,
                date: parsed.date,
            });
        }
        return Err(format!(
            "Error: backup '{backup_ref}' does not match naming format."
        ));
    }

    let all_entries = collect_all_backup_entries();
    let matches: Vec<_> = all_entries
        .into_iter()
        .filter(|e| e.name == backup_ref)
        .collect();

    if matches.is_empty() {
        return Err(format!("Error: backup '{backup_ref}' not found."));
    }
    if matches.len() > 1 {
        let options = matches
            .iter()
            .map(|m| {
                if m.is_legacy_root {
                    format!("{} (legacy root)", m.name)
                } else {
                    format!("{}/{}", m.target, m.name)
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        return Err(format!(
            "Error: backup name '{backup_ref}' is ambiguous. Use one of these:\n{options}"
        ));
    }

    Ok(matches.into_iter().next().unwrap())
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "kebab-case")]
pub enum BackupAction {
    #[default]
    Create,
    List,
    Restore,
    Prune,
    Delete,
}

impl BackupAction {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::List => "list",
            Self::Restore => "restore",
            Self::Prune => "prune",
            Self::Delete => "delete",
        }
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "kebab-case")]
pub enum BackupTargetEnum {
    #[default]
    All,
    About,
    Goals,
    Settings,
    Bookmark,
    Projects,
    Drafts,
}

impl BackupTargetEnum {
    fn as_str(&self) -> &'static str {
        match self {
            Self::All => "all",
            Self::About => "about",
            Self::Goals => "goals",
            Self::Settings => "settings",
            Self::Bookmark => "bookmark",
            Self::Projects => "projects",
            Self::Drafts => "drafts",
        }
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct BackupInput {
    /// Action: `create`, `list`, `restore`, `prune`, or `delete`.
    #[serde(default)]
    action: BackupAction,
    /// Target: `all`, `about`, `goals`, `settings`, `projects`, `bookmark`, or `drafts`.
    #[serde(default)]
    target: BackupTargetEnum,
    /// Backup filename or relative path for `restore` or `delete`.
    backup_file: Option<String>,
    /// Days to keep when running `prune` (default 30; 0 deletes all backups).
    keep_days: Option<u32>,
}

pub struct BackupTool {
    _project: Entity<Project>,
}

impl BackupTool {
    pub fn new(project: Entity<Project>) -> Self {
        Self { _project: project }
    }
}

impl AgentTool for BackupTool {
    type Input = BackupInput;
    type Output = String;

    const NAME: &'static str = "brain_backup";

    fn description() -> SharedString {
        "Create, list, restore, prune, and delete explicit snapshots of brain memory files. `create` never auto-prunes old snapshots; use `prune` (`keep_days`, default 30, or `0` to delete all) explicitly. `brain_memory` also auto-backs up on every write (last 5 kept).".into()
    }

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Other
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        let Ok(input) = input else {
            return "brain_backup".into();
        };
        let mut parts = vec![format!("action={}", input.action.as_str())];
        if input.target.as_str() != "all" {
            parts.push(format!("target={}", input.target.as_str()));
        }
        if let Some(file) = input.backup_file.as_deref() {
            parts.push(format!("file={}", truncate_chars(file, 30)));
        }
        if let Some(days) = input.keep_days {
            parts.push(format!("keep_days={days}"));
        }
        parts.join(" ").into()
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        _event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<String, String>> {
        let background = cx.background_executor().clone();
        cx.spawn(async move |_cx| {
            let input = input
                .recv()
                .await
                .map_err(|e| format!("Failed to receive input: {e}"))?;

            background
                .spawn(async move { execute_backup(input) })
                .await
        })
    }
}

fn execute_backup(input: BackupInput) -> Result<String, String> {
    let today = get_today_date();

    match input.action {
        BackupAction::Create => {
            let single_target = [input.target.as_str()];
            let targets: &[&str] = if input.target.as_str() == "all" {
                ALL_TARGETS
            } else {
                &single_target
            };

            let mut results = Vec::new();
            for &target in targets {
                if target == "drafts" {
                    let src_dir = drafts_dir();
                    if !src_dir.exists() {
                        results.push("Skipped drafts — folder not found.".to_string());
                        continue;
                    }
                    let target_dir = get_target_backup_dir(target);
                    ensure_dir(&target_dir)?;
                    let final_dest =
                        build_unique_backup_path(&target_dir, &format!("{today}-drafts"));
                    copy_dir_recursive(&src_dir, &final_dest)
                        .map_err(|e| format!("Failed to back up drafts: {e}"))?;
                    results.push(format!(
                        "Backed up drafts folder -> drafts/{}",
                        final_dest.file_name().unwrap_or_default().to_string_lossy()
                    ));
                    continue;
                }

                let filename = format!("{target}.md");
                let src_path = memory_dir().join(&filename);
                if !src_path.exists() {
                    results.push(format!("Skipped {filename} — file not found."));
                    continue;
                }

                let target_dir = get_target_backup_dir(target);
                ensure_dir(&target_dir)?;
                let final_dest =
                    build_unique_backup_path(&target_dir, &format!("{today}-{filename}"));
                fs::copy(&src_path, &final_dest)
                    .map_err(|e| format!("Failed to back up {filename}: {e}"))?;
                results.push(format!(
                    "Backed up {filename} -> {target}/{}",
                    final_dest.file_name().unwrap_or_default().to_string_lossy()
                ));
            }
            Ok(results.join("\n"))
        }
        BackupAction::List => {
            let entries = collect_all_backup_entries();
            if entries.is_empty() {
                return Ok("No backups found yet.".to_string());
            }
            let lines: Vec<String> = entries
                .iter()
                .map(|e| {
                    if e.is_legacy_root {
                        e.name.clone()
                    } else {
                        format!("{}/{}", e.target, e.name)
                    }
                })
                .collect();
            Ok(format!(
                "Available backups ({}):\n{}",
                entries.len(),
                lines.join("\n")
            ))
        }
        BackupAction::Restore => {
            let backup_file = input
                .backup_file
                .ok_or_else(|| "Error: backup_file is required for restore.".to_string())?;
            let resolved = resolve_backup_entry(&backup_file)?;

            if resolved.target == "drafts" {
                if !resolved.is_directory {
                    return Err(format!(
                        "Error: drafts backup '{}' is not a valid backup folder.",
                        resolved.name
                    ));
                }
                let target_drafts = drafts_dir();
                let parent = target_drafts
                    .parent()
                    .ok_or_else(|| "Failed to resolve drafts parent directory.".to_string())?;
                ensure_dir(parent)?;
                let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
                let staging = parent.join(format!(".drafts.{}.{seq}.staging", std::process::id()));
                if let Err(err) = copy_dir_recursive(&resolved.full_path, &staging) {
                    let _ = fs::remove_dir_all(&staging);
                    return Err(format!("Failed to stage drafts restore: {err}"));
                }

                let safety_dir = get_target_backup_dir("drafts");
                if target_drafts.exists() {
                    ensure_dir(&safety_dir)?;
                    let final_safety = build_unique_backup_path(
                        &safety_dir,
                        &format!("{today}-pre-restore-drafts"),
                    );
                    if let Err(err) = fs::rename(&target_drafts, &final_safety) {
                        let _ = fs::remove_dir_all(&staging);
                        return Err(format!("Failed to move existing drafts aside: {err}"));
                    }
                    if let Err(err) = fs::rename(&staging, &target_drafts) {
                        let _ = fs::rename(&final_safety, &target_drafts);
                        let _ = fs::remove_dir_all(&staging);
                        return Err(format!("Failed to activate restored drafts: {err}"));
                    }
                } else if let Err(err) = fs::rename(&staging, &target_drafts) {
                    let _ = fs::remove_dir_all(&staging);
                    return Err(format!("Failed to activate restored drafts: {err}"));
                }

                return Ok(format!(
                    "Restored drafts folder from {}/{}.",
                    resolved.target, resolved.name
                ));
            }

            if resolved.is_directory {
                return Err(format!(
                    "Error: backup '{}/{}' is a directory. Expected a file backup.",
                    resolved.target, resolved.name
                ));
            }

            let target_filename = format!("{}.md", resolved.target);
            let target_path = memory_dir().join(&target_filename);
            ensure_dir(&memory_dir())?;

            let restored_content = fs::read_to_string(&resolved.full_path)
                .map_err(|e| format!("Failed to read backup {target_filename}: {e}"))?;

            if target_path.exists() {
                let safety_dir = get_target_backup_dir(&resolved.target);
                ensure_dir(&safety_dir)?;
                let safety_backup = build_unique_backup_path(
                    &safety_dir,
                    &format!("{today}-pre-restore-{target_filename}"),
                );
                fs::copy(&target_path, &safety_backup)
                    .map_err(|e| format!("Failed to create pre-restore safety backup: {e}"))?;
            }

            atomic_write(&target_path, &restored_content)
                .map_err(|e| format!("Failed to restore {target_filename}: {e}"))?;
            Ok(format!(
                "Restored {target_filename} from {}/{}.",
                resolved.target, resolved.name
            ))
        }
        BackupAction::Prune => {
            let keep_days = input.keep_days.unwrap_or(30);
            if !backup_dir().exists() {
                return Ok("No backup directory found.".to_string());
            }
            let all_entries = collect_all_backup_entries();
            let (pruned, errors) = prune_entries(all_entries, keep_days);
            if !errors.is_empty() {
                return Err(format!(
                    "Pruned {pruned} backup(s), but failed to remove: {}",
                    errors.join(", ")
                ));
            }
            if pruned > 0 {
                Ok(format!(
                    "Pruned {pruned} backup(s) older than {keep_days} days."
                ))
            } else {
                Ok(format!("No backups older than {keep_days} days found."))
            }
        }
        BackupAction::Delete => {
            let backup_file = input
                .backup_file
                .ok_or_else(|| "Error: backup_file is required for delete.".to_string())?;
            let resolved = resolve_backup_entry(&backup_file)?;

            if resolved.is_directory {
                fs::remove_dir_all(&resolved.full_path)
                    .map_err(|e| format!("Failed to delete backup folder: {e}"))?;
            } else {
                fs::remove_file(&resolved.full_path)
                    .map_err(|e| format!("Failed to delete backup file: {e}"))?;
            }
            Ok(format!(
                "Deleted backup {}/{}.",
                resolved.target, resolved.name
            ))
        }
    }
}
