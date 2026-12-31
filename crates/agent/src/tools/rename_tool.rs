use std::fmt::Write;
use std::sync::Arc;

use agent_client_protocol::v2::schema as acp;
use collections::HashSet;
use gpui::{App, Entity, SharedString, Task, WeakEntity};
use project::Project;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::symbol_locator::SymbolLocator;
use crate::{AgentTool, Thread, ToolCallEventStream, ToolInput};

/// Renames a symbol across the project using the language server.
///
/// This performs a semantic rename, updating all references to the symbol across all files in the project. The language server determines which occurrences to rename based on the symbol's type and scope.
///
/// Before using this tool, use read_file or grep to find the exact symbol name and line number.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct RenameToolInput {
    /// The symbol to rename.
    pub symbol: SymbolLocator,

    /// The new name for the symbol.
    pub new_name: String,
}

pub struct RenameTool {
    project: Entity<Project>,
    thread: WeakEntity<Thread>,
}

impl RenameTool {
    pub fn new(project: Entity<Project>, thread: WeakEntity<Thread>) -> Self {
        Self { project, thread }
    }
}

impl AgentTool for RenameTool {
    type Input = RenameToolInput;
    type Output = String;

    const NAME: &'static str = "rename_symbol";

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Other
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        if let Ok(input) = input {
            format!(
                "将 `{}` 重命名为 `{}`",
                input.symbol.symbol_name, input.new_name
            )
            .into()
        } else {
            "重命名符号".into()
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

            let resolved = input.symbol.resolve(&project, &event_stream, cx).await?;
            let (review, request) = event_stream.collaboration.as_ref()
                .map(|_| futures::channel::oneshot::channel())
                .unzip();
            let rename_task = project.update(cx, |project, cx| {
                project.perform_rename_with_review(
                    resolved.buffer.clone(),
                    resolved.position,
                    input.new_name.clone(),
                    None,
                    review,
                    cx,
                )
            });
            if let (Some(binding), Some(request)) = (&event_stream.collaboration, request)
                && let Ok(review) = request.await
            {
                let decision = binding.authorize_rename(review.paths, &self.thread, &event_stream, cx).await;
                review.response.send(decision).map_err(|_| "重命名请求已取消")?;
            }
            let transaction = rename_task.await.map_err(|e| format!("重命名失败:{e}"))?;

            if transaction.0.is_empty() {
                return Ok(format!(
                    "未进行任何更改。语言服务器无法重命名 '{}'。",
                    input.symbol.symbol_name
                ));
            }

            let buffers = transaction.0.keys().cloned().collect::<HashSet<_>>();
            project
                .update(cx, |project, cx| project.save_buffers(buffers, cx))
                .await
                .map_err(|e| format!("重命名成功,但保存重命名后的文件失败:{e}"))?;

            event_stream.goal_renamed(&input.symbol.symbol_name, &input.new_name, transaction.0.len());
            let mut output = format!(
                "已将 `{}` 重命名为 `{}`,涉及 {} 个文件:\n",
                input.symbol.symbol_name,
                input.new_name,
                transaction.0.len()
            );

            for (buffer, _) in &transaction.0 {
                buffer.read_with(cx, |buffer, cx| {
                    let path = buffer
                        .file()
                        .map(|f| f.full_path(cx).display().to_string())
                        .unwrap_or_else(|| "<未命名>".to_string());
                    writeln!(output, "- {path}").ok();
                });
            }

            Ok(output)
        })
    }
}
