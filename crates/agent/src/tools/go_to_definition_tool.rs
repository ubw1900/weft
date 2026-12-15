use std::fmt::Write;
use std::sync::Arc;

use super::symbol_locator::{LocationDisplay, SymbolLocator};
use crate::{AgentTool, ToolCallEventStream, ToolInput};
use agent_client_protocol::v2::schema as acp;
use gpui::{App, Entity, SharedString, Task};
use project::Project;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Jumps to the definition of a symbol using the language server.
///
/// Returns the file path and line number of the symbol's definition, along with a snippet of the source code at that location.
///
/// Prefer this over text search when you know a usage and need its definition.
///
/// Before using this tool, use read_file or grep to find the exact symbol name and line number of a usage you want to navigate from.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct GoToDefinitionToolInput {
    /// The symbol to find the definition of.
    pub symbol: SymbolLocator,
}

pub struct GoToDefinitionTool {
    project: Entity<Project>,
}

impl GoToDefinitionTool {
    pub fn new(project: Entity<Project>) -> Self {
        Self { project }
    }
}

impl AgentTool for GoToDefinitionTool {
    type Input = GoToDefinitionToolInput;
    type Output = String;

    const NAME: &'static str = "go_to_definition";

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Search
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        if let Ok(input) = input {
            format!("转到 `{}` 的定义", input.symbol.symbol_name).into()
        } else {
            "转到定义".into()
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<String, String>> {
        let project = self.project.clone();
        cx.spawn(async move |cx| {
            let input = input
                .recv()
                .await
                .map_err(|e| format!("接收工具输入失败: {e}"))?;

            if event_stream.project_only {
                project.read_with(cx, |project, cx| {
                    super::low_cost_code_search_tool::check_project_path(project, &input.symbol.file_path, cx)
                })?;
            }
            let resolved = input.symbol.resolve(&project, cx).await?;

            let definitions_task = project.update(cx, |project, cx| {
                project.definitions(&resolved.buffer, resolved.position, cx)
            });

            let definitions = definitions_task
                .await
                .map_err(|e| format!("转到定义失败:{e}"))?
                .unwrap_or_default();

            if definitions.is_empty() {
                return Ok(format!("未找到 '{}' 的定义。", input.symbol.symbol_name));
            }

            let mut output = String::new();

            if definitions.len() == 1 {
                write!(output, "`{}` 的定义:\n", input.symbol.symbol_name).ok();
            } else {
                write!(
                    output,
                    "找到 `{}` 的 {} 个定义:\n",
                    definitions.len(),
                    input.symbol.symbol_name
                )
                .ok();
            }

            for link in &definitions {
                let display = link
                    .target
                    .buffer
                    .read_with(cx, |_, cx| LocationDisplay::from_location(&link.target, cx));
                if event_stream.project_only && project.read_with(cx, |project, cx| {
                    super::low_cost_code_search_tool::check_project_path(project, &display.path, cx).is_err()
                }) {
                    continue;
                }
                write!(output, "\n## {display}\n").ok();
            }

            Ok(output)
        })
    }
}
