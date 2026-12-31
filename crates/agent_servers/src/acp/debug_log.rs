// The log shows v1 and v2 traffic. v1's ID type also covers the `null` ID of error
// responses, which v2 keeps even though v2 requests can't use it.
use agent_client_protocol::{Error, v1::schema::RequestId};
use serde_json::Value;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

const MAX_STDERR_BYTES: usize = 16 * 1024;
const MAX_MESSAGE_BYTES: usize = 128 * 1024;
const MAX_PENDING_MESSAGES: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcpDebugMessageDirection {
    Incoming,
    Outgoing,
    Stderr,
    Local,
}

#[derive(Clone)]
pub enum AcpDebugMessageContent {
    Request {
        id: RequestId,
        method: Arc<str>,
        params: Option<serde_json::Value>,
    },
    Response {
        id: RequestId,
        result: Result<Option<serde_json::Value>, Error>,
    },
    Notification {
        method: Arc<str>,
        params: Option<serde_json::Value>,
    },
    Stderr {
        line: Arc<str>,
    },
}

#[derive(Clone)]
pub struct AcpDebugMessage {
    pub direction: AcpDebugMessageDirection,
    pub message: AcpDebugMessageContent,
    pub byte_len: usize,
}

#[derive(Clone)]
struct ParsedDebugMessage {
    message: AcpDebugMessage,
    valid_envelope: bool,
}

impl AcpDebugMessage {
    fn stderr(line: &str) -> Self {
        Self {
            direction: AcpDebugMessageDirection::Stderr,
            message: AcpDebugMessageContent::Stderr { line: line.into() },
            byte_len: line.len(),
        }
    }

    fn limited(mut self) -> Self {
        if self.byte_len > MAX_MESSAGE_BYTES {
            // Only the display copy is limited. Preserve small RPC headers for correlation.
            let marker = serde_json::json!({"truncated": true, "originalBytes": self.byte_len});
            let small_id =
                |id: &RequestId| !matches!(id, RequestId::Str(value) if value.len() > 1024);
            self.message = match self.message {
                AcpDebugMessageContent::Request { id, method, .. }
                    if small_id(&id) && method.len() <= 1024 =>
                {
                    AcpDebugMessageContent::Request {
                        id,
                        method,
                        params: Some(marker),
                    }
                }
                AcpDebugMessageContent::Notification { method, .. } if method.len() <= 1024 => {
                    AcpDebugMessageContent::Notification {
                        method,
                        params: Some(marker),
                    }
                }
                AcpDebugMessageContent::Response { id, result } if small_id(&id) => {
                    let result = match result {
                        Ok(_) => Ok(Some(marker)),
                        Err(error) => {
                            Err(Error::new(error.code, "ACP error truncated").data(marker))
                        }
                    };
                    AcpDebugMessageContent::Response { id, result }
                }
                AcpDebugMessageContent::Stderr { line } => {
                    let start =
                        line.ceil_char_boundary(line.len().saturating_sub(MAX_MESSAGE_BYTES - 3));
                    AcpDebugMessageContent::Stderr {
                        line: format!("…{}", &line[start..]).into(),
                    }
                }
                _ => AcpDebugMessageContent::Notification {
                    method: "[oversized ACP header]".into(),
                    params: Some(marker),
                },
            };
            self.byte_len = MAX_MESSAGE_BYTES;
        }
        self
    }

    fn parse_value(
        direction: AcpDebugMessageDirection,
        mut value: Value,
        byte_len: usize,
    ) -> Option<ParsedDebugMessage> {
        let object = value.as_object_mut()?;
        // Malformed frames are useful diagnostics, but cannot authorize protocol fallback.
        let valid_envelope = object.get("jsonrpc").and_then(serde_json::Value::as_str)
            == Some("2.0")
            && if object.contains_key("method") {
                object
                    .get("method")
                    .is_some_and(serde_json::Value::is_string)
                    && !object.contains_key("result")
                    && !object.contains_key("error")
            } else {
                object.contains_key("result") != object.contains_key("error")
            };

        let parsed_id = object
            .get("id")
            .map(|raw| serde_json::from_value::<RequestId>(raw.clone()));

        let message = if let Some(method) = object.get("method").and_then(|method| method.as_str())
        {
            match parsed_id {
                Some(Ok(id)) => AcpDebugMessageContent::Request {
                    id,
                    method: method.into(),
                    params: object.remove("params"),
                },
                Some(Err(err)) => {
                    log::warn!("跳过 ID 无法解析的 JSON-RPC 消息: {err}");
                    return None;
                }
                None => AcpDebugMessageContent::Notification {
                    method: method.into(),
                    params: object.remove("params"),
                },
            }
        } else if let Some(parsed_id) = parsed_id {
            let id = match parsed_id {
                Ok(id) => id,
                Err(err) => {
                    log::warn!("跳过 ID 无法解析的 JSON-RPC 响应: {err}");
                    return None;
                }
            };

            if let Some(error) = object.get("error") {
                let acp_error =
                    serde_json::from_value::<Error>(error.clone()).unwrap_or_else(|err| {
                        log::warn!("反序列化 ACP 错误失败: {err}");
                        Error::internal_error().data(error.to_string())
                    });

                AcpDebugMessageContent::Response {
                    id,
                    result: Err(acp_error),
                }
            } else {
                AcpDebugMessageContent::Response {
                    id,
                    result: Ok(object.remove("result")),
                }
            }
        } else {
            return None;
        };

        Some(ParsedDebugMessage {
            message: Self {
                direction,
                message,
                byte_len,
            },
            valid_envelope,
        })
    }
}

pub(super) trait MessageObserver: Send + Sync {
    fn is_active(&self) -> bool;
    fn observe_json_object(
        &self,
        direction: AcpDebugMessageDirection,
        object: &serde_json::Map<String, Value>,
        raw_json: &str,
    );
}

#[derive(Default)]
struct AcpDebugLogState {
    subscribers: Vec<async_channel::Sender<AcpDebugMessage>>,
    generation: u64,
    initialization: Option<InitializationExchange>,
    stderr: String,
    observer: Option<Arc<dyn MessageObserver>>,
}

struct InitializationExchange {
    request_id: RequestId,
    request: AcpDebugMessage,
    response: Option<ParsedDebugMessage>,
}

pub struct AcpDebugSubscription {
    receiver: async_channel::Receiver<AcpDebugMessage>,
    state: Weak<Mutex<AcpDebugLogState>>,
}

impl AcpDebugSubscription {
    pub async fn recv(&self) -> Result<AcpDebugMessage, async_channel::RecvError> {
        self.receiver.recv().await
    }

    pub fn drain_pending(&self) -> impl Iterator<Item = AcpDebugMessage> + '_ {
        std::iter::from_fn(|| self.receiver.try_recv().ok()).take(self.receiver.len())
    }
}

impl Drop for AcpDebugSubscription {
    fn drop(&mut self) {
        self.receiver.close();
        if let Some(state) = self.state.upgrade() {
            let mut state = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.subscribers.retain(|sender| !sender.is_closed());
        }
    }
}

impl AcpDebugLogState {
    fn record_stderr(&mut self, line: &str) {
        if !line.is_empty() {
            let start = line.ceil_char_boundary(line.len().saturating_sub(MAX_STDERR_BYTES));
            if !self.stderr.is_empty() {
                self.stderr.push('\n');
            }
            self.stderr.push_str(&line[start..]);
            if self.stderr.len() > MAX_STDERR_BYTES {
                let start = self
                    .stderr
                    .ceil_char_boundary(self.stderr.len() - MAX_STDERR_BYTES);
                self.stderr.drain(..start);
            }
        }
        if !self.subscribers.is_empty() {
            self.publish(AcpDebugMessage::stderr(line));
        }
    }

    fn publish(&self, message: AcpDebugMessage) {
        let Some((last, others)) = self.subscribers.split_last() else {
            return;
        };
        let message = message.limited();
        // A slow panel must never block the ACP transport. Prefer the newest events.
        for sender in others {
            if sender.force_send(message.clone()).is_err() {
                log::debug!("ACP 日志面板已关闭");
            }
        }
        if last.force_send(message).is_err() {
            log::debug!("ACP 日志面板已关闭");
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct AcpDebugLog {
    state: Arc<Mutex<AcpDebugLogState>>,
    isolated: bool,
}

impl AcpDebugLog {
    pub(super) fn new(isolated: bool) -> Self {
        Self {
            isolated,
            ..Self::default()
        }
    }

    fn state(&self) -> MutexGuard<'_, AcpDebugLogState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(super) fn initialization_response(&self) -> Option<Result<Option<Value>, Error>> {
        let state = self.state();
        let response = state.initialization.as_ref()?.response.as_ref()?;
        if !response.valid_envelope {
            return None;
        }
        match &response.message.message {
            AcpDebugMessageContent::Response { result, .. } => Some(result.clone()),
            _ => None,
        }
    }

    pub(super) fn subscribe(&self) -> (Vec<AcpDebugMessage>, AcpDebugSubscription) {
        let mut state = self.state();
        let mut startup = Vec::new();
        if let Some(exchange) = &state.initialization {
            startup.push(exchange.request.clone());
            if let Some(response) = &exchange.response {
                startup.push(response.message.clone().limited());
            }
        }
        if !state.stderr.is_empty() {
            startup.push(AcpDebugMessage::stderr(&state.stderr));
        }
        let (sender, receiver) = async_channel::bounded(MAX_PENDING_MESSAGES);
        state.subscribers.push(sender);
        state.generation = state.generation.wrapping_add(1);
        (
            startup,
            AcpDebugSubscription {
                receiver,
                state: Arc::downgrade(&self.state),
            },
        )
    }

    pub(super) fn capture_generation(&self) -> Option<u64> {
        let state = self.state();
        (!state.subscribers.is_empty()).then_some(state.generation)
    }

    pub(super) fn set_observer(&self, observer: Arc<dyn MessageObserver>) {
        self.state().observer = Some(observer);
    }

    pub(super) fn record_line(&self, direction: AcpDebugMessageDirection, line: &str) {
        let (observer, record) = {
            let mut state = self.state();
            if direction == AcpDebugMessageDirection::Stderr {
                let line = if self.isolated {
                    "Antigravity CLI 输出已隐藏，请检查版本、登录和独立配置目录"
                } else {
                    line
                };
                state.record_stderr(line);
                return;
            }
            let needs_initialization = match direction {
                AcpDebugMessageDirection::Outgoing => state.initialization.is_none(),
                AcpDebugMessageDirection::Incoming => state
                    .initialization
                    .as_ref()
                    .is_some_and(|exchange| exchange.response.is_none()),
                _ => false,
            };
            let record = needs_initialization
                || !state.subscribers.is_empty()
                || (direction == AcpDebugMessageDirection::Incoming && !state.stderr.is_empty());
            (state.observer.clone(), record)
        };
        let observer = observer.filter(|observer| observer.is_active());
        if !record && observer.is_none() {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let redact = self.isolated
            && (line.contains("mcpServers")
                || line.contains("systemPrompt")
                || line.contains("Bearer weft-"));
        let process = |mut value: Value, batch: bool| {
            let Some(object) = value.as_object_mut() else {
                return;
            };
            if redact && let Some(params) = object.get_mut("params") {
                *params = serde_json::json!({"redacted":true});
            }
            let serialized;
            let raw = if batch || redact {
                serialized = value.to_string();
                if redact
                    && (serialized.contains("Bearer weft-") || serialized.contains("\"append\":\""))
                {
                    return;
                }
                serialized.as_str()
            } else {
                line
            };
            if let Some(observer) = &observer
                && let Some(object) = value.as_object()
            {
                observer.observe_json_object(direction, object, raw);
            }
            if record
                && let Some(mut parsed) = AcpDebugMessage::parse_value(direction, value, raw.len())
            {
                // A batch entry is not a valid standalone initialize response.
                parsed.valid_envelope &= !batch;
                self.record_message(parsed);
            }
        };
        match value {
            Value::Array(entries) => {
                for entry in entries {
                    process(entry, true);
                }
            }
            value => process(value, false),
        }
    }

    pub(super) fn record_local(&self, method: &'static str, params: Value, byte_len: usize) {
        self.state().publish(AcpDebugMessage {
            direction: AcpDebugMessageDirection::Local,
            message: AcpDebugMessageContent::Notification {
                method: method.into(),
                params: Some(params),
            },
            byte_len: method.len() + byte_len,
        });
    }

    fn record_message(&self, parsed: ParsedDebugMessage) {
        let mut state = self.state();
        let message = &parsed.message;
        // Client writes may race the agent's final stderr. Only incoming traffic invalidates it.
        if message.direction == AcpDebugMessageDirection::Incoming {
            state.stderr.clear();
        }
        match (message.direction, &message.message) {
            (
                AcpDebugMessageDirection::Outgoing,
                AcpDebugMessageContent::Request { id, method, .. },
            ) if parsed.valid_envelope
                && method.as_ref() == "initialize"
                && state.initialization.is_none() =>
            {
                state.initialization = Some(InitializationExchange {
                    request_id: id.clone(),
                    request: message.clone().limited(),
                    response: None,
                });
            }
            (AcpDebugMessageDirection::Incoming, AcpDebugMessageContent::Response { id, .. }) => {
                if let Some(exchange) = &mut state.initialization
                    && exchange.request_id == *id
                    && exchange.response.is_none()
                {
                    exchange.response = Some(parsed.clone());
                }
            }
            _ => {}
        }
        state.publish(parsed.message);
    }

    pub(super) fn trailing_stderr(&self) -> Option<String> {
        let state = self.state();
        (!state.stderr.is_empty()).then(|| state.stderr.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_status_debug_messages_preserve_the_wire_payload() {
        use AcpDebugMessageDirection::{Incoming, Outgoing};
        use serde_json::json;

        let snapshot = json!({
            "state": "authenticated",
            "accounts": [{"label": "Work", "email": "user@example.test", "active": true}],
            "_meta": {"source": "test"}
        });
        let legacy = json!({"authStatus": {"kind": "account", "label": "Work"}});
        let log = AcpDebugLog::default();
        let (_, live) = log.subscribe();
        log.record_line(
            Outgoing,
            r#"{"jsonrpc":"2.0","id":1,"method":"auth/status","params":{}}"#,
        );
        for message in [
            json!({"jsonrpc":"2.0", "id":1, "result":snapshot}),
            json!({"jsonrpc":"2.0", "method":"auth/status_update", "params":snapshot}),
            json!({"jsonrpc":"2.0", "method":"_auth/status_update", "params":legacy}),
        ] {
            log.record_line(Incoming, &message.to_string());
        }
        let payloads = live
            .drain_pending()
            .filter_map(|entry| match entry.message {
                AcpDebugMessageContent::Response {
                    result: Ok(value), ..
                } => value,
                AcpDebugMessageContent::Notification { params, .. } => params,
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(payloads, [snapshot.clone(), snapshot, legacy]);
        assert!(log.subscribe().0.is_empty());
    }

    #[test]
    fn malformed_initialization_envelopes_never_become_fallback_evidence() {
        for response in [
            r#"{"id":"initialize","result":{"protocolVersion":1}}"#,
            r#"{"jsonrpc":"1.0","id":"initialize","result":{"protocolVersion":1}}"#,
            r#"{"jsonrpc":"2.0","id":"initialize","result":{"protocolVersion":1},"error":{"code":-32022,"message":"Unsupported","data":{"requested":2,"supported":[1]}}}"#,
            r#"{"jsonrpc":"2.0","id":"initialize","method":null,"result":{"protocolVersion":1}}"#,
            r#"[{"jsonrpc":"2.0","id":"initialize","result":{"protocolVersion":2,"agentCapabilities":{},"agentInfo":{"name":"agent","version":"1"}}}]"#,
        ] {
            let log = AcpDebugLog::default();
            let (_, live) = log.subscribe();
            log.record_line(
                AcpDebugMessageDirection::Outgoing,
                r#"{"jsonrpc":"2.0","id":"initialize","method":"initialize","params":{"protocolVersion":2}}"#,
            );
            log.record_line(AcpDebugMessageDirection::Incoming, response);
            assert!(log.initialization_response().is_none(), "{response}");
            log.record_line(
                AcpDebugMessageDirection::Incoming,
                r#"{"jsonrpc":"2.0","id":"initialize","result":{"protocolVersion":1}}"#,
            );
            assert!(
                log.initialization_response().is_none(),
                "无效的首个响应不得被替换"
            );
            assert_eq!(live.drain_pending().count(), 3, "诊断信息仍然可见");
        }
    }

    #[test]
    fn initialization_evidence_is_correlated_and_survives_queue_eviction() {
        let log = AcpDebugLog::default();
        let (_, live) = log.subscribe();
        log.record_line(
            AcpDebugMessageDirection::Outgoing,
            r#"{"jsonrpc":"2.0","id":"initialize","method":"initialize","params":{"protocolVersion":2}}"#,
        );
        log.record_line(
            AcpDebugMessageDirection::Incoming,
            r#"{"jsonrpc":"2.0","id":"unrelated","result":{"protocolVersion":1}}"#,
        );
        assert!(log.initialization_response().is_none());
        log.record_line(
            AcpDebugMessageDirection::Incoming,
            r#"{"jsonrpc":"2.0","id":"initialize","error":{"code":-32022,"message":"Unsupported","data":{"requested":2,"supported":[1]}}}"#,
        );
        log.record_line(
            AcpDebugMessageDirection::Incoming,
            r#"{"jsonrpc":"2.0","id":"initialize","result":{"protocolVersion":2}}"#,
        );
        for _ in 0..MAX_PENDING_MESSAGES {
            log.record_line(
                AcpDebugMessageDirection::Incoming,
                r#"{"jsonrpc":"2.0","method":"_noise"}"#,
            );
        }
        let error = log
            .initialization_response()
            .expect("已保留的初始化响应")
            .expect_err("以首个响应为准");
        assert_eq!(error.code, Error::new(-32022, "").code);
        assert_eq!(
            error.data,
            Some(serde_json::json!({"requested": 2, "supported": [1]}))
        );
        let messages = live.drain_pending().collect::<Vec<_>>();
        assert_eq!(messages.len(), MAX_PENDING_MESSAGES);
        assert!(
            messages.iter().all(|message| matches!(
                message.message,
                AcpDebugMessageContent::Notification { .. }
            ))
        );
    }

    #[test]
    fn preserves_shared_request_ids_payloads_and_runtime_error_data() {
        let id = RequestId::Str("opaque/request:雪".into());
        let params = serde_json::json!({
            "sessionId": "session",
            "update": {"sessionUpdate": "_future", "payload": [null, 7]}
        });
        let request = serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": "session/update", "params": params
        });
        let request = AcpDebugMessage::parse_value(AcpDebugMessageDirection::Outgoing, request, 0)
            .expect("一个请求");
        let AcpDebugMessageContent::Request {
            id: request_id,
            method,
            params: actual_params,
        } = &request.message.message
        else {
            panic!("请求消息");
        };
        assert_eq!(request_id, &id);
        assert_eq!(method.as_ref(), "session/update");
        assert_eq!(actual_params, &Some(params));

        let error = serde_json::json!({
            "code": -32999, "message": "Unknown runtime error",
            "data": {"retain": [null, false, {"nested": "雪"}]}
        });
        let response = serde_json::json!({"jsonrpc": "2.0", "id": id, "error": error});
        let response =
            AcpDebugMessage::parse_value(AcpDebugMessageDirection::Incoming, response, 0)
                .expect("一个响应");
        let AcpDebugMessageContent::Response {
            id: response_id,
            result: Err(actual_error),
        } = &response.message.message
        else {
            panic!("错误响应");
        };
        assert_eq!(response_id, &id);
        assert_eq!(
            serde_json::to_value(actual_error).expect("运行时错误"),
            error
        );
    }

    #[test]
    fn trailing_stderr_only_uses_final_stderr_block() {
        let debug_log = AcpDebugLog::default();
        debug_log.record_line(AcpDebugMessageDirection::Stderr, "stale stderr");
        debug_log.record_line(
            AcpDebugMessageDirection::Incoming,
            r#"{"method":"initialized"}"#,
        );

        assert_eq!(debug_log.trailing_stderr(), None);

        debug_log.record_line(AcpDebugMessageDirection::Stderr, "recent stderr");
        assert_eq!(
            debug_log.trailing_stderr().as_deref(),
            Some("recent stderr")
        );
    }

    #[test]
    fn trailing_stderr_is_not_hidden_by_client_traffic() {
        let debug_log = AcpDebugLog::default();
        debug_log.record_line(AcpDebugMessageDirection::Stderr, "startup error");
        debug_log.record_line(
            AcpDebugMessageDirection::Outgoing,
            r#"{"jsonrpc":"2.0","id":"startup","method":"initialize","params":{}}"#,
        );
        debug_log.record_line(AcpDebugMessageDirection::Stderr, "error detail");
        debug_log.record_line(
            AcpDebugMessageDirection::Outgoing,
            r#"{"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":"startup"}}"#,
        );
        assert_eq!(
            debug_log.trailing_stderr().as_deref(),
            Some("startup error\nerror detail")
        );

        debug_log.record_line(
            AcpDebugMessageDirection::Incoming,
            r#"{"jsonrpc":"2.0","id":"startup","result":{}}"#,
        );
        debug_log.record_line(
            AcpDebugMessageDirection::Outgoing,
            r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"session"}}"#,
        );
        assert_eq!(debug_log.trailing_stderr(), None);

        debug_log.record_line(AcpDebugMessageDirection::Stderr, "recent error");
        debug_log.record_line(
            AcpDebugMessageDirection::Outgoing,
            r#"{"jsonrpc":"2.0","id":"next","method":"session/new","params":{}}"#,
        );
        assert_eq!(debug_log.trailing_stderr().as_deref(), Some("recent error"));
    }

    #[test]
    fn debug_log_records_each_json_rpc_batch_entry() {
        let debug_log = AcpDebugLog::default();
        let (_, live) = debug_log.subscribe();
        debug_log.record_line(
            AcpDebugMessageDirection::Incoming,
            r#"{"jsonrpc":"2.0","method":"legacy/update"}"#,
        );
        debug_log.record_line(
            AcpDebugMessageDirection::Incoming,
            r#"[
                {"jsonrpc":"2.0","method":"session/update","params":{"value":1}},
                null,
                [{"jsonrpc":"2.0","method":"nested/update"}],
                {"jsonrpc":"2.0","id":1,"method":"session/one","params":{"value":2}},
                {"jsonrpc":"2.0","id":{"invalid":true},"method":"invalid/id"}
            ]"#,
        );
        debug_log.record_line(
            AcpDebugMessageDirection::Outgoing,
            r#"[
                {"jsonrpc":"2.0","id":1,"result":{"accepted":true}},
                {"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Invalid Request"}}
            ]"#,
        );

        let messages: Vec<_> = live.drain_pending().collect();
        let mut messages = messages.iter();

        assert!(matches!(
            messages.next(),
            Some(AcpDebugMessage {
                direction: AcpDebugMessageDirection::Incoming,
                message: AcpDebugMessageContent::Notification { method, .. },
                ..
            }) if method.as_ref() == "legacy/update"
        ));
        assert!(matches!(
            messages.next(),
            Some(AcpDebugMessage {
                direction: AcpDebugMessageDirection::Incoming,
                message: AcpDebugMessageContent::Notification { method, .. },
                ..
            }) if method.as_ref() == "session/update"
        ));
        assert!(matches!(
            messages.next(),
            Some(AcpDebugMessage {
                direction: AcpDebugMessageDirection::Incoming,
                message: AcpDebugMessageContent::Request { id, method, .. },
                ..
            }) if id == &RequestId::Number(1) && method.as_ref() == "session/one"
        ));
        assert!(matches!(
            messages.next(),
            Some(AcpDebugMessage {
                direction: AcpDebugMessageDirection::Outgoing,
                message: AcpDebugMessageContent::Response {
                    id,
                    result: Ok(Some(_)),
                },
                ..
            }) if id == &RequestId::Number(1)
        ));
        assert!(matches!(
            messages.next(),
            Some(AcpDebugMessage {
                direction: AcpDebugMessageDirection::Outgoing,
                message: AcpDebugMessageContent::Response {
                    id,
                    result: Err(_),
                },
                ..
            }) if id == &RequestId::Null
        ));
        assert!(messages.next().is_none());
    }
}
