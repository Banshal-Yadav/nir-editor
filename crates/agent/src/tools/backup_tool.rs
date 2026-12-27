use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use chrono::{NaiveDate, Utc};
use regex::Regex;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use agent_client_protocol::schema::v1 as acp;
use gpui::{App, Entity, SharedString, Task};
use project::Project;

use super::brain_memory_tool::{
    atomic_write, brain_dir, ensure_dir, get_today_date, lock_memory, truncate_chars,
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
static UNIQUE_SEQ: AtomicU32 = AtomicU32::new(0);
static DRAFTS_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn backup_dir_in(brain_root: &Path) -> PathBuf {
    brain_root.join("backups")
}

fn drafts_dir_in(brain_root: &Path) -> PathBuf {
    brain_root.join("drafts")
}

fn memory_dir_in(brain_root: &Path) -> PathBuf {
    brain_root.join("memory")
}

fn get_target_backup_dir_in(brain_root: &Path, target: &str) -> PathBuf {
    backup_dir_in(brain_root).join(target)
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

    loop {
        let seq = UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed);
        let stamp = format!("{}{seq}", Utc::now().timestamp_millis());
        let stamped_name = if let Some(caps) = DATE_PREFIX_RE.captures(base_name) {
            format!("{}-{stamp}-{}", &caps[1], &caps[2])
        } else {
            format!("{stamp}-{base_name}")
        };
        candidate = dir_path.join(stamped_name);
        if !candidate.exists() {
            return candidate;
        }
    }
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

fn collect_backup_entries_in(brain_root: &Path, target: &BackupTargetEnum) -> Vec<BackupEntry> {
    let mut entries = Vec::new();
    let only_target = (target.as_str() != "all").then(|| target.as_str());
    match only_target {
        Some(t) => {
            entries.extend(
                collect_backup_entries_from_dir(&get_target_backup_dir_in(brain_root, t), false)
                    .into_iter()
                    .filter(|e| e.target == t),
            );
            entries.extend(
                collect_backup_entries_from_dir(&backup_dir_in(brain_root), true)
                    .into_iter()
                    .filter(|e| e.target == t),
            );
        }
        None => {
            for t in ALL_TARGETS {
                entries.extend(collect_backup_entries_from_dir(
                    &get_target_backup_dir_in(brain_root, t),
                    false,
                ));
            }
            entries.extend(collect_backup_entries_from_dir(
                &backup_dir_in(brain_root),
                true,
            ));
        }
    }
    entries.sort_by(|a, b| b.name.cmp(&a.name));
    entries
}

fn prune_entries(entries: Vec<BackupEntry>, keep_days: u32) -> (usize, Vec<String>) {
    let cutoff = if keep_days == 0 {
        None
    } else {
        let days = i64::from(keep_days - 1);
        Some(
            Utc::now()
                .date_naive()
                .checked_sub_signed(chrono::Duration::days(days))
                .unwrap_or(NaiveDate::MIN),
        )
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

fn remove_staging_dir(staging: &Path) -> Option<String> {
    if !staging.exists() {
        return None;
    }
    match fs::remove_dir_all(staging) {
        Ok(()) => None,
        Err(err) => {
            log::warn!("Failed to remove staging dir {}: {err}", staging.display());
            Some(format!(
                "failed to clean up staging dir {} ({err})",
                staging.display()
            ))
        }
    }
}

fn new_staging_path(parent: &Path) -> PathBuf {
    let seq = UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed);
    let stamp = Utc::now().timestamp_millis();
    parent.join(format!(".drafts.{}.{stamp}.{seq}.staging", std::process::id()))
}

fn stage_drafts_backup<F>(
    src_dir: &Path,
    target_dir: &Path,
    final_dest: &Path,
    copy_fn: F,
) -> Result<(), String>
where
    F: FnOnce(&Path, &Path) -> std::io::Result<()>,
{
    let staging = new_staging_path(target_dir);
    if let Err(err) = fs::create_dir(&staging) {
        return Err(format!("Failed to create staging dir for drafts backup: {err}"));
    }
    if let Err(err) = copy_fn(src_dir, &staging) {
        let cleanup_note = remove_staging_dir(&staging)
            .map(|msg| format!("; {msg}"))
            .unwrap_or_default();
        return Err(format!("Failed to back up drafts: {err}{cleanup_note}"));
    }
    if let Err(err) = fs::rename(&staging, final_dest) {
        let cleanup_note = remove_staging_dir(&staging)
            .map(|msg| format!("; {msg}"))
            .unwrap_or_default();
        return Err(format!("Failed to finalize drafts backup: {err}{cleanup_note}"));
    }
    Ok(())
}

fn activate_staged_drafts<F>(
    staging: &Path,
    target_drafts: &Path,
    final_safety: Option<&Path>,
    mut rename_fn: F,
) -> Result<(), String>
where
    F: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    if let Some(safety) = final_safety {
        if let Err(err) = rename_fn(target_drafts, safety) {
            let cleanup_note = remove_staging_dir(staging)
                .map(|msg| format!("; {msg}"))
                .unwrap_or_default();
            return Err(format!("Failed to move existing drafts aside: {err}{cleanup_note}"));
        }
        if let Err(err) = rename_fn(staging, target_drafts) {
            let rollback_result = rename_fn(safety, target_drafts);
            let cleanup_note = remove_staging_dir(staging)
                .map(|msg| format!("; {msg}"))
                .unwrap_or_default();
            return match rollback_result {
                Ok(()) => Err(format!("Failed to activate restored drafts: {err}{cleanup_note}")),
                Err(rollback_err) => Err(format!(
                    "Failed to activate restored drafts ({err}) and failed to roll back previous drafts ({rollback_err}); safety backup remains at {}{cleanup_note}",
                    safety.display()
                )),
            };
        }
    } else if let Err(err) = rename_fn(staging, target_drafts) {
        let cleanup_note = remove_staging_dir(staging)
            .map(|msg| format!("; {msg}"))
            .unwrap_or_default();
        return Err(format!("Failed to activate restored drafts: {err}{cleanup_note}"));
    }
    Ok(())
}

fn is_safe_relative_backup_path(path: &Path) -> bool {
    !path.is_absolute() && path.components().all(|c| matches!(c, Component::Normal(_)))
}

fn resolve_backup_entry_in(brain_root: &Path, backup_ref: &str) -> Result<BackupEntry, String> {
    let b_dir = backup_dir_in(brain_root);
    if backup_ref.contains('/') || backup_ref.contains('\\') {
        let normalized = backup_ref.replace('\\', "/");
        let rel = Path::new(&normalized);
        if !is_safe_relative_backup_path(rel) {
            return Err(format!("Error: invalid backup path '{backup_ref}'."));
        }
        let full_path = b_dir.join(rel);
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

    let all_entries = collect_backup_entries_in(brain_root, &BackupTargetEnum::All);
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

#[derive(Debug, Serialize, Deserialize, JsonSchema, Default, PartialEq, Eq)]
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
                .spawn(async move {
                    let root = brain_dir()?;
                    execute_backup_in(&root, input)
                })
                .await
        })
    }
}

fn execute_backup_in(brain_root: &Path, input: BackupInput) -> Result<String, String> {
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
                    let _drafts_guard = DRAFTS_LOCK
                        .get_or_init(|| Mutex::new(()))
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let src_dir = drafts_dir_in(brain_root);
                    if !src_dir.exists() {
                        results.push("Skipped drafts — folder not found.".to_string());
                        continue;
                    }
                    let target_dir = get_target_backup_dir_in(brain_root, target);
                    ensure_dir(&target_dir)?;
                    let final_dest =
                        build_unique_backup_path(&target_dir, &format!("{today}-drafts"));
                    stage_drafts_backup(&src_dir, &target_dir, &final_dest, copy_dir_recursive)?;
                    results.push(format!(
                        "Backed up drafts folder -> drafts/{}",
                        final_dest.file_name().unwrap_or_default().to_string_lossy()
                    ));
                    continue;
                }

                let filename = format!("{target}.md");
                let _guard = lock_memory();
                let src_path = memory_dir_in(brain_root).join(&filename);
                if !src_path.exists() {
                    results.push(format!("Skipped {filename} — file not found."));
                    continue;
                }

                let target_dir = get_target_backup_dir_in(brain_root, target);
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
            let entries = collect_backup_entries_in(brain_root, &input.target);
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
            let resolved = resolve_backup_entry_in(brain_root, &backup_file)?;

            if resolved.target == "drafts" {
                if !resolved.is_directory {
                    return Err(format!(
                        "Error: drafts backup '{}' is not a valid backup folder.",
                        resolved.name
                    ));
                }
                let _drafts_guard = DRAFTS_LOCK
                    .get_or_init(|| Mutex::new(()))
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let target_drafts = drafts_dir_in(brain_root);
                let parent = target_drafts
                    .parent()
                    .ok_or_else(|| "Failed to resolve drafts parent directory.".to_string())?;
                ensure_dir(parent)?;
                let safety_path = if target_drafts.exists() {
                    let safety_dir = get_target_backup_dir_in(brain_root, "drafts");
                    ensure_dir(&safety_dir)?;
                    Some(build_unique_backup_path(
                        &safety_dir,
                        &format!("{today}-pre-restore-drafts"),
                    ))
                } else {
                    None
                };
                let staging = new_staging_path(parent);
                if let Err(err) = fs::create_dir(&staging) {
                    return Err(format!("Failed to create staging dir for drafts restore: {err}"));
                }
                if let Err(err) = copy_dir_recursive(&resolved.full_path, &staging) {
                    let cleanup_note = remove_staging_dir(&staging)
                        .map(|msg| format!("; {msg}"))
                        .unwrap_or_default();
                    return Err(format!("Failed to stage drafts restore: {err}{cleanup_note}"));
                }

                activate_staged_drafts(
                    &staging,
                    &target_drafts,
                    safety_path.as_deref(),
                    |from, to| fs::rename(from, to),
                )?;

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
            let _guard = lock_memory();
            let mem_dir = memory_dir_in(brain_root);
            ensure_dir(&mem_dir)?;
            let target_path = mem_dir.join(&target_filename);

            let restored_content = fs::read_to_string(&resolved.full_path)
                .map_err(|e| format!("Failed to read backup {target_filename}: {e}"))?;

            if target_path.exists() {
                let safety_dir = get_target_backup_dir_in(brain_root, &resolved.target);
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
            if !backup_dir_in(brain_root).exists() {
                return Ok("No backup directory found.".to_string());
            }
            let entries = collect_backup_entries_in(brain_root, &input.target);
            let (pruned, errors) = prune_entries(entries, keep_days);
            if !errors.is_empty() {
                return Err(format!(
                    "Pruned {pruned} backup(s), but failed to remove: {}",
                    errors.join(", ")
                ));
            }
            let scope = if input.target == BackupTargetEnum::All {
                "backup(s)".to_string()
            } else {
                format!("{} backup(s)", input.target.as_str())
            };
            if keep_days == 0 {
                if pruned > 0 {
                    Ok(format!("Deleted all {pruned} {scope}."))
                } else {
                    Ok(format!("No {scope} found."))
                }
            } else if pruned > 0 {
                Ok(format!(
                    "Pruned {pruned} {scope} older than {keep_days} days."
                ))
            } else {
                Ok(format!("No {scope} older than {keep_days} days found."))
            }
        }
        BackupAction::Delete => {
            let backup_file = input
                .backup_file
                .ok_or_else(|| "Error: backup_file is required for delete.".to_string())?;
            let resolved = resolve_backup_entry_in(brain_root, &backup_file)?;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_and_prune_respect_target_filter_and_keep_days_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        let about_dir = get_target_backup_dir_in(root, "about");
        let drafts_bdir = get_target_backup_dir_in(root, "drafts");
        ensure_dir(&about_dir).unwrap();
        ensure_dir(&drafts_bdir).unwrap();

        let old_about = about_dir.join("2020-01-01-about.md");
        let old_drafts = drafts_bdir.join("2020-01-01-drafts");
        let legacy_about = backup_dir_in(root).join("2020-01-02-about.md");
        let legacy_goals = backup_dir_in(root).join("2020-01-02-goals.md");
        fs::write(&old_about, "old about").unwrap();
        fs::write(&legacy_about, "legacy about").unwrap();
        fs::write(&legacy_goals, "legacy goals").unwrap();
        ensure_dir(&old_drafts).unwrap();
        fs::write(old_drafts.join("note.md"), "old draft").unwrap();

        let listed_about = execute_backup_in(
            root,
            BackupInput {
                action: BackupAction::List,
                target: BackupTargetEnum::About,
                backup_file: None,
                keep_days: None,
            },
        )
        .unwrap();
        assert!(listed_about.contains("about/2020-01-01-about.md"));
        assert!(listed_about.contains("2020-01-02-about.md"));
        assert!(!listed_about.contains("goals"));
        assert!(!listed_about.contains("drafts"));

        // Large keep_days must clamp rather than overflow NaiveDate.
        let keep_max = execute_backup_in(
            root,
            BackupInput {
                action: BackupAction::Prune,
                target: BackupTargetEnum::All,
                backup_file: None,
                keep_days: Some(u32::MAX),
            },
        )
        .unwrap();
        assert!(keep_max.contains("No backup(s) older than"));
        assert!(old_about.exists());
        assert!(old_drafts.exists());

        // keep_days = 0 scoped to About must not touch Drafts or legacy Goals.
        let deleted_about = execute_backup_in(
            root,
            BackupInput {
                action: BackupAction::Prune,
                target: BackupTargetEnum::About,
                backup_file: None,
                keep_days: Some(0),
            },
        )
        .unwrap();
        assert_eq!(deleted_about, "Deleted all 2 about backup(s).");
        assert!(!old_about.exists());
        assert!(!legacy_about.exists());
        assert!(old_drafts.exists());
        assert!(legacy_goals.exists());

        let pruned_drafts = execute_backup_in(
            root,
            BackupInput {
                action: BackupAction::Prune,
                target: BackupTargetEnum::Drafts,
                backup_file: None,
                keep_days: Some(7),
            },
        )
        .unwrap();
        assert!(pruned_drafts.contains("Pruned 1 drafts backup(s)"));
        assert!(!old_drafts.exists());
        assert!(legacy_goals.exists());
    }

    #[test]
    fn restore_acquires_memory_lock() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        let mem_dir = memory_dir_in(root);
        let about_bdir = get_target_backup_dir_in(root, "about");
        ensure_dir(&mem_dir).unwrap();
        ensure_dir(&about_bdir).unwrap();
        fs::write(mem_dir.join("about.md"), "live").unwrap();
        fs::write(about_bdir.join("2026-01-01-about.md"), "restored").unwrap();

        let guard = lock_memory();
        let root_buf = root.to_path_buf();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let res = execute_backup_in(
                &root_buf,
                BackupInput {
                    action: BackupAction::Restore,
                    target: BackupTargetEnum::About,
                    backup_file: Some("2026-01-01-about.md".to_string()),
                    keep_days: None,
                },
            );
            done_tx.send(res).unwrap();
        });
        started_rx.recv().unwrap();
        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_millis(100))
                .is_err(),
            "restore must wait for MEMORY_LOCK"
        );
        drop(guard);

        done_rx.recv().unwrap().unwrap();
        handle.join().unwrap();
        assert_eq!(fs::read_to_string(mem_dir.join("about.md")).unwrap(), "restored");
    }

    #[test]
    fn drafts_create_staging_leaves_no_partial_backup_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let src_dir = drafts_dir_in(root);
        let target_dir = get_target_backup_dir_in(root, "drafts");
        ensure_dir(&src_dir).unwrap();
        ensure_dir(&target_dir).unwrap();
        fs::write(src_dir.join("a.md"), "data").unwrap();

        let final_dest = target_dir.join("2026-12-27-drafts");
        let err = stage_drafts_backup(&src_dir, &target_dir, &final_dest, |_src, staging| {
            fs::create_dir_all(staging)?;
            fs::write(staging.join("partial.md"), "incomplete")?;
            Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "injected copy failure",
            ))
        })
        .unwrap_err();

        assert!(err.contains("injected copy failure"));
        assert!(!final_dest.exists());
        assert_eq!(fs::read_dir(&target_dir).unwrap().count(), 0);
    }

    #[test]
    fn drafts_restore_reports_safety_path_if_rollback_fails() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let drafts = drafts_dir_in(root);
        let staging = root.join(".drafts.staging");
        let safety = root.join("backups").join("drafts").join("2026-12-27-pre-restore-drafts");
        ensure_dir(&drafts).unwrap();
        ensure_dir(&staging).unwrap();
        ensure_dir(safety.parent().unwrap()).unwrap();
        fs::write(drafts.join("orig.md"), "orig").unwrap();
        fs::write(staging.join("new.md"), "new").unwrap();

        let mut call = 0;
        let err = activate_staged_drafts(&staging, &drafts, Some(&safety), |from, to| {
            call += 1;
            match call {
                1 => fs::rename(from, to),
                2 => Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "activate failed",
                )),
                _ => Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "rollback failed",
                )),
            }
        })
        .unwrap_err();

        assert!(err.contains("activate failed"));
        assert!(err.contains("rollback failed"));
        assert!(err.contains(&safety.display().to_string()));
        assert!(safety.exists());
        assert!(!staging.exists());
    }
}
