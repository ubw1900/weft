use crate::{LanguageModelCompletionError, LanguageModelCompletionEvent, StopReason, TokenUsage};
use gpui::{App, Global};
use parking_lot::Mutex;
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    sync::Arc,
    time::Instant,
};
use serde::{Deserialize, Serialize};

/// Keeps one oversized exchange from dominating memory and the monitor's database.
const MAX_CAPTURED_BODY_BYTES: usize = 8 * 1024 * 1024;

tokio::task_local! {
    static CURRENT_MODEL_CALL: Arc<ModelCall>;
}

/// The call whose request is being made on the current task, if any.
pub fn current_model_call() -> Option<Arc<ModelCall>> {
    CURRENT_MODEL_CALL.try_with(Arc::clone).ok()
}

/// Capture the call before the provider moves response processing to a background task.
pub fn upstream_response_recorder() -> impl Fn(u64) {
    let call = current_model_call();
    move |duration_ms| {
        if let Some(call) = &call {
            call.state.lock().record.upstream_response_ms = Some(duration_ms);
        }
    }
}

/// Makes `call` current for the synchronous part of starting a request.
pub fn scope_model_call_sync<R>(call: Arc<ModelCall>, f: impl FnOnce() -> R) -> R {
    CURRENT_MODEL_CALL.sync_scope(call, f)
}

/// Makes `call` current while `future` runs. Providers that hop to another task
/// use this to carry the value of [`current_model_call`] across.
pub async fn scope_model_call<F: Future>(call: Option<Arc<ModelCall>>, future: F) -> F::Output {
    match call {
        Some(call) => CURRENT_MODEL_CALL.scope(call, future).await,
        None => future.await,
    }
}

struct ModelCallRecorder(fn(ModelCallRecord, &mut App) -> Arc<ModelCall>);

impl Global for ModelCallRecorder {}

pub fn set_model_call_recorder(
    recorder: fn(ModelCallRecord, &mut App) -> Arc<ModelCall>,
    cx: &mut App,
) {
    cx.set_global(ModelCallRecorder(recorder));
}

pub fn try_begin_model_call(record: ModelCallRecord, cx: &mut App) -> Option<Arc<ModelCall>> {
    let recorder = cx.try_global::<ModelCallRecorder>()?.0;
    Some(recorder(record, cx))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelCallStatus {
    #[default]
    Running,
    Completed,
    Failed,
    Cancelled,
}

/// What the request monitor keeps about one model call, without its bodies.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCallRecord {
    pub id: String,
    pub run_id: Option<String>,
    pub conversation_id: Option<String>,
    pub upstream_sequence: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_stop_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_usage: Option<AcpUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_context: Option<Arc<AcpCallContext>>,
    #[serde(default)]
    pub time_is_prompt_start: bool,
    pub provider_id: String,
    pub model_id: String,
    pub created_at_ms: i64,
    pub status: ModelCallStatus,
    pub thinking_effort: Option<String>,
    pub finish_reason: Option<String>,
    pub upstream_url: Option<String>,
    pub http_status: Option<u16>,
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_response_ms: Option<u64>,
    pub response_headers_ms: Option<u64>,
    pub first_output_ms: Option<u64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub message_count: usize,
    pub tool_count: Option<usize>,
    pub detailed: bool,
    pub body_truncated: bool,
    pub error_kind: Option<String>,
    pub error_message: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpUsageSource {
    #[default]
    GenMetadata,
    Step,
    Prompt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpSessionMode {
    ColdStart,
    StickyDelta,
    ResumedDelta,
    Rollover(AcpRolloverReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpRolloverReason {
    HistoryChanged,
    CancelledAfterOutput,
    CancelledAfterToolCall,
    CancellationUnconfirmed,
    SessionNotFound,
    ContextDeltaTooLarge,
    RecoveryUnavailable,
    ConnectionLost,
    SubmissionUncertain,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpCallContext {
    pub mode: AcpSessionMode,
    pub system_prompt_hash: String,
    pub tool_catalog_hash: String,
    pub workspace_hash: String,
    pub history_prefix_hash: Option<String>,
    pub instructions_changed: bool,
    pub tools_changed: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpUsage {
    pub source: AcpUsageSource,
    pub served_model: Option<String>,
    pub stream_ms: Option<u64>,
    pub text_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_checkpoint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_error_step: Option<bool>,
}

impl AcpUsageSource {
    pub fn cached_input_tokens(self, read: Option<u64>, write: Option<u64>) -> u64 {
        // ACP v1 includes writes in the prompt. Antigravity's DB counts only reads here.
        let read = read.unwrap_or_default();
        match self {
            Self::Prompt => read.saturating_add(write.unwrap_or_default()),
            Self::GenMetadata | Self::Step => read,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AcpGeneration {
    pub index: i64,
    pub usage: AcpUsage,
    pub started_at_ms: Option<i64>,
    pub only_generation: bool,
    pub ended: bool,
    pub status: Option<ModelCallStatus>,
    pub error_message: Option<String>,
    pub first_output_ms: Option<u64>,
    pub duration_ms: Option<u64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub tool_count: Option<usize>,
}

impl AcpGeneration {
    fn record(&self, prompt: &ModelCallRecord, sequence: u32, last: bool) -> ModelCallRecord {
        let mut record = prompt.clone();
        if prompt.acp_generation != Some(self.index) {
            record.id = format!("{}:{}", prompt.id, self.index);
        }
        record.run_id = Some(prompt.id.clone());
        record.upstream_sequence = sequence;
        record.acp_generation = Some(self.index);
        record.time_is_prompt_start = self.started_at_ms.is_none();
        record.created_at_ms = self.started_at_ms.unwrap_or(prompt.created_at_ms);
        record.duration_ms = self.duration_ms;
        record.first_output_ms = self.first_output_ms;
        record.tool_count = self.tool_count;
        // One decoded row is not sufficient: another row may still lack usage.
        let fallback = (last && sequence == 1 && self.only_generation).then_some(prompt);
        let mut usage = self.usage.clone();
        if self.input_tokens.is_none() && fallback.and_then(|prompt| prompt.input_tokens).is_some() {
            usage.source = AcpUsageSource::Prompt;
        }
        record.input_tokens = self.input_tokens.or_else(|| fallback?.input_tokens);
        record.output_tokens = self.output_tokens.or_else(|| fallback?.output_tokens);
        record.cache_read_tokens = self.cache_read_tokens.or_else(|| fallback?.cache_read_tokens);
        record.cache_write_tokens = self.cache_write_tokens.or_else(|| fallback?.cache_write_tokens);
        record.reasoning_tokens = self.reasoning_tokens.or_else(|| fallback?.reasoning_tokens);
        let cached = usage.source.cached_input_tokens(record.cache_read_tokens, record.cache_write_tokens);
        record.acp_usage = Some(usage);
        record.total_tokens = record.input_tokens.zip(record.output_tokens)
            .map(|(input, output)| input.saturating_add(cached).saturating_add(output))
            .or_else(|| fallback?.total_tokens);
        if last && prompt.status != ModelCallStatus::Running {
            record.acp_stop_reason = prompt.finish_reason.clone();
        }
        match self.status {
            Some(ModelCallStatus::Failed) => {
                record.status = ModelCallStatus::Failed;
                record.finish_reason = None;
                record.error_message = self
                    .error_message
                    .clone()
                    .or_else(|| last.then(|| prompt.error_message.clone()).flatten());
                record.error_kind = if last { prompt.error_kind.clone() } else { None };
            }
            Some(ModelCallStatus::Cancelled) => {
                record.status = ModelCallStatus::Cancelled;
                record.finish_reason = if last { prompt.finish_reason.clone() } else { None };
                record.error_message = None;
                record.error_kind = None;
            }
            _ if !last || (self.ended && prompt.status == ModelCallStatus::Cancelled) => {
                record.status = ModelCallStatus::Completed;
                record.finish_reason = None;
                record.error_message = None;
                record.error_kind = None;
            }
            _ if prompt.status == ModelCallStatus::Running => {
                record.finish_reason = None;
            }
            _ => {}
        }
        record
    }
}

/// The raw request and response of a call recorded in detailed mode.
#[derive(Debug, Default)]
pub struct ModelCallBodies {
    pub request: Vec<u8>,
    pub response: Vec<u8>,
}

pub enum ModelCallEvent {
    Started(ModelCallRecord),
    Finished {
        record: ModelCallRecord,
        bodies: Option<ModelCallBodies>,
    },
}

/// One in-flight model call, shared by the layers that each observe part of it.
pub struct ModelCall {
    started_at: Instant,
    events: async_channel::Sender<ModelCallEvent>,
    state: Mutex<ModelCallState>,
}

struct ModelCallState {
    record: ModelCallRecord,
    generations: BTreeMap<i64, AcpGeneration>,
    bodies: ModelCallBodies,
    on_first_request: Option<Box<dyn FnOnce() + Send>>,
    finished: bool,
}

impl ModelCall {
    pub fn new(
        record: ModelCallRecord,
        events: async_channel::Sender<ModelCallEvent>,
    ) -> Arc<Self> {
        // The channel is unbounded and only closes when the app shuts down.
        events
            .try_send(ModelCallEvent::Started(record.clone()))
            .ok();
        Arc::new(Self {
            started_at: Instant::now(),
            events,
            state: Mutex::new(ModelCallState {
                record,
                generations: BTreeMap::new(),
                bodies: ModelCallBodies::default(),
                on_first_request: None,
                finished: false,
            }),
        })
    }

    pub fn captures_bodies(&self) -> bool {
        self.state.lock().record.detailed
    }

    pub fn record_acp_context(&self, context: AcpCallContext) {
        self.state.lock().record.acp_context = Some(Arc::new(context));
    }

    pub fn record_thinking_effort(&self, effort: Option<String>) {
        self.state.lock().record.thinking_effort = effort;
    }

    /// Installed before invoking a provider so local queuing does not count as server latency.
    pub fn on_first_request(&self, notify: impl FnOnce() + Send + 'static) {
        self.state.lock().on_first_request = Some(Box::new(notify));
    }

    pub fn record_request(&self, upstream_url: String, body: Option<&[u8]>) {
        let mut state = self.state.lock();
        if let Some(notify) = state.on_first_request.take() {
            notify();
        }
        state.record.upstream_url = Some(upstream_url);
        state.bodies.response.clear();
        if let Some(body) = body {
            state.record.body_truncated |= body.len() > MAX_CAPTURED_BODY_BYTES;
            state.bodies.request = body[..body.len().min(MAX_CAPTURED_BODY_BYTES)].to_vec();
        }
    }

    pub fn replace_request_body(&self, body: &[u8]) {
        let mut state = self.state.lock();
        state.record.body_truncated |= body.len() > MAX_CAPTURED_BODY_BYTES;
        state.bodies.request = body[..body.len().min(MAX_CAPTURED_BODY_BYTES)].to_vec();
    }

    pub fn record_first_output(&self) {
        let elapsed = self.elapsed_ms();
        let mut state = self.state.lock();
        if state.record.acp_generation.is_none() {
            state.record.first_output_ms.get_or_insert(elapsed);
        }
    }

    pub fn increment_tool_count(&self) {
        *self.state.lock().record.tool_count.get_or_insert(0) += 1;
    }

    pub fn record_finish_reason(&self, reason: impl Into<String>) {
        self.state.lock().record.finish_reason = Some(reason.into());
    }

    /// The first observed index owns the pending row even if an earlier index arrives later.
    pub fn record_acp_generations(&self, updates: Vec<AcpGeneration>) {
        let mut state = self.state.lock();
        if state.finished {
            return;
        }
        let previous = state.generations.last_key_value().map(|(&index, _)| index);
        let mut changed = BTreeSet::new();
        let mut renumber_from = i64::MAX;
        for generation in updates {
            let index = generation.index;
            if state.generations.get(&index) == Some(&generation) {
                continue;
            }
            state.record.acp_generation.get_or_insert(index);
            if state.generations.insert(index, generation).is_none() {
                // Inserting a missing step shifts the suffix. Filling in usage does not.
                renumber_from = renumber_from.min(index);
            }
            changed.insert(index);
        }
        if let Some(previous) = previous
            && changed.last().is_some_and(|index| *index > previous)
        {
            changed.insert(previous);
        }
        let Some(&first) = changed.first() else { return };
        let count = state.generations.len();
        let mut sequence = count - state.generations.range(first..).count();
        for (&index, generation) in state.generations.range(first..) {
            sequence += 1;
            if index < renumber_from && !changed.contains(&index) {
                continue;
            }
            let last = sequence == count;
            let record = generation.record(&state.record, sequence as u32, last);
            let event = if last {
                ModelCallEvent::Started(record)
            } else {
                ModelCallEvent::Finished { record, bodies: None }
            };
            self.events.try_send(event).ok();
        }
    }

    pub fn record_prompt_end(&self) {
        self.state.lock().record.duration_ms = Some(self.elapsed_ms());
    }

    pub fn record_usage_details(
        &self,
        input_tokens: u64,
        output_tokens: u64,
        total_tokens: u64,
        cache_read_tokens: Option<u64>,
        cache_write_tokens: Option<u64>,
        reasoning_tokens: Option<u64>,
    ) {
        let mut state = self.state.lock();
        let record = &mut state.record;
        record.input_tokens = Some(input_tokens);
        record.output_tokens = Some(output_tokens);
        record.total_tokens = Some(total_tokens);
        record.cache_read_tokens = cache_read_tokens;
        record.cache_write_tokens = cache_write_tokens;
        if reasoning_tokens.is_some() {
            record.reasoning_tokens = reasoning_tokens;
        }
    }

    pub fn record_error_detail(
        &self,
        error_kind: impl Into<String>,
        error_message: impl Into<String>,
    ) {
        let mut state = self.state.lock();
        state.record.error_kind = Some(error_kind.into());
        state.record.error_message = Some(error_message.into());
    }

    pub fn record_response_headers(&self, http_status: u16) {
        let elapsed = self.elapsed_ms();
        let mut state = self.state.lock();
        state.record.http_status = Some(http_status);
        state.record.response_headers_ms = Some(elapsed);
    }

    pub fn append_response_body(&self, chunk: &[u8]) {
        let mut state = self.state.lock();
        let remaining = MAX_CAPTURED_BODY_BYTES.saturating_sub(state.bodies.response.len());
        state.record.body_truncated |= chunk.len() > remaining;
        state
            .bodies
            .response
            .extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }

    pub fn observe_event(
        &self,
        event: &Result<LanguageModelCompletionEvent, LanguageModelCompletionError>,
    ) {
        let elapsed = self.elapsed_ms();
        let mut state = self.state.lock();
        let record = &mut state.record;
        match event {
            Ok(
                LanguageModelCompletionEvent::Text(text)
                | LanguageModelCompletionEvent::Thinking { text, .. }
                | LanguageModelCompletionEvent::RedactedThinking { data: text },
            ) if !text.is_empty() => {
                record.first_output_ms.get_or_insert(elapsed);
            }
            Ok(LanguageModelCompletionEvent::ToolUse(_)) => {
                record.first_output_ms.get_or_insert(elapsed);
            }
            Ok(LanguageModelCompletionEvent::UsageUpdate(usage)) => apply_usage(record, *usage),
            Ok(LanguageModelCompletionEvent::Stop(reason)) => {
                record.finish_reason = Some(stop_reason_label(reason).to_string());
            }
            Err(error) => apply_error(record, error),
            Ok(_) => {}
        }
    }

    pub fn record_usage(&self, usage: TokenUsage) {
        apply_usage(&mut self.state.lock().record, usage);
    }

    pub fn record_error(&self, error: &LanguageModelCompletionError) {
        apply_error(&mut self.state.lock().record, error);
    }

    /// Reports the outcome once; later calls do nothing. `ended` says the call
    /// ran to its end, as opposed to being dropped by its caller.
    pub fn finish(&self, ended: bool) {
        let duration_ms = self.elapsed_ms();
        let mut state = self.state.lock();
        if state.finished {
            return;
        }
        state.finished = true;
        let bodies = std::mem::take(&mut state.bodies);
        let record = &mut state.record;
        record.duration_ms.get_or_insert(duration_ms);
        if record.acp_generation.is_some() && !ended && record.finish_reason.is_none() {
            record.finish_reason = Some("cancelled".into());
        }
        record.status = if record.error_message.is_some() {
            ModelCallStatus::Failed
        } else if record.finish_reason.as_deref() == Some("cancelled") {
            ModelCallStatus::Cancelled
        } else if ended || record.finish_reason.is_some() {
            ModelCallStatus::Completed
        } else {
            ModelCallStatus::Cancelled
        };
        if record.detailed && record.reasoning_tokens.is_none() && record.acp_generation.is_none() {
            record.reasoning_tokens = reasoning_tokens(&bodies.response);
        }
        let record = match state.generations.last_key_value() {
            Some((_, generation)) => generation.record(
                &state.record,
                state.generations.len() as u32,
                true,
            ),
            None => state.record.clone(),
        };
        let event = ModelCallEvent::Finished {
            bodies: record.detailed.then_some(bodies),
            record,
        };
        self.events.try_send(event).ok();
    }

    fn elapsed_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }
}

fn apply_usage(record: &mut ModelCallRecord, usage: TokenUsage) {
    record.input_tokens = Some(usage.input_tokens);
    record.output_tokens = Some(usage.output_tokens);
    record.total_tokens = Some(usage.total_tokens());
    record.cache_read_tokens = Some(usage.cache_read_input_tokens);
    record.cache_write_tokens = Some(usage.cache_creation_input_tokens);
}

fn apply_error(record: &mut ModelCallRecord, error: &LanguageModelCompletionError) {
    let debug = format!("{error:?}");
    record.error_kind = debug
        .split(|character: char| !character.is_alphanumeric())
        .next()
        .map(str::to_string);
    record.error_message = Some(error.to_string());
}

fn stop_reason_label(reason: &StopReason) -> &'static str {
    match reason {
        StopReason::EndTurn => "end_turn",
        StopReason::MaxTokens => "max_tokens",
        StopReason::ToolUse => "tool_use",
        StopReason::Refusal(_) => "refusal",
    }
}

/// `TokenUsage` doesn't carry reasoning tokens, so they're read from the raw
/// response. The last occurrence is the final usage report.
fn reasoning_tokens(response_body: &[u8]) -> Option<u64> {
    const KEY: &str = "\"reasoning_tokens\"";
    let text = String::from_utf8_lossy(response_body);
    let value = text[text.rfind(KEY)? + KEY.len()..]
        .trim_start()
        .strip_prefix(':')?
        .trim_start();
    let end = value
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(value.len());
    value[..end].parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn generation(index: i64) -> AcpGeneration {
        AcpGeneration {
            index,
            input_tokens: Some(10),
            output_tokens: Some(3),
            ..Default::default()
        }
    }

    #[test]
    fn late_generations_keep_stable_ids_and_one_transcript() {
        let (sender, events) = async_channel::unbounded();
        let call = ModelCall::new(ModelCallRecord {
            id: "prompt".into(),
            created_at_ms: 123,
            detailed: true,
            ..Default::default()
        }, sender);
        call.record_request("acp://test/session/prompt".into(), Some(b"prompt"));
        call.increment_tool_count();
        call.record_acp_generations(vec![generation(2), generation(3)]);
        call.record_acp_generations(vec![generation(1), generation(2), generation(3)]);
        call.record_acp_generations(vec![generation(4), generation(5)]);
        call.record_usage_details(50, 15, 65, Some(20), Some(4), Some(7));
        call.record_finish_reason("cancelled");
        call.finish(false);
        call.finish(true);

        let mut rows = BTreeMap::new();
        let mut transcripts = Vec::new();
        while let Ok(event) = events.try_recv() {
            let record = match event {
                ModelCallEvent::Started(record) => record,
                ModelCallEvent::Finished { record, bodies } => {
                    if let Some(bodies) = bodies {
                        transcripts.push((record.acp_generation, bodies.request));
                    }
                    record
                }
            };
            rows.insert(record.id.clone(), record);
        }
        assert_eq!(rows.len(), 5);
        assert_eq!(rows.get("prompt").and_then(|row| row.acp_generation), Some(2));
        assert_eq!(transcripts, [(Some(5), b"prompt".to_vec())]);
        for row in rows.values() {
            assert_eq!(row.acp_generation, Some(i64::from(row.upstream_sequence)));
            assert_eq!(row.run_id.as_deref(), Some("prompt"));
            assert_eq!(row.total_tokens, Some(13));
            assert_eq!((row.cache_write_tokens, row.reasoning_tokens), (None, None));
            assert_eq!(row.tool_count, None);
            assert!(row.time_is_prompt_start);
            assert_eq!(row.created_at_ms, 123);
            if row.acp_generation == Some(5) {
                assert_eq!(row.status, ModelCallStatus::Cancelled);
                assert_eq!(row.finish_reason.as_deref(), Some("cancelled"));
            } else {
                assert_eq!(row.status, ModelCallStatus::Completed);
                assert_eq!(row.finish_reason, None);
            }
        }
    }

    #[test]
    fn without_generation_metadata_the_prompt_is_the_only_record() {
        let (sender, events) = async_channel::unbounded();
        let call = ModelCall::new(ModelCallRecord::default(), sender);
        call.record_usage_details(10, 3, 13, None, None, Some(1));
        call.record_prompt_end();
        call.finish(true);
        assert!(matches!(events.try_recv(), Ok(ModelCallEvent::Started(_))));
        assert!(matches!(
            events.try_recv(),
            Ok(ModelCallEvent::Finished { record, bodies: None })
                if record.acp_generation.is_none()
                    && record.total_tokens == Some(13)
                    && record.reasoning_tokens == Some(1)
        ));
        assert!(events.is_empty());
    }

    #[test]
    fn completed_step_survives_outer_cancellation_and_single_step_usage_fills_gaps() {
        let (sender, events) = async_channel::unbounded();
        let call = ModelCall::new(ModelCallRecord::default(), sender);
        call.record_acp_generations(vec![AcpGeneration {
            ended: true,
            only_generation: true,
            cache_write_tokens: Some(0),
            ..generation(7)
        }]);
        call.record_usage_details(10, 3, 13, Some(6), Some(2), Some(1));
        call.finish(false);
        let record = std::iter::from_fn(|| events.try_recv().ok()).find_map(|event| match event {
            ModelCallEvent::Finished { record, .. } => Some(record),
            _ => None,
        }).expect("final generation");
        assert_eq!(record.status, ModelCallStatus::Completed);
        assert_eq!(record.finish_reason, None);
        assert_eq!(record.acp_stop_reason.as_deref(), Some("cancelled"));
        assert_eq!(record.cache_read_tokens, Some(6));
        assert_eq!(record.cache_write_tokens, Some(0));
        assert_eq!(record.reasoning_tokens, Some(1));
    }
}
