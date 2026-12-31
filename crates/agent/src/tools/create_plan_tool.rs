use std::path::PathBuf;
use std::sync::Arc;

use crate::plan_document::{
    PlanDocument, PlanFrontmatter, PlanTodo, PlanTodoStatus, new_plan_file_name, plans_dir,
};
use crate::{AgentTool, Thread, ToolCallEventStream, ToolInput};
use agent_client_protocol::v2::schema as acp_v2;
use anyhow::Result;
use gpui::{App, SharedString, Task, WeakEntity};
use language_model::LanguageModelToolResultContent;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Present an implementation plan to the user for review.
///
/// Call this at the end of plan mode, once you have researched enough to write
/// a concrete plan. The plan is saved as a markdown file and shown to the user,
/// who decides when to build it and with which model. Calling it again without
/// `name` revises the plan this conversation already created.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct CreatePlanToolInput {
    /// A short 3-6 word name for a new plan. Omit it when revising the plan this
    /// conversation already created.
    #[serde(default)]
    pub name: Option<String>,
    /// A 1-2 sentence summary of what the plan accomplishes.
    pub overview: String,
    /// The complete plan in markdown. Start with a level-1 heading as its title.
    pub plan: String,
    /// The implementation steps, in order.
    #[serde(default, deserialize_with = "super::deserialize_maybe_stringified")]
    pub todos: Vec<CreatePlanTodo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CreatePlanTodo {
    /// A short, stable, kebab-case identifier, such as `add-settings`.
    pub id: String,
    /// What this step does, in one sentence.
    pub content: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CreatePlanToolOutput {
    Created { path: PathBuf, name: String },
    Error { error: String },
}

impl From<CreatePlanToolOutput> for LanguageModelToolResultContent {
    fn from(value: CreatePlanToolOutput) -> Self {
        match value {
            CreatePlanToolOutput::Created { path, .. } => format!(
                "计划已保存到 {}，正在等待用户审阅。不要开始实施，等待用户确认或提出修改。",
                path.display()
            )
            .into(),
            CreatePlanToolOutput::Error { error } => error.into(),
        }
    }
}

pub struct CreatePlanTool {
    thread: WeakEntity<Thread>,
}

impl CreatePlanTool {
    pub fn new(thread: WeakEntity<Thread>) -> Self {
        Self { thread }
    }
}

impl AgentTool for CreatePlanTool {
    type Input = CreatePlanToolInput;
    type Output = CreatePlanToolOutput;

    const NAME: &'static str = "create_plan";

    fn kind() -> acp_v2::ToolKind {
        acp_v2::ToolKind::Think
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        match input {
            Ok(CreatePlanToolInput {
                name: Some(name), ..
            }) if !name.is_empty() => name.into(),
            _ => "正在生成计划".into(),
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        let error = |error: String| CreatePlanToolOutput::Error { error };
        cx.spawn(async move |cx| {
            let input = input.recv().await.map_err(|e| error(e.to_string()))?;
            let (fs, session_id, current_plan) = self
                .thread
                .read_with(cx, |thread, cx| {
                    (
                        thread.project().read(cx).fs().clone(),
                        thread.id().to_string(),
                        thread.current_plan_path(),
                    )
                })
                .map_err(|e| error(e.to_string()))?;

            let (path, previous) = match (&input.name, current_plan) {
                (None, Some(path)) => {
                    let previous = fs
                        .load(&path)
                        .await
                        .ok()
                        .and_then(|text| PlanDocument::parse(&text).ok());
                    (path, previous)
                }
                (name, _) => (
                    plans_dir().join(new_plan_file_name(name.as_deref().unwrap_or("plan"))),
                    None,
                ),
            };

            let mut document = PlanDocument {
                frontmatter: PlanFrontmatter {
                    name: String::new(),
                    overview: input.overview,
                    todos: input
                        .todos
                        .into_iter()
                        .map(|todo| PlanTodo {
                            // Revisions keep the progress of steps that survived.
                            status: previous
                                .as_ref()
                                .and_then(|previous| {
                                    previous.frontmatter.todos.iter().find(|t| t.id == todo.id)
                                })
                                .map_or(PlanTodoStatus::Pending, |t| t.status),
                            id: todo.id,
                            content: todo.content,
                        })
                        .collect(),
                    session_id: Some(session_id),
                },
                body: input.plan,
            };
            document.frontmatter.name = input
                .name
                .or_else(|| previous.map(|previous| previous.frontmatter.name))
                .unwrap_or_else(|| document.title().to_string());

            let text = document.to_markdown().map_err(|e| error(e.to_string()))?;
            fs.create_dir(&plans_dir())
                .await
                .map_err(|e| error(format!("无法创建计划目录：{e}")))?;
            fs.atomic_write(path.clone(), text)
                .await
                .map_err(|e| error(format!("无法写入计划文件：{e}")))?;

            event_stream.update_fields(|update| update.title(document.frontmatter.name.clone()));
            Ok(CreatePlanToolOutput::Created {
                path,
                name: document.frontmatter.name,
            })
        })
    }
}
