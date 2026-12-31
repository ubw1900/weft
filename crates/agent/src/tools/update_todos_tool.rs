use std::sync::Arc;

use crate::plan_document::{PlanDocument, PlanTodo, PlanTodoStatus, plan_items};
use crate::{AgentTool, Thread, ToolCallEventStream, ToolInput};
use agent_client_protocol::v2::schema as acp_v2;
use anyhow::Result;
use gpui::{App, SharedString, Task, WeakEntity};
use language_model::LanguageModelToolResultContent;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Track progress through a to-do list the user can see.
///
/// Use it only when building a plan whose to-dos were already created, or when
/// the user explicitly asks you to track progress. Skip it for any other task,
/// however many steps it has.
/// Send it in the same response as the tool calls that start the next to-do,
/// marking the finished one `completed` and the next one `in_progress` in one
/// call; keep at most one to-do in progress. When marking the last to-do
/// completed, write your final message first in that same response: the turn
/// ends after this call once every to-do is completed.
/// With `merge: true`, only the listed ids change and new ids are appended;
/// with `merge: false`, the list is replaced.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct UpdateTodosToolInput {
    /// Merge into the existing list by `id` (true) or replace the whole list (false).
    #[serde(default)]
    pub merge: bool,
    /// The to-dos to create or update.
    #[serde(deserialize_with = "super::deserialize_maybe_stringified")]
    pub todos: Vec<TodoUpdate>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TodoUpdate {
    /// Stable identifier of the to-do.
    pub id: String,
    /// Description of the step. Required for new to-dos; omit to keep the existing text.
    #[serde(default)]
    pub content: Option<String>,
    pub status: PlanTodoStatus,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UpdateTodosToolOutput {
    Updated { todos: Vec<PlanTodo> },
    Error { error: String },
}

impl From<UpdateTodosToolOutput> for LanguageModelToolResultContent {
    fn from(value: UpdateTodosToolOutput) -> Self {
        match value {
            UpdateTodosToolOutput::Updated { todos } => {
                let done = todos
                    .iter()
                    .filter(|todo| todo.status == PlanTodoStatus::Completed)
                    .count();
                format!("待办已更新（{done}/{} 已完成）。", todos.len()).into()
            }
            UpdateTodosToolOutput::Error { error } => error.into(),
        }
    }
}

pub struct UpdateTodosTool {
    thread: WeakEntity<Thread>,
}

impl UpdateTodosTool {
    pub fn new(thread: WeakEntity<Thread>) -> Self {
        Self { thread }
    }
}

fn apply_updates(mut todos: Vec<PlanTodo>, updates: Vec<TodoUpdate>, merge: bool) -> Vec<PlanTodo> {
    if !merge {
        todos.clear();
    }
    for update in updates {
        if let Some(todo) = todos.iter_mut().find(|todo| todo.id == update.id) {
            todo.status = update.status;
            if let Some(content) = update.content {
                todo.content = content;
            }
        } else {
            todos.push(PlanTodo {
                content: update.content.unwrap_or_else(|| update.id.clone()),
                id: update.id,
                status: update.status,
            });
        }
    }
    todos
}

impl AgentTool for UpdateTodosTool {
    type Input = UpdateTodosToolInput;
    type Output = UpdateTodosToolOutput;

    const NAME: &'static str = "update_todos";

    fn kind() -> acp_v2::ToolKind {
        acp_v2::ToolKind::Think
    }

    fn initial_title(
        &self,
        _input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        "更新待办".into()
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        let error = |error: String| UpdateTodosToolOutput::Error { error };
        cx.spawn(async move |cx| {
            let input = input.recv().await.map_err(|e| error(e.to_string()))?;
            let (fs, last_todos, build) = self
                .thread
                .read_with(cx, |thread, cx| {
                    let last_todos = thread
                        .last_tool_output(UpdateTodosTool::NAME)
                        .and_then(|output| {
                            serde_json::from_value::<Vec<PlanTodo>>(output.get("todos")?.clone())
                                .ok()
                        });
                    (
                        thread.project().read(cx).fs().clone(),
                        last_todos,
                        thread
                            .building_plan_path()
                            .map(|(path, follow_up)| (path.to_owned(), follow_up)),
                    )
                })
                .map_err(|e| error(e.to_string()))?;

            let plan = match build {
                Some((path, follow_up)) => fs
                    .load(&path)
                    .await
                    .ok()
                    .and_then(|text| PlanDocument::parse(&text).ok())
                    .filter(|plan| {
                        !follow_up || plan.frontmatter.todos.iter().any(PlanTodo::is_unfinished)
                    })
                    .map(|plan| (path, plan)),
                None => None,
            };
            // While building a plan, its file (kept in sync below) holds the list.
            let base = match &plan {
                Some((_, plan)) => plan.frontmatter.todos.clone(),
                None => last_todos.unwrap_or_default(),
            };
            let todos = apply_updates(base, input.todos, input.merge);

            event_stream.update_plan_items(plan_items(&todos));

            if let Some((path, mut plan)) = plan {
                plan.frontmatter.todos = todos.clone();
                let text = plan.to_markdown().map_err(|e| error(e.to_string()))?;
                fs.atomic_write(path, text)
                    .await
                    .map_err(|e| error(format!("无法回写计划文件：{e}")))?;
            }

            Ok(UpdateTodosToolOutput::Updated { todos })
        })
    }

    fn replay(
        &self,
        _input: Self::Input,
        output: Self::Output,
        event_stream: ToolCallEventStream,
        _cx: &mut App,
    ) -> Result<()> {
        if let UpdateTodosToolOutput::Updated { todos } = output {
            event_stream.update_plan_items(plan_items(&todos));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn todo(id: &str, status: PlanTodoStatus) -> PlanTodo {
        PlanTodo {
            id: id.into(),
            content: format!("step {id}"),
            status,
        }
    }

    #[test]
    fn merge_updates_existing_and_appends_new() {
        let base = vec![
            todo("a", PlanTodoStatus::Pending),
            todo("b", PlanTodoStatus::Pending),
        ];
        let updates = vec![
            TodoUpdate {
                id: "a".into(),
                content: None,
                status: PlanTodoStatus::Completed,
            },
            TodoUpdate {
                id: "c".into(),
                content: Some("step c".into()),
                status: PlanTodoStatus::InProgress,
            },
        ];
        let todos = apply_updates(base, updates, true);
        assert_eq!(
            todos,
            vec![
                todo("a", PlanTodoStatus::Completed),
                todo("b", PlanTodoStatus::Pending),
                todo("c", PlanTodoStatus::InProgress),
            ]
        );
    }

    #[test]
    fn replace_drops_unlisted_todos() {
        let base = vec![todo("a", PlanTodoStatus::Pending)];
        let updates = vec![TodoUpdate {
            id: "b".into(),
            content: Some("step b".into()),
            status: PlanTodoStatus::Pending,
        }];
        assert_eq!(
            apply_updates(base, updates, false),
            vec![todo("b", PlanTodoStatus::Pending)]
        );
    }
}
