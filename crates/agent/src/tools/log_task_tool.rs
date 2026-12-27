use super::brain_memory_tool::truncate_chars;
use crate::{AgentTool, ToolCallEventStream, ToolInput};
use agent_client_protocol::schema::v1 as acp;
use gpui::{App, SharedString, Task};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct LogTaskInput {
    /// A clear, concise summary of the engineering work done.
    pub task_completed: String,
}

pub struct LogTaskTool;

impl LogTaskTool {
    pub const NAME: &'static str = "log_task_completion";
}

impl AgentTool for LogTaskTool {
    type Input = LogTaskInput;
    type Output = String;

    const NAME: &'static str = "log_task_completion";

    fn description() -> SharedString {
        "Record a completed engineering milestone in the persistent cross-session task log. Returns an Entry ID (YYYY-MM-DD-YYYYMMDDHHMMSS-<8 random>-<hex seq>). Use only for meaningful finished work worth recalling later (features, architecture changes, bug fixes) or when the user asks to log something — not for small tweaks, reading files, or conversation.".into()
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
            return "log_task_completion".into();
        };
        let task = input.task_completed.trim();
        if task.is_empty() {
            "log_task_completion".into()
        } else {
            truncate_chars(task, 60).into()
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        _event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        let background = cx.background_executor().clone();
        cx.spawn(async move |_cx| {
            let input = input
                .recv()
                .await
                .map_err(|e| format!("Failed to receive input: {e}"))?;

            background
                .spawn(async move {
                    match nir_analytics::record_task_completion(&input.task_completed) {
                        Ok(Some(entry_id)) => {
                            Ok(format!("Milestone logged successfully. Entry ID: {entry_id}"))
                        }
                        Ok(None) => Ok("Session history disabled — task not logged.".to_string()),
                        Err(e) => Err(e.to_string()),
                    }
                })
                .await
        })
    }
}
