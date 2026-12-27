use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock};
use chrono::Utc;
use regex::Regex;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use agent_client_protocol::schema::v1 as acp;
use gpui::{App, Entity, SharedString, Task};
use project::Project;

use crate::{AgentTool, ToolCallEventStream, ToolInput};

pub(super) const WORKING_NOTES_SECTION: &str = "## 📝 Working Notes";

static ENTRY_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^### \[([^\]]+)\] (\d{4}-\d{2}-\d{2}) \| ID: ([a-zA-Z0-9_-]+)(?:\s+\[updated\s+([^\]]+)\])?\s*$",
    )
    .unwrap()
});
static MEMORY_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static ID_SEQ: AtomicU32 = AtomicU32::new(0);
static BACKUP_SEQ: AtomicU32 = AtomicU32::new(0);

pub fn brain_dir() -> Result<PathBuf, String> {
    nir_analytics::get_brain_dir().map_err(|e| format!("{e:#}"))
}

pub fn memory_dir() -> Result<PathBuf, String> {
    Ok(brain_dir()?.join("memory"))
}

fn backup_dir_in(brain_root: &Path) -> PathBuf {
    brain_root.join("memory").join(".backups")
}

pub(super) fn lock_memory() -> MutexGuard<'static, ()> {
    MEMORY_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

pub(super) fn get_today_date() -> String {
    Utc::now().format("%Y-%m-%d").to_string()
}

pub(super) fn get_clock_time() -> String {
    Utc::now().format("%H:%M:%S").to_string()
}

pub(super) fn is_valid_iso_date(date: &str) -> bool {
    nir_analytics::is_valid_iso_date(date)
}

pub(super) fn truncate_chars(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => format!("{}…", &s[..idx]),
        None => s.to_string(),
    }
}

pub(super) fn build_entry_id(date: &str) -> String {
    let compact = Utc::now().format("%Y%m%dT%H%M%S").to_string();
    let seq = ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let random = nir_analytics::random_id_suffix();
    format!("{date}-{compact}-{random}-{seq:04x}")
}

pub(super) fn ensure_dir(dir_path: &Path) -> Result<(), String> {
    if !dir_path.exists() {
        fs::create_dir_all(dir_path)
            .map_err(|e| format!("Failed to create directory {}: {e}", dir_path.display()))?;
    }
    Ok(())
}

pub(super) fn atomic_write(file_path: &Path, content: &str) -> Result<(), String> {
    nir_analytics::atomic_write(file_path, content).map_err(|e| e.to_string())
}

fn ensure_bookmark_file(file_path: &Path) -> Result<(), String> {
    if !file_path.exists() {
        let content = format!(
            "# 📌 Bookmarks & Ideas\n\n> ⚠️ AGENT RULE: Append only. Never rewrite this file. Use brain_memory with target=bookmark.\n\n## 💡 Ideas\n\n## 🔗 Links\n\n## 📝 Prompts & Tests\n\n## 🧪 Things to Try\n\n{WORKING_NOTES_SECTION}\n\n"
        );
        atomic_write(file_path, &content)?;
    }
    Ok(())
}

fn auto_backup(brain_root: &Path, file_path: &Path) -> Result<(), String> {
    if !file_path.exists() {
        return Ok(());
    }
    let b_dir = backup_dir_in(brain_root);
    ensure_dir(&b_dir)?;
    let file_name = file_path.file_name().unwrap_or_default().to_string_lossy();
    let timestamp = Utc::now().format("%Y-%m-%dT%H-%M-%S-%3f").to_string();
    let seq = BACKUP_SEQ.fetch_add(1, Ordering::Relaxed);
    let backup_path = b_dir.join(format!("{file_name}.{timestamp}-{seq:04}.bak"));
    fs::copy(file_path, &backup_path)
        .map_err(|e| format!("Failed to create auto-backup for {file_name}: {e}"))?;

    let prefix = format!("{file_name}.");
    if let Ok(entries) = fs::read_dir(&b_dir) {
        let mut backups: Vec<String> = entries
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                (n.starts_with(&prefix) && n.ends_with(".bak")).then_some(n)
            })
            .collect();
        backups.sort();
        backups.reverse();
        for old in backups.into_iter().skip(5) {
            if let Err(err) = fs::remove_file(b_dir.join(&old)) {
                log::warn!("Failed to prune old auto-backup {old}: {err}");
            }
        }
    }
    Ok(())
}

fn safe_write(brain_root: &Path, file_path: &Path, content: &str) -> Result<(), String> {
    auto_backup(brain_root, file_path)?;
    atomic_write(file_path, content)
}

fn init_target_file(file_path: &Path, target_name: &str) -> Result<(), String> {
    if target_name == "bookmark" {
        ensure_bookmark_file(file_path)
    } else {
        let content = format!("# {}\n\n{WORKING_NOTES_SECTION}\n\n", target_name.to_uppercase());
        atomic_write(file_path, &content)
    }
}

fn ensure_working_notes_section(
    brain_root: &Path,
    file_path: &Path,
    target_name: &str,
) -> Result<String, String> {
    if !file_path.exists() {
        init_target_file(file_path, target_name)?;
    }
    let mut content = fs::read_to_string(file_path)
        .map_err(|e| format!("Failed to read {target_name}.md: {e}"))?;
    if !content.contains(WORKING_NOTES_SECTION) {
        let separator = if content.ends_with("\n\n") {
            ""
        } else if content.ends_with('\n') {
            "\n"
        } else {
            "\n\n"
        };
        content = format!("{content}{separator}{WORKING_NOTES_SECTION}\n\n");
        safe_write(brain_root, file_path, &content)?;
    }
    Ok(content)
}

pub(super) struct BlockParts {
    pub(super) before: String,
    pub(super) section: String,
    pub(super) after: String,
}

/// Splits on the next top-level `## ` heading outside fenced code blocks so headings
/// embedded in code snippets do not truncate Working Notes.
pub(super) fn extract_working_notes_block(content: &str) -> BlockParts {
    let Some(section_idx) = content.find(WORKING_NOTES_SECTION) else {
        return BlockParts {
            before: content.to_string(),
            section: format!("{WORKING_NOTES_SECTION}\n\n"),
            after: String::new(),
        };
    };

    let after_header_start = section_idx + WORKING_NOTES_SECTION.len();
    let after_header = &content[after_header_start..];
    let mut next_section_offset = after_header.len();
    let mut offset = 0;
    let mut in_fence = false;

    for chunk in after_header.split_inclusive('\n') {
        let trimmed = chunk.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
        } else if !in_fence && offset > 0 && chunk.starts_with("## ") {
            next_section_offset = offset;
            break;
        }
        offset += chunk.len();
    }

    BlockParts {
        before: content[..section_idx].to_string(),
        section: format!(
            "{WORKING_NOTES_SECTION}{}",
            &after_header[..next_section_offset]
        ),
        after: after_header[next_section_offset..].to_string(),
    }
}

pub(super) struct ParsedEntry {
    pub(super) id: String,
    pub(super) date: String,
    pub(super) time: String,
    pub(super) content: String,
    pub(super) updated_time: Option<String>,
}

fn finalize_entry(mut entry: ParsedEntry, content_lines: &mut Vec<&str>) -> ParsedEntry {
    let content_str = content_lines.join("\n");
    content_lines.clear();
    let trimmed = content_str.trim();
    let body = trimmed
        .strip_suffix("\n\n---")
        .or_else(|| (trimmed == "---").then_some(""))
        .unwrap_or(trimmed);
    entry.content = body.trim().to_string();
    entry
}

pub(super) fn list_entries(section: &str) -> Vec<ParsedEntry> {
    let mut entries = Vec::new();
    let mut current_entry: Option<ParsedEntry> = None;
    let mut current_content = Vec::new();

    for line in section.lines() {
        let trimmed_line = line.trim();
        if trimmed_line.starts_with("### [") {
            if let Some(cap) = ENTRY_HEADER_RE.captures(trimmed_line) {
                if let Some(entry) = current_entry.take() {
                    entries.push(finalize_entry(entry, &mut current_content));
                }
                current_entry = Some(ParsedEntry {
                    time: cap[1].trim().to_string(),
                    date: cap[2].trim().to_string(),
                    id: cap[3].trim().to_string(),
                    content: String::new(),
                    updated_time: cap.get(4).map(|m| m.as_str().to_string()),
                });
                continue;
            }
        }
        if current_entry.is_some() {
            current_content.push(line);
        }
    }

    if let Some(entry) = current_entry {
        entries.push(finalize_entry(entry, &mut current_content));
    }

    entries
}

pub(super) fn format_entry_block(entry: &ParsedEntry) -> String {
    let updated_suffix = entry
        .updated_time
        .as_deref()
        .map(|ut| format!(" [updated {ut}]"))
        .unwrap_or_default();
    format!(
        "[{}] {} | ID: {}{}\n{}",
        entry.time, entry.date, entry.id, updated_suffix, entry.content
    )
}

pub(super) fn build_entry_markdown(date: &str, id: &str, content: &str) -> String {
    format!(
        "### [{}] {} | ID: {}\n{}\n\n---\n\n",
        get_clock_time(),
        date,
        id,
        content.trim()
    )
}

pub(super) fn serialize_entries(entries: &[ParsedEntry]) -> String {
    let mut out = format!("{WORKING_NOTES_SECTION}\n\n");
    for e in entries {
        let updated_suffix = e
            .updated_time
            .as_deref()
            .map(|ut| format!(" [updated {ut}]"))
            .unwrap_or_default();
        out.push_str(&format!(
            "### [{}] {} | ID: {}{}\n{}\n\n---\n\n",
            e.time,
            e.date,
            e.id,
            updated_suffix,
            e.content.trim()
        ));
    }
    out
}

fn eq_ignore_case(a: &str, b: &str) -> bool {
    a.chars()
        .flat_map(char::to_lowercase)
        .eq(b.chars().flat_map(char::to_lowercase))
}

fn is_duplicate_entry(entries: &[ParsedEntry], target_date: &str, new_content: &str) -> bool {
    let needle = new_content.trim();
    entries
        .iter()
        .any(|e| e.date == target_date && eq_ignore_case(e.content.trim(), needle))
}

fn read_full_file(file_path: &Path, target_name: &str) -> Result<String, String> {
    if !file_path.exists() {
        return Ok(format!("[{target_name}.md does not exist yet]"));
    }
    fs::read_to_string(file_path).map_err(|e| format!("[{target_name}: file read error: {e}]"))
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, Default, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum BrainMemoryAction {
    #[default]
    Auto,
    Create,
    Read,
    BatchRead,
    DumpAll,
    Modify,
    Delete,
    List,
}

impl BrainMemoryAction {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Create => "create",
            Self::Read => "read",
            Self::BatchRead => "batch-read",
            Self::DumpAll => "dump-all",
            Self::Modify => "modify",
            Self::Delete => "delete",
            Self::List => "list",
        }
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "kebab-case")]
pub enum BrainMemoryTarget {
    #[default]
    Auto,
    About,
    Goals,
    Settings,
    Projects,
    Bookmark,
}

impl BrainMemoryTarget {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::About => "about",
            Self::Goals => "goals",
            Self::Settings => "settings",
            Self::Projects => "projects",
            Self::Bookmark => "bookmark",
        }
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct BrainMemoryInput {
    /// Action: `auto`, `create`, `read`, `batch-read`, `dump-all`, `list`, `modify`, `delete`.
    #[serde(default)]
    action: BrainMemoryAction,
    /// Target: `auto` (`settings`), `about`, `goals`, `settings`, `projects`, `bookmark`.
    #[serde(default)]
    target: BrainMemoryTarget,
    /// Comma-separated target list for `batch-read`.
    targets: Option<String>,
    /// Entry content for `create` or `modify`.
    content: Option<String>,
    /// ISO date (`YYYY-MM-DD`) filter/target.
    date: Option<String>,
    /// Entry ID for `read`, `modify`, or `delete`.
    id: Option<String>,
}

pub struct BrainMemoryTool {
    _project: Entity<Project>,
}

impl BrainMemoryTool {
    pub fn new(project: Entity<Project>) -> Self {
        Self { _project: project }
    }
}

impl AgentTool for BrainMemoryTool {
    type Input = BrainMemoryInput;
    type Output = String;

    const NAME: &'static str = "brain_memory";

    fn description() -> SharedString {
        "Personal memory files (about, goals, settings, projects, bookmark). NOT for project source files (`read_file`) or chronological milestone logs (`log_task_completion`).

`read` / `list` inspect the `## 📝 Working Notes` section; use `batch-read` or `dump-all` to read full files including top-level sections. Writes are atomic and create a backup (last 5 kept) before modifying — no need to call `brain_backup` before routine edits.".into()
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
            return "brain_memory".into();
        };
        let mut parts = vec![format!("action={}", input.action.as_str())];
        if let Some(targets) = input.targets.as_deref() {
            parts.push(format!("targets={targets}"));
        } else if input.target.as_str() != "auto" {
            parts.push(format!("target={}", input.target.as_str()));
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
                .spawn(async move { execute_brain_memory(input) })
                .await
        })
    }
}

fn execute_brain_memory(input: BrainMemoryInput) -> Result<String, String> {
    let brain_root = brain_dir()?;
    execute_brain_memory_in(&brain_root, input)
}

fn execute_brain_memory_in(brain_root: &Path, input: BrainMemoryInput) -> Result<String, String> {
    let mut action = input.action;
    if action == BrainMemoryAction::Auto {
        action = if input
            .content
            .as_ref()
            .map(|c| !c.trim().is_empty())
            .unwrap_or(false)
        {
            BrainMemoryAction::Create
        } else {
            BrainMemoryAction::Read
        };
    }

    if let Some(ref date) = input.date {
        if !is_valid_iso_date(date) {
            return Err("Error: date must be in YYYY-MM-DD format.".to_string());
        }
    }

    let target_date = input.date.clone().unwrap_or_else(get_today_date);
    let target_name = if input.target.as_str() != "auto" {
        input.target.as_str()
    } else {
        "settings"
    };

    let m_dir = brain_root.join("memory");
    let target_file = m_dir.join(format!("{target_name}.md"));

    match action {
        BrainMemoryAction::DumpAll => {
            let all_targets = ["about", "goals", "settings", "projects", "bookmark"];
            let mut results = Vec::with_capacity(all_targets.len());
            for t in all_targets {
                let fp = m_dir.join(format!("{t}.md"));
                let content = read_full_file(&fp, t)?;
                results.push(format!(
                    "{0}\n# {1}\n{0}\n{2}",
                    "=".repeat(40),
                    t.to_uppercase(),
                    content
                ));
            }
            Ok(results.join("\n\n"))
        }
        BrainMemoryAction::BatchRead => {
            let t_str = input
                .targets
                .ok_or_else(|| "Error: 'targets' is required for batch-read.".to_string())?;
            let valid_set: HashSet<&str> =
                ["about", "goals", "settings", "projects", "bookmark"]
                    .into_iter()
                    .collect();
            let mut seen = HashSet::new();
            let mut requested = Vec::new();
            let mut invalid = Vec::new();

            for raw in t_str.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                if !valid_set.contains(raw) {
                    invalid.push(raw);
                } else if seen.insert(raw) {
                    requested.push(raw);
                }
            }

            if !invalid.is_empty() {
                return Err(format!(
                    "Error: invalid target(s): {}. Valid: about, goals, settings, projects, bookmark.",
                    invalid.join(", ")
                ));
            }
            if requested.is_empty() {
                return Err(
                    "Error: no targets provided. Valid: about, goals, settings, projects, bookmark."
                        .to_string(),
                );
            }

            let mut results = Vec::with_capacity(requested.len());
            for t in requested {
                let fp = m_dir.join(format!("{t}.md"));
                let content = read_full_file(&fp, t)?;
                results.push(format!(
                    "{0}\n# {1}\n{0}\n{2}",
                    "=".repeat(40),
                    t.to_uppercase(),
                    content
                ));
            }
            Ok(results.join("\n\n"))
        }
        BrainMemoryAction::List => {
            if !target_file.exists() {
                return Ok(format!("No working notes in {target_name}.md."));
            }
            let content = fs::read_to_string(&target_file)
                .map_err(|e| format!("Failed to read {target_name}.md: {e}"))?;
            let parts = extract_working_notes_block(&content);
            let entries = list_entries(&parts.section);
            if entries.is_empty() {
                return Ok(format!("No working notes in {target_name}.md."));
            }
            let lines: Vec<String> = entries
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    let first_line = e.content.lines().next().unwrap_or("");
                    let updated_suffix = e
                        .updated_time
                        .as_deref()
                        .map(|ut| format!(" [updated {ut}]"))
                        .unwrap_or_default();
                    format!(
                        "{}. [{}] {} | ID: {}{}\n   {}",
                        i + 1,
                        e.time,
                        e.date,
                        e.id,
                        updated_suffix,
                        first_line
                    )
                })
                .collect();
            Ok(format!(
                "Working Notes in {target_name}.md ({}):\n\n{}",
                entries.len(),
                lines.join("\n\n")
            ))
        }
        BrainMemoryAction::Read => {
            if !target_file.exists() {
                return Ok(format!("No working notes in {target_name}.md."));
            }
            let content = fs::read_to_string(&target_file)
                .map_err(|e| format!("Failed to read {target_name}.md: {e}"))?;
            let parts = extract_working_notes_block(&content);
            let entries = list_entries(&parts.section);
            if entries.is_empty() {
                return Ok(format!("No working notes in {target_name}.md."));
            }

            if let Some(id) = input.id {
                return entries
                    .iter()
                    .find(|e| e.id == id && input.date.as_deref().map_or(true, |d| e.date == d))
                    .map(format_entry_block)
                    .ok_or_else(|| {
                        format!("No working note found with ID {id} in {target_name}.md.")
                    });
            }

            if let Some(date) = input.date {
                let filtered: Vec<String> = entries
                    .iter()
                    .filter(|e| e.date == date)
                    .map(format_entry_block)
                    .collect();
                if filtered.is_empty() {
                    return Ok(format!("No working notes for {date} in {target_name}.md."));
                }
                return Ok(filtered.join("\n\n---\n\n"));
            }

            Ok(entries
                .iter()
                .map(format_entry_block)
                .collect::<Vec<_>>()
                .join("\n\n---\n\n"))
        }
        BrainMemoryAction::Create => {
            let text = input
                .content
                .ok_or_else(|| "Error: content is required for 'create'.".to_string())?;
            if text.trim().is_empty() {
                return Err("Error: content is empty.".to_string());
            }
            let _guard = lock_memory();
            ensure_dir(&m_dir)?;
            let content = ensure_working_notes_section(brain_root, &target_file, target_name)?;
            let parts = extract_working_notes_block(&content);
            let entries = list_entries(&parts.section);

            if is_duplicate_entry(&entries, &target_date, &text) {
                return Ok(format!(
                    "Skipped: identical note already exists in {target_name}.md for {target_date}."
                ));
            }

            let entry_id = build_entry_id(&target_date);
            let new_entry = build_entry_markdown(&target_date, &entry_id, &text);
            let updated_section = format!("{}\n\n{new_entry}", parts.section.trim_end());
            safe_write(
                brain_root,
                &target_file,
                &format!("{}{updated_section}{}", parts.before, parts.after),
            )?;
            Ok(format!(
                "Working note created in {target_name}.md with ID {entry_id}."
            ))
        }
        BrainMemoryAction::Modify => {
            let id = input
                .id
                .ok_or_else(|| "Error: id is required for 'modify'.".to_string())?;
            let text = input
                .content
                .ok_or_else(|| "Error: content is required for 'modify'.".to_string())?;
            if text.trim().is_empty() {
                return Err("Error: content is empty.".to_string());
            }
            let _guard = lock_memory();
            if !target_file.exists() {
                return Err(format!(
                    "No working note found with ID {id} in {target_name}.md."
                ));
            }

            let content = ensure_working_notes_section(brain_root, &target_file, target_name)?;
            let parts = extract_working_notes_block(&content);
            let mut entries = list_entries(&parts.section);

            if let Some(target) = entries.iter_mut().find(|e| e.id == id) {
                target.content = text.trim().to_string();
                target.updated_time = Some(get_clock_time());
                let updated_section = serialize_entries(&entries);
                safe_write(
                    brain_root,
                    &target_file,
                    &format!("{}{updated_section}{}", parts.before, parts.after),
                )?;
                Ok(format!("Working note {id} updated in {target_name}.md."))
            } else {
                Err(format!(
                    "No working note found with ID {id} in {target_name}.md."
                ))
            }
        }
        BrainMemoryAction::Delete => {
            let id = input
                .id
                .ok_or_else(|| "Error: id is required for 'delete'.".to_string())?;
            let _guard = lock_memory();
            if !target_file.exists() {
                return Err(format!(
                    "No working note found with ID {id} in {target_name}.md."
                ));
            }

            let content = ensure_working_notes_section(brain_root, &target_file, target_name)?;
            let parts = extract_working_notes_block(&content);
            let mut entries = list_entries(&parts.section);
            let original_len = entries.len();
            entries.retain(|e| e.id != id);

            if entries.len() < original_len {
                let updated_section = serialize_entries(&entries);
                safe_write(
                    brain_root,
                    &target_file,
                    &format!("{}{updated_section}{}", parts.before, parts.after),
                )?;
                Ok(format!("Deleted working note {id} from {target_name}.md."))
            } else {
                Err(format!(
                    "No working note found with ID {id} in {target_name}.md."
                ))
            }
        }
        BrainMemoryAction::Auto => unreachable!("auto resolved above"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_entry_id_unique_in_tight_loop() {
        let mut seen = HashSet::new();
        for _ in 0..1000 {
            let id = build_entry_id("2026-12-27");
            assert!(id.starts_with("2026-12-27-"));
            let header = format!("### [12:00:00] 2026-12-27 | ID: {id}");
            assert!(
                ENTRY_HEADER_RE.is_match(&header),
                "generated id does not match ENTRY_HEADER_RE: {header}"
            );
            assert!(seen.insert(id), "duplicate entry id generated");
        }
    }
}
