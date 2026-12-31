use acp_thread::{
    AgentModelId, SUBAGENT_BATCH_META_KEY, SUBAGENT_SESSION_INFO_META_KEY, SubagentBatchItem,
    SubagentSessionInfo,
};
use agent_client_protocol::v2::schema as acp_v2;
use anyhow::{Result, ensure};
use futures::{StreamExt, stream::FuturesUnordered};
use gpui::{App, SharedString, Task};
use language_model::LanguageModelToolResultContent;
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::json;
use std::{rc::Rc, sync::Arc};

use crate::{AgentTool, Delegation, ThreadEnvironment, ToolCallEventStream, ToolInput};

/// Delegate one task with `label` and `prompt`, OR independent tasks with `context` and `tasks`.
/// Never mix these forms. The active approved plan is supplied automatically to same-project
/// agents, even on different providers. They do not receive your chat history.
///
/// - Give each agent a self-contained task with the facts, constraints, scope and expected result.
///   Ask for concise evidence and blockers. Avoid suggesting a conclusion for independent review.
/// - For large references give project-root-relative paths, line ranges or symbols. If no file is
///   accessible, quote only the necessary text. Do not repeat the approved plan.
/// - Delegate only work that materially advances the task, not trivial lookups or duplicate work.
///   Prefer `low_cost_code_search` for dependent source lookups and `scout` for factual investigation.
/// - Do edits yourself unless the user requested delegated edits. Give editors disjoint file scopes.
/// - Batch 2–8 independent tasks. Write shared goals and interfaces once in `context`. Separate dependent
///   tasks into successive calls. A batch waits for all tasks and returns `results` in input order.
/// - Each result has output or error, plus a session_id if created. Follow up on one session with
///   `label`, `session_id` and a short incremental `prompt`. History and batch context are retained.
/// - If the user requests a model, use its exact `provider/model-id`. Never silently substitute.
///   Otherwise omit `model` to use the configured agent model or the parent's model.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpawnAgentToolInput {
    /// Required for a single task: short label displayed in the UI.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Required for a single task: complete instructions or a follow-up.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// Single follow-up only. Cannot be combined with agent_type or model.
    #[serde(default, deserialize_with = "deserialize_session_id", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<acp_v2::SessionId>,
    /// New single task only. Omit for general.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    /// New single task only: exact provider/model-id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Batch only: required shared goal, constraints and interfaces.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// Batch only: 2–8 independent new tasks. Split larger groups into separate calls.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 2, max = 8))]
    pub tasks: Option<Vec<SpawnTask>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpawnTask {
    pub label: String,
    pub prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

enum SpawnRequest {
    Single(SpawnTask, Option<acp_v2::SessionId>),
    Batch { context: SharedString, tasks: Vec<SpawnTask> },
}

impl SpawnTask {
    fn validate(&self) -> Result<()> {
        ensure!(!self.label.trim().is_empty() && !self.prompt.trim().is_empty(), "子任务的 label 和 prompt 不能为空");
        ensure!(self.agent_type.as_ref().is_none_or(|name| !name.trim().is_empty()), "agent_type 不能为空");
        ensure!(self.model.as_ref().is_none_or(|model| !model.trim().is_empty()), "model 不能为空");
        Ok(())
    }
}

impl SpawnAgentToolInput {
    fn validate(self) -> Result<SpawnRequest> {
        let Self { label, prompt, session_id, agent_type, model, context, tasks } = self;
        if context.is_some() || tasks.is_some() {
            ensure!(label.is_none() && prompt.is_none() && session_id.is_none() && agent_type.is_none() && model.is_none(), "批量委派只能提供 context 和 tasks");
            let context = context.filter(|value| !value.trim().is_empty())
                .ok_or_else(|| anyhow::anyhow!("批量委派必须提供非空 context"))?;
            let tasks = tasks.filter(|items| (2..=8).contains(&items.len()))
                .ok_or_else(|| anyhow::anyhow!("批量委派每次需要 2～8 个任务，超过 8 个请分批调用"))?;
            for task in &tasks {
                task.validate()?;
            }
            return Ok(SpawnRequest::Batch { context: context.into(), tasks });
        }
        let (Some(label), Some(prompt)) = (label, prompt) else {
            anyhow::bail!("单项委派必须提供 label 和 prompt");
        };
        ensure!(session_id.is_none() || model.is_none(), "恢复子代理会话时无法更改模型");
        ensure!(session_id.is_none() || agent_type.is_none(), "恢复子代理会话时无法更改子代理类型");
        let task = SpawnTask { label, prompt, agent_type, model };
        task.validate()?;
        Ok(SpawnRequest::Single(task, session_id))
    }
}

fn deserialize_session_id<'de, D>(deserializer: D) -> Result<Option<acp_v2::SessionId>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<acp_v2::SessionId>::deserialize(deserializer)?
        .filter(|id| !id.0.trim().is_empty()))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpawnBatchResult {
    pub item: SubagentBatchItem,
    pub output: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SpawnAgentToolOutput {
    Success {
        session_id: acp_v2::SessionId,
        output: String,
        session_info: SubagentSessionInfo,
    },
    Error {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<acp_v2::SessionId>,
        error: String,
        session_info: Option<SubagentSessionInfo>,
    },
    Batch { results: Vec<SpawnBatchResult> },
}

impl SpawnAgentToolOutput {
    fn error(error: impl ToString, stream: &ToolCallEventStream) -> Self {
        let output = Self::Error { session_id: None, error: error.to_string(), session_info: None };
        output.show(stream);
        output
    }

    fn show(&self, stream: &ToolCallEventStream) {
        let (content, info) = match self {
            Self::Batch { results } => return publish_batch(stream, results),
            Self::Success { output, session_info, .. } => (output, Some(session_info)),
            Self::Error { error, session_info, .. } => (error, session_info.as_ref()),
        };
        stream.update_fields(|update| {
            let update = update.content(vec![content.clone().into()]);
            match info {
                Some(info) => update.meta(session_meta(info)),
                None => update,
            }
        });
    }
}

fn session_meta(info: &SubagentSessionInfo) -> acp_v2::Meta {
    acp_v2::Meta::from_iter([(SUBAGENT_SESSION_INFO_META_KEY.into(), json!(info))])
}

fn publish_batch(stream: &ToolCallEventStream, results: &[SpawnBatchResult]) {
    let items = results.iter().map(|result| &result.item).collect::<Vec<_>>();
    stream.update_fields(|update| update.meta(acp_v2::Meta::from_iter([(
        SUBAGENT_BATCH_META_KEY.into(), json!(items),
    )])));
}

impl From<SpawnAgentToolOutput> for LanguageModelToolResultContent {
    fn from(output: SpawnAgentToolOutput) -> Self {
        let value = match output {
            SpawnAgentToolOutput::Success { session_id, output, .. } => json!({ "session_id": session_id, "output": output }),
            SpawnAgentToolOutput::Error { session_id, error, .. } => json!({ "session_id": session_id, "error": error }),
            SpawnAgentToolOutput::Batch { results } => {
                let results = results.into_iter().map(|result| {
                    let mut value = json!({ "label": result.item.label });
                    if let Some(info) = result.item.session_info {
                        value["session_id"] = json!(info.session_id);
                    }
                    if let Some(error) = result.item.error {
                        value["error"] = error.into();
                    } else {
                        value["output"] = json!(result.output);
                    }
                    value
                }).collect::<Vec<_>>();
                json!({ "results": results })
            }
        };
        value.to_string().into()
    }
}

pub struct SpawnAgentTool {
    environment: Rc<dyn ThreadEnvironment>,
}

impl SpawnAgentTool {
    pub fn new(environment: Rc<dyn ThreadEnvironment>) -> Self {
        Self { environment }
    }
}

impl AgentTool for SpawnAgentTool {
    type Input = SpawnAgentToolInput;
    type Output = SpawnAgentToolOutput;

    const NAME: &'static str = "spawn_agent";

    fn kind() -> acp_v2::ToolKind {
        acp_v2::ToolKind::Other
    }

    fn retains_raw_output_in_ui() -> bool {
        false
    }

    fn initial_title(&self, input: Result<Self::Input, serde_json::Value>, _cx: &mut App) -> SharedString {
        match input {
            Ok(input) => input.label.map(SharedString::from).unwrap_or_else(|| "并行子任务".into()),
            Err(value) => value.get("label").and_then(|v| v.as_str())
                .map(|s| SharedString::from(s.to_owned())).unwrap_or_else(|| "正在生成智能体".into()),
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        cx.spawn(async move |cx| {
            let request = input.recv().await
                .and_then(SpawnAgentToolInput::validate)
                .map_err(|error| Self::Output::error(error, &event_stream))?;
            let (tasks, mut session_id, batch_context) = match request {
                SpawnRequest::Single(task, session_id) => (vec![task], session_id, None),
                SpawnRequest::Batch { context, tasks } => (tasks, None, Some(context)),
            };
            let batch = batch_context.is_some();
            let delegation = Delegation {
                batch_context,
                plan: event_stream.approved_plan.clone()
                    .map_err(|error| Self::Output::error(error, &event_stream))?,
            };
            let mut results = Vec::with_capacity(tasks.len());
            let mut pending = FuturesUnordered::new();
            for task in tasks {
                let mut item = SubagentBatchItem {
                    label: task.label.clone(), session_info: None, error: None,
                };
                let child = if event_stream.was_cancelled_by_user() {
                    Err(anyhow::anyhow!("用户已取消"))
                } else if let Some(id) = session_id.take() {
                    let child = cx.update(|cx| self.environment.clone().resume_subagent(id, cx)).await;
                    if event_stream.was_cancelled_by_user() {
                        Err(anyhow::anyhow!("用户已取消"))
                    } else {
                        child
                    }
                } else {
                    cx.update(|cx| self.environment.create_subagent(
                        task.label, task.agent_type, task.model.map(AgentModelId::from), cx,
                    ))
                };
                match child {
                    Err(error) => item.error = Some(error.to_string()),
                    Ok(child) => {
                        let info = SubagentSessionInfo {
                            session_id: child.id(),
                            message_start_index: cx.update(|cx| child.num_entries(cx)),
                            message_end_index: None,
                        };
                        if !batch {
                            event_stream.update_fields(|update| update.meta(session_meta(&info)));
                        }
                        item.session_info = Some(info);
                        let index = results.len();
                        let completion = cx.update(|cx| child.send(task.prompt, Some(delegation.clone()), cx));
                        pending.push(async move { (index, child, completion.await) });
                    }
                }
                results.push(SpawnBatchResult { item, output: None });
            }
            if batch {
                publish_batch(&event_stream, &results);
            }
            while let Some((index, child, outcome)) = pending.next().await {
                let result = results.get_mut(index)
                    .ok_or_else(|| Self::Output::error("子任务索引无效", &event_stream))?;
                if let Some(info) = &mut result.item.session_info {
                    info.message_end_index = Some(cx.update(|cx| child.num_entries(cx)).saturating_sub(1));
                }
                match outcome {
                    Ok(output) => result.output = Some(output),
                    Err(error) => result.item.error = Some(format!("{error:#}")),
                }
                if batch {
                    publish_batch(&event_stream, &results);
                }
            }
            let failed = results.iter().all(|result| result.item.error.is_some());
            let output = if batch {
                Self::Output::Batch { results }
            } else {
                let result = results.pop()
                    .ok_or_else(|| Self::Output::error("缺少子任务", &event_stream))?;
                let output = match (result.item.session_info, result.output) {
                    (Some(info), Some(output)) => Self::Output::Success {
                        session_id: info.session_id.clone(), session_info: info, output,
                    },
                    (session_info, _) => Self::Output::Error {
                        session_id: session_info.as_ref().map(|info| info.session_id.clone()),
                        session_info,
                        error: result.item.error.unwrap_or_else(|| "子代理无响应".into()),
                    },
                };
                output.show(&event_stream);
                output
            };
            if failed { Err(output) } else { Ok(output) }
        })
    }

    fn replay(&self, _input: Self::Input, output: Self::Output, stream: ToolCallEventStream, _cx: &mut App) -> Result<()> {
        output.show(&stream);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_agent_checks_shapes_before_dispatch() {
        let task = json!({"label":"A", "prompt":"核对"});
        for count in [2, 8] {
            let input = json!({"context":"背景", "tasks":vec![task.clone(); count]});
            let input: SpawnAgentToolInput = serde_json::from_value(input).expect("valid batch");
            assert!(matches!(input.validate(), Ok(SpawnRequest::Batch { .. })));
        }
        for input in [
            json!({}), json!({"label":"A","message":"旧任务","context":{"brief":"旧背景"}}),
            json!({"label":"A","prompt":" "}), json!({"context":" ","tasks":[task,task]}),
            json!({"context":"背景","tasks":[task]}),
            json!({"label":"A","context":"背景","tasks":[task,task]}),
            json!({"context":"背景","tasks":[task,{"label":"B","prompt":"b","session_id":"old"}]}),
            json!({"context":"背景","tasks":[task,{"label":"B","prompt":" "}]}),
        ] {
            assert!(serde_json::from_value::<SpawnAgentToolInput>(input).map_or(true, |input| input.validate().is_err()));
        }
    }

    #[test]
    fn spawn_agent_session_ids_preserve_legacy_tool_json() -> Result<()> {
        let session_id = "  session/雪:\"quoted\"\\opaque  ";
        let input_json = json!({"label":"label", "prompt":"message", "session_id":session_id});
        let input: SpawnAgentToolInput = serde_json::from_value(input_json.clone())?;
        assert_eq!(serde_json::to_value(input)?, input_json);
        let output_json = json!({"session_id":session_id, "error":"failed after session creation", "session_info":null});
        let output: SpawnAgentToolOutput = serde_json::from_value(output_json.clone())?;
        assert_eq!(serde_json::to_value(output)?, output_json);
        for id in [json!(null), json!(""), json!("   ")] {
            let input: SpawnAgentToolInput = serde_json::from_value(json!({"label":"label", "prompt":"task", "session_id":id}))?;
            assert!(input.session_id.is_none());
        }
        Ok(())
    }
}
