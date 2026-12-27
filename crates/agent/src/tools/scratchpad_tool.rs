use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use agent_client_protocol::schema::v1 as acp;
use gpui::{App, Entity, SharedString, Task};
use project::Project;

use super::brain_memory_tool::{
    WORKING_NOTES_SECTION, atomic_write, brain_dir, build_entry_id, build_entry_markdown,
    ensure_dir, extract_working_notes_block, format_entry_block, get_clock_time, get_today_date,
    list_entries, serialize_entries,
};
use crate::{AgentTool, ToolCallEventStream, ToolInput};

static SCRATCHPAD_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn scratchpad_dir() -> PathBuf {
    brain_dir().join("scratch")
}

fn scratch_file() -> PathBuf {
    scratchpad_dir().join("scratchpad.md")
}

fn ensure_scratch_file() -> Result<(PathBuf, String), String> {
    let dir = scratchpad_dir();
    ensure_dir(&dir)?;
    let file_path = scratch_file();
    if !file_path.exists() {
        let content = format!("# 📝 Scratch Pad — Temporary Notes\n\n{WORKING_NOTES_SECTION}\n\n");
        atomic_write(&file_path, &content)?;
        return Ok((file_path, content));
    }

    let mut content = fs::read_to_string(&file_path)
        .map_err(|e| format!("Failed to read scratchpad: {e}"))?;
    if !content.contains(WORKING_NOTES_SECTION) {
        let separator = if content.ends_with("\n\n") {
            ""
        } else if content.ends_with('\n') {
            "\n"
        } else {
            "\n\n"
        };
        content = format!("{content}{separator}{WORKING_NOTES_SECTION}\n\n");
        atomic_write(&file_path, &content)?;
    }
    Ok((file_path, content))
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ScratchpadAction {
    #[default]
    List,
    Create,
    Read,
    Modify,
    Delete,
    Clear,
}

impl ScratchpadAction {
    fn as_str(&self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Create => "create",
            Self::Read => "read",
            Self::Modify => "modify",
            Self::Delete => "delete",
            Self::Clear => "clear",
        }
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ScratchpadInput {
    /// Action: `list`, `create` (requires `content`), `read` (optional `id`), `modify` (requires `id` and `content`), `delete` (requires `id`), or `clear`.
    #[serde(default)]
    action: ScratchpadAction,
    /// Text content for `create` or `modify`.
    content: Option<String>,
    /// Entry ID for `read`, `modify`, or `delete`.
    id: Option<String>,
}

pub struct ScratchpadTool {
    _project: Entity<Project>,
}

impl ScratchpadTool {
    pub fn new(project: Entity<Project>) -> Self {
        Self { _project: project }
    }
}

impl AgentTool for ScratchpadTool {
    type Input = ScratchpadInput;
    type Output = String;

    const NAME: &'static str = "scratchpad";

    fn description() -> SharedString {
        "Session-level working memory for multi-step tasks (intermediate findings, file paths, IDs, partial progress likely to scroll out of context). Skip for simple single-step work. Use `clear` when starting a fresh task, and `brain_memory` for permanent cross-session storage.".into()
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
            return "scratchpad".into();
        };
        let mut parts = vec![format!("action={}", input.action.as_str())];
        if let Some(id) = input.id.as_deref() {
            parts.push(format!("id={id}"));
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
                .spawn(async move { execute_scratchpad(input) })
                .await
        })
    }
}

fn execute_scratchpad(input: ScratchpadInput) -> Result<String, String> {
    let file_path = scratch_file();

    match input.action {
        ScratchpadAction::List => {
            if !file_path.exists() {
                return Ok("Scratchpad is empty.".to_string());
            }
            let content = fs::read_to_string(&file_path)
                .map_err(|e| format!("Failed to read scratchpad: {e}"))?;
            let block = extract_working_notes_block(&content);
            let entries = list_entries(&block.section);
            if entries.is_empty() {
                return Ok("Scratchpad is empty.".to_string());
            }
            let lines: Vec<String> = entries
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    let preview = e.content.lines().next().unwrap_or("No content");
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
                        preview
                    )
                })
                .collect();
            Ok(format!(
                "Scratchpad Entries ({}):\n\n{}",
                entries.len(),
                lines.join("\n\n")
            ))
        }
        ScratchpadAction::Read => {
            if !file_path.exists() {
                return match input.id {
                    Some(id) => Err(format!("Note {id} not found in scratchpad.")),
                    None => Ok("Scratchpad is empty.".to_string()),
                };
            }
            let content = fs::read_to_string(&file_path)
                .map_err(|e| format!("Failed to read scratchpad: {e}"))?;
            let block = extract_working_notes_block(&content);
            let entries = list_entries(&block.section);
            if let Some(id) = input.id {
                return entries
                    .iter()
                    .find(|e| e.id == id)
                    .map(format_entry_block)
                    .ok_or_else(|| format!("Note {id} not found in scratchpad."));
            }
            if entries.is_empty() {
                return Ok("Scratchpad is empty.".to_string());
            }
            Ok(entries
                .iter()
                .map(format_entry_block)
                .collect::<Vec<_>>()
                .join("\n\n---\n\n"))
        }
        ScratchpadAction::Create => {
            let text = input
                .content
                .ok_or_else(|| "Error: content required.".to_string())?;
            if text.trim().is_empty() {
                return Err("Error: content is empty.".to_string());
            }
            let _guard = SCRATCHPAD_LOCK
                .get_or_init(|| Mutex::new(()))
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let (file_path, content) = ensure_scratch_file()?;
            let block = extract_working_notes_block(&content);
            let date = get_today_date();
            let id = build_entry_id(&date);
            let entry_str = build_entry_markdown(&date, &id, &text);
            let updated_section = format!("{}\n\n{entry_str}", block.section.trim_end());
            atomic_write(
                &file_path,
                &format!("{}{updated_section}{}", block.before, block.after),
            )?;
            Ok(format!("Scratchpad note saved. ID: {id}"))
        }
        ScratchpadAction::Modify => {
            let id = input
                .id
                .ok_or_else(|| "Error: id required for modify.".to_string())?;
            let text = input
                .content
                .ok_or_else(|| "Error: content required for modify.".to_string())?;
            if text.trim().is_empty() {
                return Err("Error: content is empty.".to_string());
            }
            let _guard = SCRATCHPAD_LOCK
                .get_or_init(|| Mutex::new(()))
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !file_path.exists() {
                return Err(format!("Note {id} not found in scratchpad."));
            }
            let (file_path, content) = ensure_scratch_file()?;
            let block = extract_working_notes_block(&content);
            let mut entries = list_entries(&block.section);
            if let Some(target) = entries.iter_mut().find(|e| e.id == id) {
                target.content = text.trim().to_string();
                target.updated_time = Some(get_clock_time());
                let updated_section = serialize_entries(&entries);
                atomic_write(
                    &file_path,
                    &format!("{}{updated_section}{}", block.before, block.after),
                )?;
                Ok(format!("Scratchpad note {id} updated."))
            } else {
                Err(format!("Note {id} not found in scratchpad."))
            }
        }
        ScratchpadAction::Delete => {
            let id = input
                .id
                .ok_or_else(|| "Error: id required.".to_string())?;
            let _guard = SCRATCHPAD_LOCK
                .get_or_init(|| Mutex::new(()))
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !file_path.exists() {
                return Err(format!("Note {id} not found in scratchpad."));
            }
            let (file_path, content) = ensure_scratch_file()?;
            let block = extract_working_notes_block(&content);
            let mut entries = list_entries(&block.section);
            let original_len = entries.len();
            entries.retain(|e| e.id != id);
            if entries.len() < original_len {
                let updated_section = serialize_entries(&entries);
                atomic_write(
                    &file_path,
                    &format!("{}{updated_section}{}", block.before, block.after),
                )?;
                Ok(format!("Deleted note {id}."))
            } else {
                Err(format!("Note {id} not found in scratchpad."))
            }
        }
        ScratchpadAction::Clear => {
            let _guard = SCRATCHPAD_LOCK
                .get_or_init(|| Mutex::new(()))
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !file_path.exists() {
                return Ok("Scratchpad cleared.".to_string());
            }
            let (file_path, content) = ensure_scratch_file()?;
            let block = extract_working_notes_block(&content);
            let updated_section = format!("{WORKING_NOTES_SECTION}\n\n");
            atomic_write(
                &file_path,
                &format!("{}{updated_section}{}", block.before, block.after),
            )?;
            Ok("Scratchpad cleared.".to_string())
        }
    }
}
