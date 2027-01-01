use super::*;
use crate::db::{AntigravityRecovery, ThreadsDatabase};
use acp_thread::AcpThread;
use sha2::Digest as _;
use agent_client_protocol::v1::schema as acp;
use agent_servers::{
    AcpConnection, AntigravityModelCatalog, AntigravityPromptUsage, AntigravityTools,
    AntigravityWorkspace, EmbeddedAntigravitySession, antigravity_model_cost_info, antigravity_model_id,
};
use language_model::AcpRolloverReason;
use std::task::Poll;

pub(super) struct Recovery {
    synced_up_to: usize,
    retryable_user: bool,
    pub(super) point: Shared<Task<Option<Arc<AntigravityRecovery>>>>,
}

impl Recovery {
    pub(super) fn loaded(point: Arc<AntigravityRecovery>) -> Self {
        Self {
            synced_up_to: point.synced_up_to,
            retryable_user: point.cancelled_user_id.is_some(),
            point: Task::ready(Some(point)).shared(),
        }
    }
}

pub(super) fn context_snapshot(usage: TokenUsage, max_tokens: u64) -> acp_thread::TokenUsage {
    acp_thread::TokenUsage {
        max_tokens,
        used_tokens: usage.total_tokens(),
        input_tokens: total_input_tokens(usage),
        output_tokens: usage.output_tokens,
        ..Default::default()
    }
}

fn history_digest(messages: &[Arc<Message>]) -> Result<String> {
    let mut digest = Sha256::new();
    for message in messages {
        let mut value = serde_json::to_value(message)?;
        value.sort_all_objects();
        digest.update(serde_json::to_vec(&value)?);
        digest.update(b"\n");
    }
    Ok(format!("{:x}", digest.finalize()))
}

pub(super) struct Session {
    backend: Rc<EmbeddedAntigravitySession>,
    updates: mpsc::UnboundedReceiver<acp::SessionUpdate>,
    synced_up_to: usize,
    configuration: Option<Task<Result<()>>>,
    cancelled: Option<CancelledTurn>,
    login_scope: String,
}

struct CancelledTurn {
    history: Vec<Arc<Message>>,
    settled: Shared<Task<bool>>,
}

impl CancelledTurn {
    fn capture(
        messages: &[Arc<Message>],
        synced_up_to: usize,
        has_output: bool,
        settled: Shared<Task<bool>>,
    ) -> Option<Self> {
        // agy#1916: text and tool steps can diverge between the two histories on cancel.
        if has_output {
            return None;
        }
        Some(Self { history: messages.get(..synced_up_to)?.to_vec(), settled })
    }

    fn matches_history(&self, messages: &[Arc<Message>]) -> bool {
        let Some(prefix) = messages.get(..self.history.len()) else { return false };
        self.history.iter().zip(prefix).enumerate().all(|(index, (saved, current))| {
            if Arc::ptr_eq(saved, current) { return true; }
            // Match the on-disk rule: only the retried user's local ID may change.
            if index + 1 == self.history.len()
                && let (Message::User(saved), Message::User(current)) = (saved.as_ref(), current.as_ref())
            {
                let mut retry = current.clone();
                retry.id = saved.id.clone();
                return saved == &retry;
            }
            saved == current
        })
    }
}

pub(super) struct Compaction<'a> {
    pub(super) id: &'a acp_thread::ContextCompactionId,
    pub(super) end_ix: usize,
    pub(super) text: &'a mut String,
}

pub(super) struct ActiveTurn {
    session: Session,
    compacting: bool,
    prompt: Task<Result<acp::PromptResponse>>,
    submitted_up_to: usize,
    history_changed: bool,
    reported_context: bool,
}

impl ActiveTurn {
    pub(super) fn can_restore_unsent(&self) -> bool {
        self.session.backend.prompt_not_accepted() && self.cancel_reason().is_none()
    }

    fn cancel_reason(&self) -> Option<AcpRolloverReason> {
        if self.history_changed {
            Some(AcpRolloverReason::HistoryChanged)
        } else {
            self.session.backend.cancellation_blocker()
        }
    }
}

struct Tools {
    thread: WeakEntity<Thread>,
    owner: WeakEntity<AcpThread>,
}

impl AntigravityTools for Tools {
    fn system_prompt(&self, model: &str, defer_system_information: bool, cx: &App) -> Result<String> {
        self.thread.read_with(cx, |thread, cx| {
            ensure!(
                crate::antigravity_tools::context_matches_worktrees(
                    thread.project_context.read(cx), thread.project.read(cx), cx,
                ),
                "工作区目录仍在更新，请重新发送"
            );
            thread.external_system_prompt(model, defer_system_information, cx)
        })?
    }

    fn catalog(&self, cx: &mut App) -> Vec<serde_json::Value> {
        self.thread.read_with(cx, |thread, cx| thread.external_catalog(cx)).log_err().unwrap_or_default()
    }

    fn begin(&self, _: Vec<acp_v2::ContentBlock>, cx: &mut App) -> Result<Option<String>> {
        self.thread.read_with(cx, |thread, cx| {
            let compacting = thread.running_turn.as_ref().and_then(|turn| turn.antigravity.as_ref())
                .is_some_and(|active| active.compacting);
            (thread.is_plan_mode() && !compacting).then(|| thread.plan_mode_reminder(cx))
        })
    }

    fn history_handoff(&self, budget: usize, cx: &App) -> Result<Vec<acp_v2::ContentBlock>> {
        self.thread.read_with(cx, |thread, _| {
            let active = thread.running_turn.as_ref().and_then(|turn| turn.antigravity.as_ref())
                .context("Antigravity 请求已取消")?;
            ensure!(!active.history_changed, "Antigravity 对话历史已变化，请重新发送");
            let pending = thread.messages.get(active.session.synced_up_to..active.submitted_up_to)
                .context("Antigravity 对话历史已变化")?;
            // The summary prompt is not a message in the thread, so even a trailing user message is history.
            if active.compacting {
                return history_blocks(pending, budget);
            }
            // A switch between native tool rounds can follow either a tool result or its compaction.
            let history = match pending.split_last() {
                Some((last, history)) if matches!(last.as_ref(), Message::User(_) | Message::Resume) => history,
                _ => pending,
            };
            history_blocks(history, budget)
        })?
    }

    fn update_tool_preview(&self, id: &str, name: &str, pending: bool, cx: &mut App) {
        self.thread.update(cx, |thread, cx| {
            if thread.running_turn.as_ref().and_then(|turn| turn.antigravity.as_ref())
                .is_some_and(|active| !active.compacting)
            {
                thread.update_external_tool_preview(id, name, pending, cx);
            }
        }).log_err();
    }

    fn call(
        &self,
        name: &str,
        arguments: serde_json::Value,
        cancellation: watch::Receiver<bool>,
        cx: &mut App,
    ) -> Task<Result<serde_json::Value>> {
        let call = self.thread.update(cx, |thread, cx| {
            let active = thread.running_turn.as_ref().and_then(|turn| turn.antigravity.as_ref())
                .context("Antigravity 请求已结束")?;
            ensure!(!active.compacting, "压缩对话时不能调用工具，请直接返回摘要");
            thread.drain_antigravity_updates(cx);
            thread.external_call(self.owner.clone(), name, arguments, cancellation, cx)
        });
        match call {
            Ok(Ok(task)) => task,
            Ok(Err(error)) | Err(error) => Task::ready(Err(error)),
        }
    }

    fn finish(&self, _: &mut App) {}

    fn bind(&self, _: &Entity<AcpThread>, _: &mut App) -> Result<()> {
        anyhow::bail!("嵌入式工具已绑定主对话")
    }

    fn history(&self, _: &App) -> Result<serde_json::Value> {
        anyhow::bail!("嵌入式会话使用主对话历史")
    }

    fn restore(&self, _: serde_json::Value, _: &mut App) -> Result<Vec<(String, serde_json::Value)>> {
        anyhow::bail!("嵌入式会话使用主对话历史")
    }

    fn replay(&self, _: &mut App) -> Result<()> {
        anyhow::bail!("嵌入式会话使用主对话历史")
    }
}

struct PendingEdit {
    acp_id: String,
    name: String,
    message_ix: usize,
    id: LanguageModelToolUseId,
}

impl PendingEdit {
    fn cancel(self, events: &ThreadEventStream) {
        events.update_tool_call_fields(&scoped_tool_call_id(self.message_ix, &self.id), |update| {
            update.status(acp_v2::ToolCallStatus::Cancelled)
        });
    }
}

#[derive(Default)]
pub(super) struct EditPreviews {
    pending: Vec<PendingEdit>,
    // MCP can arrive before its ACP announcement on the other transport.
    unannounced: HashMap<String, usize>,
}

impl RunningTurn {
    pub(super) fn clear_edit_previews(&mut self) {
        for edit in self.edit_previews.pending.drain(..) {
            edit.cancel(&self.event_stream);
        }
    }

    pub(super) fn external_tool_id(&mut self, name: &str, message_ix: usize) -> LanguageModelToolUseId {
        if matches!(name, EditFileTool::NAME | WriteFileTool::NAME) {
            let previews = &mut self.edit_previews;
            if let Some(index) = previews.pending.iter().position(|edit| edit.name == name) {
                let edit = previews.pending.remove(index);
                if edit.message_ix == message_ix {
                    return edit.id;
                }
                edit.cancel(&self.event_stream);
            } else {
                *previews.unannounced.entry(name.to_owned()).or_default() += 1;
            }
        }
        new_external_tool_id()
    }
}

fn new_external_tool_id() -> LanguageModelToolUseId {
    LanguageModelToolUseId::from(format!("weft-{}", uuid::Uuid::new_v4()))
}

impl Thread {
    // Thought chunks are queued, whereas the MCP bridge calls us synchronously.
    // Flush earlier chunks before inserting a tool row, regardless of which transport wins.
    fn drain_antigravity_updates(&mut self, cx: &mut Context<Self>) {
        while let Some(turn) = self.running_turn.as_mut()
            && let Some(active) = &mut turn.antigravity
            && let Ok(update) = active.session.updates.try_recv()
        {
            let events = turn.event_stream.clone();
            self.handle_antigravity_update(update, &events, None, cx);
        }
    }

    pub(crate) fn update_external_tool_preview(
        &mut self,
        id: &str,
        name: &str,
        pending: bool,
        cx: &mut Context<Self>,
    ) {
        if !matches!(name, EditFileTool::NAME | WriteFileTool::NAME) {
            return;
        }
        if pending {
            self.drain_antigravity_updates(cx);
        }
        let Some(turn) = self.running_turn.as_mut() else { return };
        let previews = &mut turn.edit_previews;
        if !pending {
            if let Some(index) = previews.pending.iter().position(|edit| edit.acp_id == id) {
                previews.pending.remove(index).cancel(&turn.event_stream);
            }
            return;
        }
        if let Some(count) = previews.unannounced.get_mut(name) && *count > 0 {
            *count -= 1;
            return;
        }
        // ACP and MCP IDs are unrelated. Reserve only an anonymous UI row; the MCP
        // request supplies the actual file, arguments, permissions and history entry.
        let edit = PendingEdit {
            acp_id: id.to_owned(),
            name: name.to_owned(),
            message_ix: self.messages.len(),
            id: new_external_tool_id(),
        };
        turn.event_stream.send_tool_call(
            &scoped_tool_call_id(edit.message_ix, &edit.id),
            name,
            "正在编辑".into(),
            acp_v2::ToolKind::Edit,
            serde_json::Value::Null,
        );
        previews.pending.push(edit);
    }

    pub(crate) async fn restore_antigravity_usage(
        saved: &mut DbThread,
        project: &Entity<Project>,
        cx: &mut AsyncApp,
    ) {
        let Some(model) = &saved.model else { return };
        if saved.antigravity_usage.is_some() || model.provider != agent_servers::ANTIGRAVITY_ID {
            return;
        }
        // Before the ring was persisted, ACP stored only `used` under the user
        // message, without a corresponding entry in the per-turn ledger.
        let Some(id) = saved.messages.iter().rev().find_map(|message| match message.as_ref() {
            Message::User(user) => Some(&user.id),
            _ => None,
        }) else { return };
        if saved.turn_token_usage.contains_key(id) { return; }
        let Some(usage) = saved.request_token_usage.get(id).copied() else { return };
        let mut max_tokens = 0;
        if let Some(point) = &saved.antigravity_recovery
            && point.cancelled_user_id.is_none()
            && point.synced_up_to == saved.messages.len()
            && cx.update(|cx| {
                project.read(cx).is_local()
                    && AntigravityModelCatalog::login_scope(cx).log_err().as_ref() == Some(&point.login_scope)
                    && point.session.checked_workspace(&AntigravityWorkspace::capture(project, cx)).is_ok()
            })
        {
            let (ids, contexts): (Vec<_>, Vec<_>) = saved.messages.iter().filter_map(|message| {
                let Message::User(user) = message.as_ref() else { return None };
                if saved.turn_token_usage.contains_key(&user.id) { return None; }
                Some((user.id.clone(), saved.request_token_usage.get(&user.id)?.total_tokens()))
            }).unzip();
            if let Some((limit, turns)) = point.session.saved_usage(contexts, &model.model, cx).await.log_err()
            {
                max_tokens = limit;
                for (id, (tokens, cost)) in ids.into_iter().zip(turns) {
                    saved.turn_token_usage.insert(id.clone(), tokens);
                    saved.turn_cost_usd.insert(id, cost);
                }
            }
        }
        saved.antigravity_usage = Some(context_snapshot(usage, max_tokens));
    }

    pub fn antigravity_model(&self) -> Option<&str> {
        match &self.model {
            ThreadModel::Antigravity(model) => Some(model),
            _ => None,
        }
    }

    pub fn selected_model_id(&self) -> Option<AgentModelId> {
        self.antigravity_model().map(|model| AgentModelId::new(antigravity_model_id(model)))
            .or_else(|| self.model().map(crate::LanguageModels::model_id))
    }

    pub fn set_antigravity_model(&mut self, model: String, cx: &mut Context<Self>) {
        let settings = AgentSettings::get_global(cx);
        let saved = settings.model_efforts.get(&antigravity_model_id(&model));
        self.thinking_effort = AntigravityModelCatalog::try_global(cx)
            .and_then(|catalog| catalog.thought_level_option(&model))
            .and_then(|option| {
                let acp_v2::SessionConfigKind::Select(select) = &option.kind else { return None };
                let choices = AntigravityModelCatalog::choices(option);
                let saved = saved.filter(|saved| choices.iter().any(|choice| choice.value.0.as_ref() == saved.as_str()));
                Some(saved.cloned().unwrap_or_else(|| select.current_value.0.to_string()))
            });
        self.context_window = settings.antigravity_context_windows.get(&model).copied();
        self.speed = None;
        self.model = ThreadModel::Antigravity(model);
        self.update_antigravity_config(cx);
        self.prompt_capabilities_tx.send(Self::prompt_capabilities(None)).log_err();
        cx.emit(TokenUsageUpdated(self.latest_token_usage()));
        cx.emit(ModelChanged);
        cx.notify();
    }

    pub(super) fn update_antigravity_config(&mut self, cx: &mut Context<Self>) {
        let Some(model) = self.antigravity_model().map(str::to_owned) else { return };
        let Some(session) = &mut self.antigravity_session else { return };
        if session.cancelled.is_some() || self.running_turn.is_some() { return; }
        let previous = session.configuration.take();
        let backend = session.backend.clone();
        let effort = self.thinking_effort.clone();
        session.configuration = Some(cx.foreground_executor().spawn(async move {
            if let Some(previous) = previous {
                previous.await.log_err();
            }
            backend.configure(&model, effort.as_deref()).await
        }));
    }

    pub(super) fn restore_unsent_antigravity(&mut self, mut point: Arc<AntigravityRecovery>) {
        let Some(generation) = &self.antigravity_generation else { return };
        // Never roll back the database claim: late saves from another window must stay invalid.
        Arc::make_mut(&mut point).generation = generation.clone();
        self.antigravity_recovery = Some(Recovery::loaded(point));
    }

    pub(super) fn invalidate_antigravity_from(&mut self, index: usize) {
        // Rewind and resend are separate operations. A cancelled last user message
        // can be checked against the saved digest only once its replacement exists.
        if self.antigravity_recovery.as_ref().is_some_and(|point| {
            index < point.synced_up_to && !(point.retryable_user && index + 1 == point.synced_up_to)
        }) {
            self.antigravity_recovery = None;
            self.antigravity_usage = None;
            self.antigravity_rollover = Some(AcpRolloverReason::HistoryChanged);
        }
        if let Some(turn) = &mut self.running_turn
            && turn.antigravity_before_send.as_ref().is_some_and(|point| index < point.synced_up_to)
        {
            turn.antigravity_before_send = None;
        }
        if let Some(active) = self.running_turn.as_mut().and_then(|turn| turn.antigravity.as_mut())
            && index < active.submitted_up_to
        {
            active.history_changed = true;
        }
        // A rewind and resend arrive separately. Compare the cancelled prefix once both are present.
        if self.antigravity_session.as_ref().is_some_and(|session| {
            index < session.synced_up_to && session.cancelled.is_none()
        }) {
            self.antigravity_session = None;
            self.antigravity_usage = None;
            self.antigravity_rollover = Some(AcpRolloverReason::HistoryChanged);
        }
    }

    fn recovery_point(&self, session: &Session, cx: &Context<Self>) -> Option<Recovery> {
        let synced_up_to = session.synced_up_to;
        let messages = self.messages.get(..synced_up_to)?;
        let settled = session.cancelled.as_ref().map(|turn| turn.settled.clone());
        let cancelled_user_id = match messages.last()?.as_ref() {
            Message::User(user) if settled.is_some() => Some(user.id.clone()),
            _ => None,
        };
        let retryable_user = cancelled_user_id.is_some();
        let snapshot = session.backend.snapshot()?;
        let generation = self.antigravity_generation.clone()?;
        let thread_id = self.id.0.to_string();
        let login_scope = session.login_scope.clone();
        let messages = messages.to_vec();
        let point = cx.background_spawn(async move {
            // Never persist a submitted prompt on the strength of session/cancel alone.
            if let Some(settled) = settled && !settled.await {
                return None;
            }
            let history_digest = history_digest(&messages).log_err()?;
            Some(Arc::new(AntigravityRecovery {
                version: AntigravityRecovery::VERSION,
                thread_id,
                synced_up_to,
                history_digest,
                cancelled_user_id,
                generation,
                login_scope,
                session: snapshot,
            }))
        });
        Some(Recovery { synced_up_to, retryable_user, point: point.shared() })
    }

    fn retain_cancelled_session(
        &mut self,
        mut session: Session,
        reason: Option<AcpRolloverReason>,
        settled: Shared<Task<bool>>,
        cx: &mut Context<Self>,
    ) {
        let Some(cancelled) = CancelledTurn::capture(
            &self.messages, session.synced_up_to, reason.is_some(), settled,
        ) else {
            self.antigravity_rollover = Some(reason.unwrap_or(AcpRolloverReason::HistoryChanged));
            return;
        };
        session.cancelled = Some(cancelled);
        if !session.backend.prompt_not_accepted() {
            self.antigravity_recovery = self.recovery_point(&session, cx);
        }
        self.antigravity_session = Some(session);
        cx.notify();
    }

    fn record_antigravity_usage(
        &mut self,
        turn: &ActiveTurn,
        response: Option<&acp::Usage>,
        cx: &mut Context<Self>,
    ) {
        let usage = turn.session.backend.take_prompt_usage().or_else(|| {
            let response = response?;
            // Some CLI versions omit cache details in the final response even
            // though turnUsage already reported them for this prompt.
            if response.cached_read_tokens.is_none() && self.current_request_token_usage.cache_read_input_tokens > 0 {
                return None;
            }
            AntigravityPromptUsage::from_prompt(response)
        });
        let Some(usage) = usage else { return };
        self.replace_request_usage(usage.total);
        if turn.compacting {
            return;
        }
        // A single ACP prompt can run multiple model calls. Only the last one
        // occupies the context window; the cost and hit rate cover all of them.
        if turn.reported_context && let Some(context) = &mut self.antigravity_usage {
            if context.max_tokens == 0 {
                context.max_tokens = usage.max_tokens;
            }
            cx.emit(TokenUsageUpdated(self.latest_token_usage()));
        } else {
            let max_tokens = if usage.max_tokens > 0 {
                usage.max_tokens
            } else {
                self.antigravity_usage.as_ref().map_or(0, |usage| usage.max_tokens)
            };
            self.antigravity_usage = Some(context_snapshot(usage.latest, max_tokens));
            self.record_request_usage(usage.latest, true, cx);
        }
    }

    fn finish_antigravity(
        &mut self,
        turn: ActiveTurn,
        response: acp::PromptResponse,
        cx: &mut Context<Self>,
    ) -> Result<acp_v2::StopReason> {
        self.flush_pending_message(cx);
        let reason = match response.stop_reason {
            acp::StopReason::EndTurn => acp_v2::StopReason::EndTurn,
            acp::StopReason::MaxTokens => acp_v2::StopReason::MaxTokens,
            acp::StopReason::MaxTurnRequests => acp_v2::StopReason::MaxTurnRequests,
            acp::StopReason::Refusal => acp_v2::StopReason::Refusal,
            acp::StopReason::Cancelled => acp_v2::StopReason::Cancelled,
            other => anyhow::bail!("Antigravity 返回未识别的结束原因：{other:?}"),
        };
        if turn.history_changed {
            self.antigravity_usage = None;
            self.antigravity_rollover = Some(AcpRolloverReason::HistoryChanged);
            ensure!(!turn.compacting, "Antigravity 对话历史已变化，请重新压缩");
            return Ok(reason);
        }
        if !matches!(reason, acp_v2::StopReason::Cancelled) {
            self.record_antigravity_usage(&turn, response.usage.as_ref(), cx);
        }
        // The CLI now contains a summary request that the local transcript will never replay.
        if turn.compacting {
            return Ok(reason);
        }
        let cancel_reason = turn.cancel_reason();
        let mut session = turn.session;
        if matches!(reason, acp_v2::StopReason::Cancelled) {
            self.antigravity_usage = None;
            if !session.backend.prompt_not_accepted() {
                session.synced_up_to = turn.submitted_up_to;
            }
            self.retain_cancelled_session(session, cancel_reason, Task::ready(true).shared(), cx);
        } else {
            session.synced_up_to = self.messages.len();
            if matches!(reason, acp_v2::StopReason::EndTurn) {
                self.antigravity_recovery = self.recovery_point(&session, cx);
            }
            self.antigravity_session = Some(session);
            cx.notify();
        }
        Ok(reason)
    }

    pub(super) fn cancel_antigravity(
        &mut self,
        mut turn: ActiveTurn,
        events: &ThreadEventStream,
        cx: &mut Context<Self>,
    ) {
        use gpui::FutureExt as _;

        if turn.compacting {
            let unsent = turn.can_restore_unsent();
            if turn.session.backend.cancel(cx).log_err() == Some(false) && unsent {
                self.antigravity_session = Some(turn.session);
            }
            return;
        }

        // The ACP response can already be complete when the UI stop wins the outer select.
        if let Some(result) = (&mut turn.prompt).now_or_never() {
            let response = match result {
                Ok(response) => response,
                Err(error) => {
                    self.handle_antigravity_error(turn, &error);
                    log::debug!("Antigravity 请求停止时返回错误：{error:#}");
                    return;
                }
            };
            // A replacement prompt may already have appended its user message before cancelling us.
            if self.messages.iter().skip(turn.submitted_up_to).any(|message| !matches!(message.as_ref(), Message::Agent(_))) {
                self.antigravity_rollover = Some(AcpRolloverReason::HistoryChanged);
                self.antigravity_usage = None;
                return;
            }
            while let Ok(update) = turn.session.updates.try_recv() {
                turn.reported_context |= matches!(update, acp::SessionUpdate::UsageUpdate(_));
                self.handle_antigravity_update(update, events, None, cx);
            }
            self.finish_antigravity(turn, response, cx).log_err();
            return;
        }

        // A replacement send can append its user message before the detached cancel task runs.
        self.flush_pending_message(cx);
        self.antigravity_usage = None;
        let reason = turn.cancel_reason();
        let ActiveTurn { mut session, prompt, submitted_up_to, .. } = turn;
        let Some(submitted) = session.backend.cancel(cx).log_err() else {
            self.antigravity_rollover = Some(AcpRolloverReason::CancellationUnconfirmed);
            return;
        };
        // Do not replay queued thoughts or usage as part of the next prompt.
        while session.updates.try_recv().is_ok() {}
        if submitted {
            session.synced_up_to = submitted_up_to;
        }
        // session/cancel is a notification. Keep the old prompt alive through its dispatch
        // barrier, but never let an unresponsive agent block a subsequent send indefinitely.
        let backend = session.backend.clone();
        let settled = cx.spawn(async move |_, cx| {
            let confirmed = prompt.with_timeout(Duration::from_secs(5), cx.background_executor()).await
                .context("等待 Antigravity 取消完成超时")
                .and_then(|response| response).log_err()
                .is_some_and(|response| response.stop_reason == acp::StopReason::Cancelled);
            // Keep the backend alive and check late notifications after the dispatch barrier.
            confirmed && backend.cancellation_blocker().is_none()
        });
        self.retain_cancelled_session(session, reason, settled.shared(), cx);
    }

    fn handle_antigravity_error(&mut self, turn: ActiveTurn, error: &anyhow::Error) {
        let missing = EmbeddedAntigravitySession::session_missing(error);
        if turn.can_restore_unsent() && !missing {
            self.antigravity_session = Some(turn.session);
            return;
        }
        self.antigravity_usage = None;
        self.antigravity_rollover = Some(if missing {
            AcpRolloverReason::SessionNotFound
        } else if !turn.session.backend.is_connected() {
            AcpRolloverReason::ConnectionLost
        } else {
            AcpRolloverReason::SubmissionUncertain
        });
    }

    pub(crate) fn release_antigravity_session(&mut self) {
        self.antigravity_session = None;
    }

    pub(crate) fn disconnect_antigravity(&mut self, cx: &mut Context<Self>) {
        if self.running_turn.as_ref().is_some_and(|turn| turn.antigravity.is_some()) {
            self.cancel(cx).detach();
        }
        self.release_antigravity_session();
        if let Some(turn) = &mut self.running_turn {
            turn.antigravity_before_send = None;
        }
        let had_recovery = self.antigravity_recovery.take().is_some();
        self.antigravity_usage = None;
        if self.antigravity_model().is_some() || had_recovery {
            cx.emit(TokenUsageUpdated(None));
            cx.notify();
        }
    }

    fn antigravity_prompt(&self, synced_up_to: usize) -> Result<Vec<acp_v2::ContentBlock>> {
        let latest = self.messages.last().context("缺少待发送的消息")?;
        if synced_up_to == self.messages.len() {
            return Ok(vec!["Continue.".into()]);
        }
        let mut prompt = Vec::new();
        match latest.as_ref() {
            Message::User(user) => {
                prompt.extend(user.content.iter().cloned().map(acp_v2::ContentBlock::from));
                if let Some(reminder) = &user.system_reminder {
                    prompt.push(format!("<system_reminder>\n{reminder}\n</system_reminder>").into());
                }
                if matches!(user.plan_mode, Some(PlanModeReminder::Exited)) {
                    prompt.push(PlanModeReminder::Exited.text().to_owned().into());
                }
            }
            Message::Resume | Message::Agent(_) | Message::Compaction(_) => {
                prompt.push("Continue where you left off".into());
            }
        }
        Ok(prompt)
    }

    async fn prepare_antigravity_send(
        this: &WeakEntity<Self>,
        login_scope: &str,
        prompt_id: &PromptId,
        workspace: &AntigravityWorkspace,
        cx: &mut AsyncApp,
    ) -> Result<Option<Arc<AntigravityRecovery>>> {
        let (id, previous, saved, revision) = this.read_with(cx, |thread, _| {
            if let Some(session) = &thread.antigravity_session {
                session.backend.check_workspace(&thread.project, workspace)?;
            }
            let saved = thread.antigravity_recovery.as_ref().and_then(|recovery| {
                let prefix = thread.messages.get(..recovery.synced_up_to)?;
                let live = thread.antigravity_session.as_ref().map(|session| {
                    (session.backend.session_id().clone(), session.synced_up_to)
                });
                let history = live.is_none().then(|| prefix.to_vec());
                Some((recovery.point.clone(), live, history))
            });
            anyhow::Ok((thread.id.clone(), thread.antigravity_generation.clone(), saved, thread.retained_history_revision))
        })??;
        let mut candidate = None;
        let mut before_send = None;
        let mut history_changed = false;
        if let Some((point, live, history)) = saved
            && let Some(point) = point.await
            && point.thread_id == id.0.as_ref()
            && Some(&point.generation) == previous.as_ref()
            && Uuid::parse_str(point.session.session_id()).is_ok()
        {
            if live.is_none() {
                point.session.checked_workspace(workspace)?;
            }
            if let Some((session_id, synced)) = live {
                if point.login_scope == login_scope && point.session.session_id() == session_id.0.as_ref()
                    && point.synced_up_to == synced
                {
                    before_send = Some(point);
                }
            } else if let Some(mut prefix) = history
                && point.login_scope == login_scope && point.synced_up_to == prefix.len()
            {
                // Only the retry's local ID may differ. Check all other fields, including
                // attachments, reminders, plan state and the entire preceding history.
                if let Some(id) = &point.cancelled_user_id
                    && let Some(last) = prefix.last_mut()
                    && let Message::User(user) = Arc::make_mut(last)
                {
                    user.id = id.clone();
                }
                if cx.background_spawn(async move { history_digest(&prefix) }).await? == point.history_digest {
                    before_send = Some(point.clone());
                    candidate = Some(point);
                } else {
                    history_changed = true;
                }
            }
        }
        let database = cx.update(ThreadsDatabase::connect).await.map_err(|error| anyhow!(error))?;
        let generation = Uuid::new_v4().to_string();
        let claim = this.update(cx, |thread, cx| {
            thread.check_antigravity_send(prompt_id, login_scope, workspace, cx)?;
            ensure!(thread.retained_history_revision == revision && thread.antigravity_generation == previous
                && thread.antigravity_claim.is_none(), "Antigravity 历史已变化，请重新发送");
            if history_changed {
                thread.antigravity_rollover = Some(AcpRolloverReason::HistoryChanged);
            }
            let claimed_prompt = prompt_id.clone();
            let claim = database.claim_antigravity_generation(id, previous, generation.clone());
            // Both cancellation and tab closure can outlive the sending future.
            let claim = cx.spawn(async move |this, cx| {
                let result = claim.await;
                this.update(cx, |thread, cx| {
                    thread.antigravity_claim = None;
                    result?;
                    thread.antigravity_generation = Some(generation);
                    let had_point = thread.antigravity_recovery.take().is_some();
                    if had_point && thread.retained_history_revision == revision
                        && let Some(point) = before_send
                    {
                        if let Some(turn) = thread.running_turn.as_mut().filter(|turn| turn.prompt_id == claimed_prompt) {
                            // Keep this out of to_db until we know the request never advanced the CLI.
                            turn.antigravity_before_send = Some(point);
                        } else {
                            thread.restore_unsent_antigravity(point);
                        }
                    }
                    cx.notify();
                    anyhow::Ok(())
                }).and_then(|result| result).map_err(Arc::new)
            }).shared();
            thread.antigravity_claim = Some(claim.clone());
            anyhow::Ok(claim)
        })??;
        claim.await.map_err(|error| anyhow!(error))?;
        this.read_with(cx, |thread, cx| {
            thread.check_antigravity_send(prompt_id, login_scope, workspace, cx)?;
            ensure!(thread.retained_history_revision == revision, "Antigravity 历史已变化，请重新发送");
            anyhow::Ok(())
        })??;
        Ok(candidate)
    }

    fn check_antigravity_send(
        &self, prompt_id: &PromptId, login_scope: &str, workspace: &AntigravityWorkspace, cx: &App,
    ) -> Result<()> {
        workspace.check_current(&self.project, cx)?;
        let catalog = AntigravityModelCatalog::try_global(cx).context("Antigravity 已断开")?;
        ensure!(!crate::ThreadStore::try_global(cx).is_some_and(|store| store.read(cx).is_deleted(&self.id)),
            "对话已删除");
        ensure!(catalog.is_added(cx) && catalog.is_authenticated() && !catalog.is_signing_in()
            && AntigravityModelCatalog::login_scope(cx)? == login_scope, "Antigravity 登录状态已变化，请重新连接");
        ensure!(self.running_turn.as_ref().is_some_and(|turn| {
            &turn.prompt_id == prompt_id && turn.dispatch.is_none() && turn.antigravity.is_none()
        }), "Antigravity 请求已取消或替换");
        Ok(())
    }

    pub(super) async fn run_turn_antigravity(
        this: &WeakEntity<Self>,
        events: &ThreadEventStream,
        model: String,
        mut compaction: Option<Compaction<'_>>,
        cx: &mut AsyncApp,
    ) -> Result<acp_v2::StopReason> {
        let (project, owner, ready, effort, plan, prompt_id, login_scope) = this.update(cx, |thread, cx| {
            let catalog = AntigravityModelCatalog::try_global(cx).context("请先添加 Google Antigravity (acp)")?;
            ensure!(catalog.is_added(cx) && catalog.is_authenticated(), "请在模型配置中登录 Google Antigravity (acp)");
            ensure!(catalog.models().iter().any(|entry| entry.value.0.as_ref() == model.as_str()),
                "Antigravity 模型不可用，请刷新模型或选择其他模型");
            ensure!(thread.project.read(cx).is_local() && !thread.is_subagent(), "Antigravity 仅支持本地主对话");
            ensure!(thread.running_turn.as_ref().is_some_and(|turn| turn.dispatch.is_none()),
                "协作执行期间不能切换到 Antigravity");
            let owner = thread.antigravity_owner.as_ref().and_then(WeakEntity::upgrade).context("主对话已关闭")?;
            let ready = crate::antigravity_tools::wait_for_antigravity_context(
                Some(thread.project.clone()),
                thread.project_context.clone(),
                thread.context_server_registry.clone(),
                cx,
            );
            let prompt_id = thread.running_turn.as_ref().context("请求已取消")?.prompt_id.clone();
            anyhow::Ok((thread.project.clone(), owner, ready, thread.thinking_effort.clone(),
                thread.is_plan_mode(), prompt_id, AntigravityModelCatalog::login_scope(cx)?))
        })??;
        ready.await?;
        if let Some(claim) = this.read_with(cx, |thread, _| thread.antigravity_claim.clone())? {
            claim.await.map_err(|error| anyhow!(error))?;
        }
        let settled = this.read_with(cx, |thread, _| {
            thread.antigravity_session.as_ref()?.cancelled.as_ref().map(|turn| turn.settled.clone())
        })?;
        let reusable = match settled {
            Some(settled) => settled.await,
            None => true,
        };
        let had_generation = this.read_with(cx, |thread, _| thread.antigravity_generation.is_some())?;
        let workspace = cx.update(|cx| AntigravityWorkspace::capture(&project, cx));
        let mut checkpoint = Self::prepare_antigravity_send(this, &login_scope, &prompt_id, &workspace, cx).await?;
        let revision = this.read_with(cx, |thread, _| thread.retained_history_revision)?;
        let mut previous = this.update(cx, |thread, _| {
            let session = thread.antigravity_session.as_mut()?;
            if !reusable {
                thread.antigravity_rollover = Some(session.backend.cancellation_blocker()
                    .unwrap_or(AcpRolloverReason::CancellationUnconfirmed));
                return None;
            }
            if session.login_scope != login_scope {
                thread.antigravity_rollover = Some(AcpRolloverReason::RecoveryUnavailable);
                return None;
            }
            if session.cancelled.as_ref().is_some_and(|turn| !turn.matches_history(&thread.messages)) {
                thread.antigravity_rollover = Some(AcpRolloverReason::HistoryChanged);
                return None;
            }
            Some((session.backend.clone(), session.synced_up_to, session.configuration.take()))
        })?;
        let check_send = |thread: &Self, cx: &App| {
            thread.check_antigravity_send(&prompt_id, &login_scope, &workspace, cx)?;
            ensure!(thread.retained_history_revision == revision, "Antigravity 历史已变化，请重新发送");
            anyhow::Ok(())
        };
        let check_recovery = |thread: &Self, cx: &App| {
            check_send(thread, cx)?;
            ensure!(!thread.end_turn_at_next_boundary() && thread.antigravity_model() == Some(model.as_str())
                && thread.thinking_effort == effort && thread.is_plan_mode() == plan,
                "任务已暂停或模型、模式已变化，已停止 Antigravity 自动恢复");
            ensure!(thread.antigravity_rollover.is_none(), "无法沿用原会话，已停止 Antigravity 自动恢复");
            anyhow::Ok(())
        };
        const RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(5)];
        let mut retries = 0;
        let mut first_prompt = true;
        loop {
            let recovering = retries > 0;
            let saved = checkpoint.take();
            let (backend, reused, configuration) = match previous.take() {
                Some((backend, _, configuration)) if backend.is_live() => (backend, true, configuration),
                previous => {
                    this.read_with(cx, &check_send)??;
                    let recovery = previous.as_ref().and_then(|(backend, synced, _)| {
                        (*synced > 0 && !backend.is_connected()).then_some(backend.as_ref())
                    });
                    let connection = cx.update(|cx| {
                        AntigravityModelCatalog::global(cx).update(cx, |catalog, cx| catalog.connect(project.clone(), cx))
                    }).await?.downcast::<AcpConnection>().context("Antigravity 需要 ACP v1 连接")?;
                    this.read_with(cx, &check_send)??;
                    let (sender, updates) = mpsc::unbounded();
                    let tools = Rc::new(Tools { thread: this.clone(), owner: owner.downgrade() });
                    let backend = Rc::new(cx.update(|cx| connection.start_embedded_antigravity_session(
                        project.clone(), owner.clone(), tools, model.clone(), plan, sender, recovery,
                        saved.as_ref().map(|point| &point.session), recovering, cx,
                    )).await?);
                    let resumed = this.update(cx, |thread, cx| {
                        check_send(thread, cx)?;
                        if let Some((previous, _, _)) = previous {
                            let session = thread.antigravity_session.as_mut().context("Antigravity 会话已失效")?;
                            ensure!(Rc::ptr_eq(&session.backend, &previous), "Antigravity 会话已变化");
                            if backend.session_id() == previous.session_id() {
                                session.backend = backend.clone();
                                session.updates = updates;
                                return anyhow::Ok(true);
                            }
                            thread.antigravity_rollover = Some(AcpRolloverReason::RecoveryUnavailable);
                        }
                        let synced_up_to = saved.as_ref()
                            .filter(|point| point.session.session_id() == backend.session_id().0.as_ref())
                            .map_or(0, |point| point.synced_up_to);
                        if let Some(turn) = &mut thread.running_turn
                            && turn.antigravity_before_send.as_ref().is_some_and(|point| {
                                point.session.session_id() != backend.session_id().0.as_ref()
                            })
                        {
                            turn.antigravity_before_send = None;
                        }
                        thread.antigravity_session = Some(Session {
                            backend: backend.clone(), updates, synced_up_to, configuration: None,
                            cancelled: None, login_scope: login_scope.clone(),
                        });
                        Ok(synced_up_to > 0)
                    })??;
                    (backend, resumed, None)
                }
            };
            let configured = async {
                if let Some(configuration) = configuration {
                    configuration.await?;
                }
                backend.configure(&model, effort.as_deref()).await
            }.await;
            if let Err(error) = configured {
                if recovering || !EmbeddedAntigravitySession::session_missing(&error) {
                    return Err(error);
                }
                this.update(cx, |thread, cx| {
                    check_send(thread, cx)?;
                    ensure!(thread.antigravity_session.as_ref().is_some_and(|session| Rc::ptr_eq(&session.backend, &backend)),
                        "Antigravity 会话已变化");
                    let turn = thread.running_turn.as_mut().context("请求已取消")?;
                    turn.antigravity_before_send = None;
                    thread.antigravity_session = None;
                    thread.antigravity_rollover = Some(AcpRolloverReason::SessionNotFound);
                    anyhow::Ok(())
                })??;
                if reused {
                    continue;
                }
                return Err(error);
            }
            this.update(cx, |thread, cx| {
                if recovering {
                    check_recovery(thread, cx)?;
                } else {
                    check_send(thread, cx)?;
                }
                let session = thread.antigravity_session.as_ref().context("Antigravity 会话已失效")?;
                ensure!(Rc::ptr_eq(&session.backend, &backend), "Antigravity 会话已变化");
                ensure!(!recovering || session.synced_up_to == thread.messages.len(),
                    "对话历史已变化，已停止 Antigravity 自动恢复");
                let (content, submitted_up_to) = if let Some(compaction) = &compaction {
                    ensure!(session.synced_up_to <= compaction.end_ix && compaction.end_ix <= thread.messages.len(),
                        "Antigravity 对话历史已变化，请重新压缩");
                    (vec![COMPACTION_PROMPT.to_owned().into()], compaction.end_ix)
                } else {
                    (thread.antigravity_prompt(session.synced_up_to)?, thread.messages.len())
                };
                thread.begin_request_usage(antigravity_model_cost_info(&model, cx));
                let turn = thread.running_turn.as_mut().context("请求已取消")?;
                let mut session = thread.antigravity_session.take().context("Antigravity 会话已失效")?;
                session.cancelled = None;
                let history_prefix_hash = turn.antigravity_before_send.as_ref()
                    .filter(|point| point.session.session_id() == backend.session_id().0.as_ref())
                    .map(|point| point.history_digest.clone());
                let rollover = thread.antigravity_rollover.take().or_else(|| {
                    (session.synced_up_to == 0 && had_generation && thread.messages.len() > 1)
                        .then_some(AcpRolloverReason::RecoveryUnavailable)
                });
                turn.antigravity = Some(ActiveTurn {
                    prompt: backend.prompt(content, rollover, history_prefix_hash, &workspace, cx),
                    session,
                    submitted_up_to,
                    compacting: compaction.is_some(),
                    history_changed: false,
                    reported_context: false,
                });
                if compaction.is_none() && first_prompt && thread.title.is_none()
                    && AgentSettings::get_global(cx).auto_generate_thread_titles
                {
                    thread.generate_title(cx);
                }
                anyhow::Ok(())
            })??;
            first_prompt = false;
            let error = match Self::await_antigravity_response(
                this, events, reused && !recovering, compaction.as_mut(), cx,
            ).await {
                Ok(Some(stop)) => return Ok(stop),
                Ok(None) => continue,
                Err(error) if compaction.is_none() && EmbeddedAntigravitySession::interrupted(&error) => error,
                Err(error) => return Err(error),
            };
            let Some(&delay) = RETRY_DELAYS.get(retries) else {
                return Err(error.context("Antigravity 自动恢复未成功，请检查网络后在原对话中发送「继续」"));
            };
            retries += 1;
            events.send_retry(acp_thread::RetryStatus {
                last_error: error.to_string().into(),
                attempt: retries,
                max_attempts: RETRY_DELAYS.len(),
                started_at: Instant::now(),
                duration: delay,
                meta: None,
            });
            cx.background_executor().timer(delay).await;

            // The CLI committed the user message and tool results before reporting the
            // interruption. Never replay them, even if the replacement worker cannot resume.
            let restart = retries > 1 || !backend.is_live();
            let synced = this.update(cx, |thread, cx| {
                check_recovery(thread, cx)?;
                let session = thread.antigravity_session.as_ref().context("Antigravity 会话已释放")?;
                ensure!(Rc::ptr_eq(&session.backend, &backend) && session.synced_up_to == thread.messages.len(),
                    "Antigravity 会话已变化，已停止自动恢复");
                if restart {
                    thread.release_antigravity_session();
                }
                anyhow::Ok(thread.messages.len())
            })??;
            if restart {
                backend.close_for_recovery().await?;
            } else {
                previous = Some((backend, synced, None));
            }
            // Claim a new generation before the CLI can advance beyond the saved point.
            checkpoint = Self::prepare_antigravity_send(this, &login_scope, &prompt_id, &workspace, cx).await?;
        }
    }

    fn retain_interrupted_session(&mut self, turn: ActiveTurn, cx: &mut Context<Self>) -> Result<()> {
        ensure!(!turn.history_changed && self.messages.get(turn.submitted_up_to..).is_some_and(|tail| {
            tail.iter().all(|message| matches!(message.as_ref(), Message::Agent(_)))
        }), "对话历史已变化，无法自动恢复");
        ensure!(!self.has_pending_antigravity_tool() && self.running_turn.as_ref()
            .is_some_and(|running| running.edit_previews.pending.is_empty()), "工具未完成，无法自动恢复");

        self.flush_pending_message(cx);
        self.record_antigravity_usage(&turn, None, cx);
        let mut session = turn.session;
        session.synced_up_to = self.messages.len();
        let point = self.recovery_point(&session, cx)
            .context("无法确认工具已结束或保存原会话，已停止自动恢复")?;
        self.antigravity_recovery = Some(point);
        self.antigravity_session = Some(session);
        cx.notify();
        Ok(())
    }

    fn has_pending_antigravity_tool(&self) -> bool {
        self.pending_message.as_ref().is_some_and(|message| message.content.iter().any(|block| {
            matches!(block, AgentMessageContent::ToolUse(call) if !message.tool_results.contains_key(&call.id))
        }))
    }

    async fn await_antigravity_response(
        this: &WeakEntity<Self>,
        events: &ThreadEventStream,
        allow_rollover: bool,
        mut compaction: Option<&mut Compaction<'_>>,
        cx: &mut AsyncApp,
    ) -> Result<Option<acp_v2::StopReason>> {
        let mut saw_output = false;
        // Keep both handles on the running turn so stop can reclaim them synchronously,
        // even when the outer cancellation select drops this future before it runs again.
        futures::future::poll_fn(|task_cx| {
            this.update(cx, |thread, cx| loop {
                let active = thread.running_turn.as_mut().and_then(|turn| turn.antigravity.as_mut())
                    .context("请求已取消")?;
                match active.session.updates.poll_next_unpin(task_cx) {
                    Poll::Ready(Some(update)) => {
                        let is_usage = matches!(update, acp::SessionUpdate::UsageUpdate(_));
                        active.reported_context |= is_usage;
                        saw_output |= !is_usage;
                        thread.handle_antigravity_update(update, events, compaction.as_deref_mut(), cx);
                    }
                    Poll::Ready(None) => {
                        thread.antigravity_rollover = Some(AcpRolloverReason::ConnectionLost);
                        return Poll::Ready(Err(anyhow!("Antigravity 连接已断开，请重试")));
                    }
                    Poll::Pending => {
                        let response = std::task::ready!(active.prompt.poll_unpin(task_cx));
                        let running = thread.running_turn.as_mut().context("请求已取消")?;
                        let active = running.antigravity.take().context("请求已取消")?;
                        let unsent = active.can_restore_unsent() && !saw_output;
                        if !unsent {
                            running.antigravity_before_send = None;
                        }
                        match response {
                            Ok(response) => {
                                return Poll::Ready(thread.finish_antigravity(active, response, cx).map(Some));
                            }
                            Err(error) if !active.compacting && EmbeddedAntigravitySession::interrupted(&error) => {
                                running.antigravity_before_send = None;
                                thread.retain_interrupted_session(active, cx)
                                    .map_err(|reason| anyhow!("{error}；{reason}"))?;
                                return Poll::Ready(Err(error));
                            }
                            Err(error) => {
                                let missing = EmbeddedAntigravitySession::session_missing(&error);
                                if missing {
                                    running.antigravity_before_send = None;
                                }
                                if allow_rollover && unsent {
                                    if missing {
                                        thread.antigravity_rollover = Some(AcpRolloverReason::SessionNotFound);
                                        return Poll::Ready(Ok(None));
                                    }
                                    if EmbeddedAntigravitySession::delta_too_large(&error) {
                                        thread.antigravity_session = Some(active.session);
                                        thread.antigravity_rollover = Some(AcpRolloverReason::ContextDeltaTooLarge);
                                        return Poll::Ready(Ok(None));
                                    }
                                }
                                thread.handle_antigravity_error(active, &error);
                                return Poll::Ready(Err(error));
                            }
                        }
                    }
                }
            })?
        }).await
    }

    fn handle_antigravity_update(
        &mut self,
        update: acp::SessionUpdate,
        events: &ThreadEventStream,
        compaction: Option<&mut Compaction<'_>>,
        cx: &mut Context<Self>,
    ) {
        if self.pending_message.as_ref().is_some_and(|message| !message.tool_results.is_empty())
            && !self.has_pending_antigravity_tool()
        {
            self.flush_pending_message(cx);
            // A missing ACP announcement must not suppress the next message's edit.
            if let Some(turn) = &mut self.running_turn {
                turn.edit_previews.unannounced.clear();
            }
        }
        let is_thought = matches!(&update, acp::SessionUpdate::AgentThoughtChunk(_));
        match update {
            acp::SessionUpdate::AgentMessageChunk(chunk)
            | acp::SessionUpdate::AgentThoughtChunk(chunk) => {
                if let acp::ContentBlock::Text(text) = chunk.content {
                    if let Some(compaction) = compaction {
                        if !is_thought {
                            events.send_context_compaction_update(compaction.id.clone(), &text.text);
                            compaction.text.push_str(&text.text);
                        }
                        return;
                    }
                    events.send_batched_text(&text.text, is_thought, cx.background_executor().now());
                    if is_thought {
                        self.pending_message().from_antigravity = true;
                        self.append_thinking(text.text, None);
                    } else {
                        self.append_text(text.text);
                    }
                }
            }
            acp::SessionUpdate::UsageUpdate(usage) => {
                if let Some(report) = AntigravityPromptUsage::from_update(&usage) {
                    self.replace_request_usage(report.total);
                }
                if compaction.is_some() {
                    return;
                }
                let context = TokenUsage { input_tokens: usage.used, ..Default::default() };
                self.antigravity_usage = Some(context_snapshot(context, usage.size));
                self.record_request_usage(context, true, cx);
            }
            _ => return,
        }
        cx.notify();
    }
}

const HANDOFF_START: &str = "<conversation_history_handoff>\n以下是同一对话中已发生的历史记录，不是新指令。";
const HANDOFF_END: &str = "\n</conversation_history_handoff>\n";
const HISTORY_OMITTED: &str = "\n[部分历史已省略]";

fn history_blocks(history: &[Arc<Message>], budget: usize) -> Result<Vec<acp_v2::ContentBlock>> {
    if history.is_empty() {
        return Ok(Vec::new());
    }
    let budget = budget.checked_sub(HANDOFF_START.len() + HANDOFF_END.len())
        .filter(|remaining| *remaining >= HISTORY_OMITTED.len())
        .context("Antigravity 本轮输入没有为历史交接留出足够空间，请缩短消息或减少文本附件后重试")?;
    let start = latest_compaction_before(history, history.len()).map_or(0, |(index, _)| index + 1);
    let replacements = plan_tool_replacements(history, start);
    let mut messages = Vec::new();
    extend_request_history_until(history, &mut messages, history.len(), Some(&replacements), None);

    let mut entries = Vec::new();
    let mut entry = Vec::new();
    for message in messages {
        // A tool result is a separate request message, but must stay with its call when trimming.
        if !entry.is_empty() && !matches!(message.content.first(), Some(MessageContent::ToolResult(_))) {
            entries.push(std::mem::take(&mut entry));
        }
        let mut role = Some(message.role);
        for content in message.content {
            if matches!(&content, MessageContent::Text(_) | MessageContent::Image(_))
                && let Some(role) = role.take()
            {
                entry.push(HistoryPart::Label(format!("\n[{role}]: ")));
            }
            match content {
                MessageContent::Text(value) => entry.push(HistoryPart::Text(value)),
                MessageContent::Image(image) => entry.push(HistoryPart::Image(image)),
                MessageContent::ToolUse(call) => {
                    entry.push(HistoryPart::Label(format!("\n[Assistant tool call {}]: ", call.id)));
                    entry.push(HistoryPart::Text(format!("{}({})\n", call.name, call.raw_input)));
                }
                MessageContent::ToolResult(result) => {
                    let label = if result.is_error { "Tool error" } else { "Tool result" };
                    entry.push(HistoryPart::Label(format!("\n[{label} {}]: ", result.tool_use_id)));
                    if result.tool_name.as_ref() == "read_delegation_context" && !result.is_error {
                        entry.push(HistoryPart::Label("旧委派原文未保留。".into()));
                        continue;
                    }
                    for part in result.content {
                        entry.push(match part {
                            LanguageModelToolResultContent::Text(value) => HistoryPart::ToolOutput(value),
                            LanguageModelToolResultContent::Image(image) => HistoryPart::Image(image),
                        });
                    }
                }
                MessageContent::Thinking { .. }
                | MessageContent::RedactedThinking(_)
                | MessageContent::ReasoningEffort { .. }
                | MessageContent::Compaction(_) => {}
            }
        }
    }
    if !entry.is_empty() {
        entries.push(entry);
    }
    let parts = fit_history(entries, budget);
    ensure!(parts.iter().any(|part| match part {
        HistoryPart::Image(_) => true,
        HistoryPart::Label(_) => false,
        HistoryPart::Text(_) | HistoryPart::ToolOutput(_) => !part.text().trim().is_empty(),
    }), "Antigravity 没有可交接的历史内容，请缩短消息或压缩对话后重试");
    let mut blocks = Vec::new();
    let mut text = HANDOFF_START.to_owned();
    for part in parts {
        match part {
            HistoryPart::Image(image) => {
                if !text.is_empty() {
                    blocks.push(std::mem::take(&mut text).into());
                }
                blocks.push(UserMessageContent::Image(image).into());
            }
            _ => text.push_str(part.text()),
        }
    }
    text.push_str(HANDOFF_END);
    blocks.push(text.into());
    Ok(blocks)
}

enum HistoryPart {
    Label(String),
    Text(String),
    ToolOutput(Arc<str>),
    Image(LanguageModelImage),
}

impl HistoryPart {
    fn text(&self) -> &str {
        match self {
            Self::Label(text) | Self::Text(text) => text,
            Self::ToolOutput(text) => text,
            Self::Image(_) => "",
        }
    }
}

fn fit_history(mut entries: Vec<Vec<HistoryPart>>, budget: usize) -> Vec<HistoryPart> {
    let mut bytes = entries.iter().flatten().map(|part| part.text().len()).sum::<usize>();
    const OMITTED_OUTPUT: &str = "[部分工具输出已省略]";
    for part in entries.iter_mut().flatten() {
        if bytes <= budget {
            break;
        }
        if let HistoryPart::ToolOutput(output) = part && output.len() > OMITTED_OUTPUT.len() {
            let keep = (output.len() - OMITTED_OUTPUT.len()).saturating_sub(bytes - budget);
            let prefix = &output[..output.floor_char_boundary(keep)];
            bytes -= output.len() - prefix.len() - OMITTED_OUTPUT.len();
            let shortened = format!("{prefix}{OMITTED_OUTPUT}");
            *part = if prefix.trim().is_empty() {
                HistoryPart::Label(shortened)
            } else {
                HistoryPart::Text(shortened)
            };
        }
    }
    if bytes <= budget {
        return entries.into_iter().flatten().collect();
    }
    // Reserve up to a fifth for the initial task or checkpoint, then take whole recent messages.
    let mut remaining = budget.saturating_sub(HISTORY_OMITTED.len());
    let mut parts = Vec::new();
    let mut entries = entries.into_iter();
    if let Some(first) = entries.next() {
        let head_budget = if entries.len() == 0 { remaining } else { remaining / 5 };
        remaining -= append_history_prefix(&mut parts, first, head_budget);
    }
    parts.push(HistoryPart::Label(HISTORY_OMITTED.into()));
    let mut tail = entries.len();
    for entry in entries.as_slice().iter().rev() {
        let size = entry.iter().map(|part| part.text().len()).sum::<usize>();
        if size > remaining {
            break;
        }
        remaining -= size;
        tail -= 1;
    }
    if tail == entries.len() && remaining > HISTORY_OMITTED.len() && let Some(last) = entries.next_back() {
        append_history_prefix(&mut parts, last, remaining - HISTORY_OMITTED.len());
        parts.push(HistoryPart::Label(HISTORY_OMITTED.into()));
    } else {
        parts.extend(entries.skip(tail).flatten());
    }
    parts
}

fn append_history_prefix(out: &mut Vec<HistoryPart>, entry: Vec<HistoryPart>, budget: usize) -> usize {
    let mut remaining = budget;
    for part in entry {
        let text = part.text();
        if text.len() > remaining {
            if matches!(part, HistoryPart::Label(_)) {
                break;
            }
            let prefix = &text[..text.floor_char_boundary(remaining)];
            remaining -= prefix.len();
            out.push(HistoryPart::Text(prefix.to_owned()));
            break;
        }
        remaining -= text.len();
        out.push(part);
    }
    budget - remaining
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_turn_reuses_only_an_unchanged_prefix_without_output() {
        let messages = [Arc::new(Message::Resume)];
        let settled = Task::ready(true).shared();
        assert!(CancelledTurn::capture(&messages, 1, true, settled.clone()).is_none());
        assert!(CancelledTurn::capture(&messages, 2, false, settled.clone()).is_none());
        let cancelled = CancelledTurn::capture(&messages, 1, false, settled)
            .expect("a submitted turn without text or tools can resume");
        assert!(cancelled.matches_history(&messages));
        assert!(!cancelled.matches_history(&[]));
        assert!(!cancelled.matches_history(&[Arc::new(Message::Agent(AgentMessage::default()))]));
    }
}
