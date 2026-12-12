use crate::{LanguageModelCompletionError, LanguageModelCompletionEvent, StopReason, TokenUsage};
use gpui::{App, Global};
use parking_lot::Mutex;
use std::{future::Future, sync::Arc, time::Instant};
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
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ModelCallRecord {
    pub id: String,
    pub run_id: Option<String>,
    pub conversation_id: Option<String>,
    pub upstream_sequence: u32,
    pub provider_id: String,
    pub model_id: String,
    pub created_at_ms: i64,
    pub status: ModelCallStatus,
    pub thinking_effort: Option<String>,
    pub finish_reason: Option<String>,
    pub upstream_url: Option<String>,
    pub http_status: Option<u16>,
    pub duration_ms: Option<u64>,
    pub response_headers_ms: Option<u64>,
    pub first_output_ms: Option<u64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub message_count: usize,
    pub tool_count: usize,
    pub detailed: bool,
    pub body_truncated: bool,
    pub error_kind: Option<String>,
    pub error_message: Option<String>,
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
                bodies: ModelCallBodies::default(),
                on_first_request: None,
                finished: false,
            }),
        })
    }

    pub fn captures_bodies(&self) -> bool {
        self.state.lock().record.detailed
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
        self.state
            .lock()
            .record
            .first_output_ms
            .get_or_insert(elapsed);
    }

    pub fn increment_tool_count(&self) {
        self.state.lock().record.tool_count += 1;
    }

    pub fn record_finish_reason(&self, reason: impl Into<String>) {
        self.state.lock().record.finish_reason = Some(reason.into());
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
                LanguageModelCompletionEvent::Text(_)
                | LanguageModelCompletionEvent::Thinking { .. }
                | LanguageModelCompletionEvent::RedactedThinking { .. }
                | LanguageModelCompletionEvent::ToolUse(_),
            ) => {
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
        record.duration_ms = Some(duration_ms);
        record.status = if record.error_message.is_some() {
            ModelCallStatus::Failed
        } else if record.finish_reason.as_deref() == Some("cancelled") {
            ModelCallStatus::Cancelled
        } else if ended || record.finish_reason.is_some() {
            ModelCallStatus::Completed
        } else {
            ModelCallStatus::Cancelled
        };
        if record.detailed && record.reasoning_tokens.is_none() {
            record.reasoning_tokens = reasoning_tokens(&bodies.response);
        }
        let event = ModelCallEvent::Finished {
            record: record.clone(),
            bodies: record.detailed.then_some(bodies),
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
