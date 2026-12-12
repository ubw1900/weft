use std::{collections::VecDeque, time::Duration};

use futures::{AsyncReadExt as _, StreamExt as _, stream};
use http_client::{AsyncBody, StatusCode};
use language_model::{
    GeminiReplayContent, GeminiReplayToolCall, LanguageModelCompletionError,
    LanguageModelCompletionEvent as Event, LanguageModelCompletionStream,
    LanguageModelProviderName, LanguageModelToolUse, LanguageModelToolUseId,
    LanguageModelToolUseInput, ProviderErrorCategory, RefusalDetails, RefusalStage, StopReason,
    TokenUsage,
};
use serde_json::{Value, json};

use super::gemini_compatible::ReplaySource;

type EventResult = Result<Event, LanguageModelCompletionError>;

pub(super) fn api_error(
    provider_name: LanguageModelProviderName,
    status: Option<StatusCode>,
    retry_after: Option<Duration>,
    body: &str,
) -> LanguageModelCompletionError {
    let value = serde_json::from_str::<Value>(body).ok();
    let error = value
        .as_ref()
        .and_then(|v| v.get("error"))
        .or(value.as_ref());
    let message = error
        .and_then(|v| v.get("message"))
        .and_then(Value::as_str)
        .unwrap_or(body)
        .to_owned();
    let code = error
        .and_then(|v| v.get("status"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            error.and_then(|v| v.get("code")).map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| v.to_string())
            })
        });
    let status = status.or_else(|| {
        error
            .and_then(|v| v.get("code"))
            .and_then(Value::as_u64)
            .and_then(|n| u16::try_from(n).ok())
            .and_then(|n| StatusCode::from_u16(n).ok())
    });
    let category = match code.as_deref() {
        Some("UNAUTHENTICATED") => ProviderErrorCategory::Authentication,
        Some("PERMISSION_DENIED") => ProviderErrorCategory::Permission,
        Some("NOT_FOUND") => ProviderErrorCategory::EndpointNotFound,
        Some("RESOURCE_EXHAUSTED") => ProviderErrorCategory::RateLimit,
        Some("UNAVAILABLE") => ProviderErrorCategory::Overloaded,
        Some("DEADLINE_EXCEEDED") => ProviderErrorCategory::Timeout,
        Some("ABORTED") | Some("ALREADY_EXISTS") => ProviderErrorCategory::Conflict,
        Some("INTERNAL") | Some("DATA_LOSS") => ProviderErrorCategory::InternalServer,
        Some("INVALID_ARGUMENT") | Some("FAILED_PRECONDITION") | Some("OUT_OF_RANGE") => status
            .map(|s| ProviderErrorCategory::from_http_status(s, &message))
            .unwrap_or(ProviderErrorCategory::InvalidRequest),
        _ => status
            .map(|s| ProviderErrorCategory::from_http_status(s, &message))
            .unwrap_or(ProviderErrorCategory::Other),
    };
    LanguageModelCompletionError::ProviderRejection {
        provider: provider_name,
        status,
        code,
        message,
        retry_after,
        category,
    }
}

struct ResponseState {
    body: AsyncBody,
    source: ReplaySource,
    provider: LanguageModelProviderName,
    queue: VecDeque<EventResult>,
    line: Vec<u8>,
    data: Vec<String>,
    skip_lf: bool,
    first_line: bool,
    content: Option<Value>,
    tool_calls: Vec<GeminiReplayToolCall>,
    finish: Option<EventResult>,
    prompt: u64,
    tool_input: u64,
    cached: u64,
    candidates: u64,
    thoughts: u64,
    done: bool,
}

impl ResponseState {
    fn parse(&mut self, data: &str) {
        let value: Value = match serde_json::from_str(data) {
            Ok(value) => value,
            Err(error) => {
                self.queue
                    .push_back(Err(LanguageModelCompletionError::DeserializeResponse {
                        provider: self.provider.clone(),
                        error,
                    }));
                self.done = true;
                return;
            }
        };
        if value.get("error").is_some() {
            self.queue
                .push_back(Err(api_error(self.provider.clone(), None, None, data)));
            self.done = true;
            return;
        }
        if let Some(usage) = value.get("usageMetadata").and_then(Value::as_object) {
            if let Some(n) = usage.get("promptTokenCount").and_then(Value::as_u64) {
                self.prompt = n;
            }
            if let Some(n) = usage.get("toolUsePromptTokenCount").and_then(Value::as_u64) {
                self.tool_input = n;
            }
            if let Some(n) = usage.get("cachedContentTokenCount").and_then(Value::as_u64) {
                self.cached = n;
            }
            if let Some(n) = usage.get("candidatesTokenCount").and_then(Value::as_u64) {
                self.candidates = n;
            }
            if let Some(n) = usage.get("thoughtsTokenCount").and_then(Value::as_u64) {
                self.thoughts = n;
            }
            self.queue.push_back(Ok(Event::UsageUpdate(TokenUsage {
                input_tokens: self
                    .prompt
                    .saturating_sub(self.cached)
                    .saturating_add(self.tool_input),
                output_tokens: self.candidates.saturating_add(self.thoughts),
                cache_read_input_tokens: self.cached,
                cache_creation_input_tokens: 0,
            })));
        }
        if let Some(reason) = value
            .pointer("/promptFeedback/blockReason")
            .and_then(Value::as_str)
            .filter(|s| {
                !matches!(
                    *s,
                    "" | "BLOCK_REASON_UNSPECIFIED" | "BLOCKED_REASON_UNSPECIFIED"
                )
            })
        {
            self.finish = Some(Ok(Event::Stop(refusal(reason, RefusalStage::Input))));
        }
        let Some(candidate) =
            value
                .get("candidates")
                .and_then(Value::as_array)
                .and_then(|candidates| {
                    candidates.iter().find(|candidate| {
                        candidate.get("index").and_then(Value::as_u64).unwrap_or(0) == 0
                    })
                })
        else {
            return;
        };
        if let Some(content) = candidate.get("content").filter(|v| v.is_object()) {
            let stored = self
                .content
                .get_or_insert_with(|| json!({"role": "model", "parts": []}));
            if let Some(fields) = content.as_object() {
                for (key, value) in fields {
                    if key != "parts" {
                        stored[key] = value.clone();
                    }
                }
            }
            if let Some(parts) = content.get("parts").and_then(Value::as_array) {
                for part in parts {
                    let parts = stored["parts"].as_array_mut().expect("parts is an array");
                    let part_index = parts.len();
                    parts.push(part.clone());
                    if let Some(text) = part
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        let event = if part.get("thought").and_then(Value::as_bool) == Some(true) {
                            Event::Thinking {
                                text: text.to_owned(),
                                signature: None,
                            }
                        } else {
                            Event::Text(text.to_owned())
                        };
                        self.queue.push_back(Ok(event));
                    }
                    if let Some(call) = part.get("functionCall") {
                        if let Some(name) = call.get("name").and_then(Value::as_str) {
                            let id: LanguageModelToolUseId =
                                uuid::Uuid::new_v4().to_string().into();
                            let input = call.get("args").cloned().unwrap_or_else(|| json!({}));
                            self.tool_calls.push(GeminiReplayToolCall {
                                id: id.clone(),
                                part_index,
                            });
                            self.queue
                                .push_back(Ok(Event::ToolUse(LanguageModelToolUse {
                                    id,
                                    name: name.into(),
                                    raw_input: input.to_string(),
                                    input: LanguageModelToolUseInput::Json(input),
                                    is_input_complete: true,
                                    thought_signature: None,
                                })));
                        }
                    }
                }
            }
        }
        if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
            let stop = match reason {
                "" | "FINISH_REASON_UNSPECIFIED" => return,
                "STOP" if self.tool_calls.is_empty() => StopReason::EndTurn,
                "STOP" => StopReason::ToolUse,
                "MAX_TOKENS" => StopReason::MaxTokens,
                "SAFETY"
                | "RECITATION"
                | "BLOCKLIST"
                | "PROHIBITED_CONTENT"
                | "SPII"
                | "IMAGE_SAFETY"
                | "IMAGE_PROHIBITED_CONTENT"
                | "IMAGE_RECITATION" => refusal(reason, RefusalStage::Output),
                _ => {
                    let message = candidate
                        .get("finishMessage")
                        .and_then(Value::as_str)
                        .unwrap_or(reason);
                    self.finish = Some(Err(LanguageModelCompletionError::Other(anyhow::anyhow!(
                        "Gemini 生成结束（{reason}）：{message}"
                    ))));
                    return;
                }
            };
            self.finish = Some(Ok(Event::Stop(stop)));
        }
    }

    fn dispatch(&mut self) {
        if !self.data.is_empty() {
            let data = std::mem::take(&mut self.data).join("\n");
            self.parse(&data);
        }
    }

    fn line(&mut self) {
        let bytes = std::mem::take(&mut self.line);
        let mut line = String::from_utf8_lossy(&bytes).into_owned();
        if self.first_line {
            self.first_line = false;
            if line.starts_with('\u{feff}') {
                line = line.trim_start_matches('\u{feff}').to_owned();
            }
        }
        if line.is_empty() {
            self.dispatch();
            return;
        }
        if line.starts_with(':') {
            return;
        }
        let (field, value) = line.split_once(':').unwrap_or((&line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        if field == "data" {
            self.data.push(value.to_owned());
        }
    }

    fn finish(&mut self) {
        if let Some(content) = self.content.take() {
            let replay = GeminiReplayContent {
                provider_id: std::mem::take(&mut self.source.provider_id),
                api_url: std::mem::take(&mut self.source.api_url),
                model_id: std::mem::take(&mut self.source.model_id),
                content,
                tool_calls: std::mem::take(&mut self.tool_calls),
            };
            self.queue
                .push_back(Ok(Event::ReasoningDetails(replay.into_details())));
        }
        if let Some(event) = self.finish.take() {
            self.queue.push_back(event);
        } else {
            self.queue
                .push_back(Err(LanguageModelCompletionError::StreamEndedUnexpectedly {
                    provider: self.provider.clone(),
                }));
        }
        self.done = true;
    }
}

fn refusal(reason: &str, stage: RefusalStage) -> StopReason {
    StopReason::Refusal(Some(RefusalDetails {
        reason: reason.to_owned(),
        categories: Vec::new(),
        stage: Some(stage),
    }))
}

pub(super) fn stream_events(
    body: AsyncBody,
    source: ReplaySource,
    provider_name: LanguageModelProviderName,
) -> LanguageModelCompletionStream {
    let state = ResponseState {
        body,
        source,
        provider: provider_name,
        queue: VecDeque::new(),
        line: Vec::new(),
        data: Vec::new(),
        skip_lf: false,
        first_line: true,
        content: None,
        tool_calls: Vec::new(),
        finish: None,
        prompt: 0,
        tool_input: 0,
        cached: 0,
        candidates: 0,
        thoughts: 0,
        done: false,
    };
    stream::unfold(state, |mut state| async move {
        loop {
            if let Some(event) = state.queue.pop_front() {
                return Some((event, state));
            }
            if state.done {
                return None;
            }
            let mut buffer = [0u8; 8192];
            match state.body.read(&mut buffer).await {
                Ok(0) => {
                    if !state.line.is_empty() {
                        state.line();
                    }
                    state.dispatch();
                    if !state.done {
                        state.finish();
                    }
                }
                Ok(n) => {
                    for &byte in &buffer[..n] {
                        if state.skip_lf {
                            state.skip_lf = false;
                            if byte == b'\n' {
                                continue;
                            }
                        }
                        match byte {
                            b'\r' => {
                                state.line();
                                state.skip_lf = true;
                            }
                            b'\n' => state.line(),
                            _ => state.line.push(byte),
                        }
                        if state.done {
                            break;
                        }
                    }
                }
                Err(error) => {
                    state.queue.push_back(Err(
                        LanguageModelCompletionError::ApiReadResponseError {
                            provider: state.provider.clone(),
                            error,
                        },
                    ));
                    state.done = true;
                }
            }
        }
    })
    .boxed()
}
