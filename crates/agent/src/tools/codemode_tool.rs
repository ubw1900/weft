use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use acp_thread::ClientUserMessageId;
use agent_client_protocol::v2::schema as acp;
use agent_settings::AgentSettings;
use anyhow::{Context as _, Result, anyhow, ensure};
use futures::{FutureExt as _, pin_mut, select_biased};
use gpui::{App, AsyncApp, SharedString, Task, WeakEntity};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use settings::{Settings as _, SettingsStore};

use crate::{AgentTool, AnyAgentTool, Thread, ToolCallEventStream, ToolInput};
use super::codemode_sandbox::{CONCURRENT_CALLS, MAX_MESSAGE_BYTES, Reply, Sandbox};

const MAX_SOURCE_BYTES: usize = 128 * 1024;
const MAX_ARGUMENT_BYTES: usize = 128 * 1024;
const MAX_REQUESTS: u32 = 128;
const MAX_CATALOG_BYTES: usize = 512 * 1024;
const MAX_OUTPUT_TOKENS: usize = 10_000;
const MAX_STORE_BYTES: usize = 1024 * 1024;
const MAX_STORE_VALUE_BYTES: usize = 256 * 1024;
const TRUNCATED: &str = "\n[Code Mode output truncated]";

#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct StoreChanges {
    set: BTreeMap<String, Value>,
    #[serde(rename = "delete")]
    deleted: BTreeSet<String>,
}

impl StoreChanges {
    pub(crate) fn is_empty(&self) -> bool {
        self.set.is_empty() && self.deleted.is_empty()
    }

    pub(crate) fn record(
        self,
        owner: ClientUserMessageId,
        history: &mut Vec<(ClientUserMessageId, Self)>,
    ) {
        if let Some((previous_owner, previous)) = history.last_mut()
            && *previous_owner == owner
        {
            for key in self.deleted {
                previous.set.remove(&key);
                previous.deleted.insert(key);
            }
            for (key, value) in self.set {
                previous.deleted.remove(&key);
                previous.set.insert(key, value);
            }
        } else {
            history.push((owner, self));
        }
    }

    pub(crate) fn apply(&self, store: &mut BTreeMap<String, Value>) {
        for key in &self.deleted { store.remove(key); }
        store.extend(self.set.iter().map(|(key, value)| (key.clone(), value.clone())));
    }

    pub(crate) fn validate(&self, store: &BTreeMap<String, Value>) -> Result<()> {
        for key in self.set.keys().chain(self.deleted.iter()) {
            ensure!(key.len() <= 4096, "Code Mode store key is too long");
        }
        for value in self.set.values() {
            ensure!(serde_json::to_vec(value)?.len() <= MAX_STORE_VALUE_BYTES, "Code Mode store value exceeds 256 KiB");
        }
        let mut updated = store.clone();
        self.apply(&mut updated);
        ensure!(serde_json::to_vec(&updated)?.len() <= MAX_STORE_BYTES, "Code Mode store exceeds 1 MiB");
        Ok(())
    }
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[schemars(description = r#"Run sandboxed JavaScript only for batch work or multi-tool orchestration: looping over many files/items, filtering or aggregating large intermediate outputs before returning a concise result, orchestrating complex MCP/conditional pipelines, or persisting JSON with store/load.
Do NOT use for single calls, a few parallel reads/searches, or ordinary read-then-edit work—call read_file, edit_file, grep, find_path, etc. directly so file contents stay in context and edits avoid extra JS escaping.
Use await tools.<name>({ ... }), tools[name](args), and Promise.allSettled. ALL_TOOLS holds {name, description, namespace} entries; await searchTools(query, {limit, namespace}), describeTool(name), or describeNamespace(name) to inspect schemas. Use text(value), console.log, or return to emit output; intermediate tool results stay inside the script. store(key, value) and load(key) persist JSON across successful runs. Calls still require normal tool permissions.
For regex patterns and Windows paths, prefer String.raw templates in JS while still escaping backslashes in JSON, e.g. const pattern = String.raw`^\s*\d+`; encoded in JSON as String.raw`^\\s*\\d+`."#)]
pub struct CodeModeInput {
    #[schemars(description = "JavaScript async function body, without Markdown fences. First line may be // @options: {\"timeout_ms\":60000,\"max_output_tokens\":10000}.")]
    code: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Options {
    timeout_ms: Option<u64>,
    max_output_tokens: Option<usize>,
}

fn parse_options(source: &str) -> Result<(&str, Duration, usize)> {
    ensure!(source.len() <= MAX_SOURCE_BYTES, "Code Mode script exceeds 128 KiB");
    let (first, rest) = source.split_once('\n').unwrap_or((source, ""));
    let (code, timeout, tokens) = if let Some(options) = first.trim_start().strip_prefix("// @options:") {
        let options: Options = serde_json::from_str(options).context("Invalid Code Mode options")?;
        (rest, options.timeout_ms.unwrap_or(60_000), options.max_output_tokens.unwrap_or(MAX_OUTPUT_TOKENS))
    } else {
        (source, 60_000, MAX_OUTPUT_TOKENS)
    };
    ensure!((1..=300_000).contains(&timeout), "Code Mode timeout_ms must be between 1 and 300000");
    ensure!((1..=MAX_OUTPUT_TOKENS).contains(&tokens), "Code Mode max_output_tokens must be between 1 and 10000");
    Ok((code, Duration::from_millis(timeout), tokens * 4))
}

pub struct CodeModeTool(WeakEntity<Thread>);

impl CodeModeTool {
    pub(crate) fn new(thread: WeakEntity<Thread>) -> Self { Self(thread) }
}

impl AgentTool for CodeModeTool {
    type Input = CodeModeInput;
    type Output = String;
    const NAME: &'static str = "codemode";

    fn kind() -> acp::ToolKind { acp::ToolKind::Other }

    fn initial_title(&self, _: Result<Self::Input, Value>, _: &mut App) -> SharedString {
        "Code Mode".into()
    }

    fn run(self: Arc<Self>, input: ToolInput<Self::Input>, events: ToolCallEventStream, cx: &mut App) -> Task<Result<String, String>> {
        cx.spawn(async move |cx| {
            let input = input.recv().await.map_err(|error| error.to_string())?;
            let mut output = Output::default();
            let result = run_script(&self.0, &input.code, events, &mut output, cx).await;
            let contents = output.finish();
            match result {
                Ok(()) => Ok(format!("Script completed\n{contents}")),
                Err(error) => {
                    let error = format!("{error:#}");
                    let error = &error[..error.floor_char_boundary(2048)];
                    Err(format!("Script failed: {error}\n{contents}"))
                }
            }
        })
    }
}

#[derive(Default)]
struct Output {
    text: String,
    truncated: bool,
    limit: usize,
}

impl Output {
    fn push(&mut self, text: &str) {
        let remaining = self.limit.saturating_sub(self.text.len());
        let take = text.floor_char_boundary(remaining);
        self.text.push_str(&text[..take]);
        if self.text.len() < self.limit { self.text.push('\n'); }
        self.truncated |= take < text.len();
    }

    fn finish(mut self) -> String {
        if self.truncated {
            let budget = self.limit.saturating_sub(TRUNCATED.len());
            self.text.truncate(self.text.floor_char_boundary(budget));
            self.text.push_str(TRUNCATED);
        }
        self.text
    }
}

enum Dispatch {
    Value(Value),
    Child(Child),
}

struct Child {
    cancellation: watch::Sender<bool>,
    events: ToolCallEventStream,
    task: Option<Task<()>>,
    finished: Rc<Cell<bool>>,
    terminal: bool,
}

impl Drop for Child {
    fn drop(&mut self) {
        if !self.finished.get() && let Some(task) = self.task.take() {
            if self.cancellation.send(true).is_err() {
                log::trace!("Code Mode child already stopped");
            }
            self.events.update_fields(|update| update.status(acp::ToolCallStatus::Failed));
            if self.terminal {
                // A started terminal must consume the cancellation signal to stop its process.
                task.detach();
            }
        }
    }
}

async fn run_script(thread: &WeakEntity<Thread>, source: &str, events: ToolCallEventStream, output: &mut Output, cx: &mut AsyncApp) -> Result<()> {
    let (code, timeout, limit) = parse_options(source)?;
    let deadline = Instant::now() + timeout;
    output.limit = limit;
    let (prompt, owner, store, catalog) = thread.read_with(cx, |thread, cx| thread.code_mode_start(cx))??;
    let catalog = catalog_summaries(&catalog, MAX_CATALOG_BYTES);
    let init = serde_json::to_string(&json!({ "catalog": catalog, "store": store, "output_bytes": limit }))?;
    ensure!(init.len() <= MAX_MESSAGE_BYTES, "Code Mode initialization exceeds its limit");

    let (disabled_tx, disabled_rx) = async_channel::bounded(1);
    let _settings_subscription = cx.update(|cx| {
        cx.observe_global::<SettingsStore>(move |cx| {
            if !AgentSettings::get_global(cx).enabled(cx) || !AgentSettings::get_global(cx).code_mode {
                match disabled_tx.try_send(()) {
                    Ok(()) | Err(async_channel::TrySendError::Full(())) | Err(async_channel::TrySendError::Closed(())) => {}
                }
            }
        })
    });
    let executor = cx.background_executor().clone();
    let timer = executor.timer(deadline.saturating_duration_since(Instant::now())).fuse();
    let cancelled = events.cancelled_by_user().fuse();
    let disabled = disabled_rx.recv().fuse();
    pin_mut!(timer, cancelled, disabled);
    let sandbox = Sandbox::spawn(&executor, code.to_owned(), init, deadline);
    let (result_tx, result_rx) = async_channel::bounded(CONCURRENT_CALLS);
    let mut children = BTreeMap::<u32, Child>::new();
    let mut queue = VecDeque::new();
    let mut last_id = 0;
    let mut replies_in_flight = 0_usize;

    loop {
        select_biased! {
            _ = cancelled => return Err(anyhow!("Code Mode cancelled")),
            _ = disabled => return Err(anyhow!("Code Mode was disabled")),
            _ = timer => return Err(anyhow!("Code Mode timed out")),
            batch = sandbox.batches.recv().fuse() => {
                let batch = batch.context("Code Mode sandbox stopped unexpectedly")??;
                for line in batch.output { output.push(&line); }
                output.truncated |= batch.truncated;
                if let Some(done) = batch.done {
                    if let Some(error) = done.error { return Err(anyhow!("{error}")); }
                    ensure!(Instant::now() < deadline, "Code Mode timed out");
                    ensure!(!events.was_cancelled_by_user(), "Code Mode cancelled");
                    let writes = done.writes.context("Missing Code Mode store changes")?;
                    thread.update(cx, |thread, cx| thread.code_mode_commit(&prompt, owner, writes, cx))??;
                    return Ok(());
                }
                ensure!(batch.waiting, "Code Mode is waiting for a promise that cannot settle");
                replies_in_flight -= usize::from(batch.handled_reply);
                for request in batch.requests {
                    ensure!(request.id == last_id + 1 && request.id <= MAX_REQUESTS, "Invalid Code Mode request ID");
                    last_id = request.id;
                    ensure!(request.payload.len() <= MAX_ARGUMENT_BYTES, "Code Mode request exceeds 128 KiB");
                    queue.push_back(request);
                }
            },
            reply = result_rx.recv().fuse() => {
                let reply: Reply = reply.context("Code Mode result channel closed")?;
                if let Some(mut child) = children.remove(&reply.id) {
                    drop(child.task.take());
                }
                send_reply(&sandbox, reply)?;
                replies_in_flight += 1;
            },
        }
        // A reply can settle the script, even after it leaves the channel but before the next batch.
        while replies_in_flight == 0 && children.len() < CONCURRENT_CALLS {
            let Some(request) = queue.pop_front() else { break };
            ensure!(Instant::now() < deadline && !events.was_cancelled_by_user(), "Code Mode interrupted");
            let id = request.id;
            let dispatched = cx.update(|cx| {
                let thread = thread.upgrade().context("Agent thread closed")?;
                let arguments: Vec<Value> = serde_json::from_str(&request.payload).context("Invalid Code Mode arguments")?;
                if request.kind != "tool" {
                    let catalog = thread.read(cx).code_mode_catalog(&prompt, cx)?;
                    return Ok(Dispatch::Value(discover(&catalog, &request.kind, &arguments)?));
                }
                let (name, input) = match arguments.as_slice() {
                    [Value::String(name), input @ Value::Object(_)] => (name, input.clone()),
                    _ => return Err(anyhow!("Expected tool name and an argument object")),
                };
                let (cancellation, receiver) = watch::channel(false);
                let nested = events.code_mode_child(id, receiver);
                let result = thread.update(cx, |thread, cx| {
                    thread.code_mode_call(&prompt, name, input, nested.clone(), cx)
                })?;
                let terminal = name.as_str() == crate::TerminalTool::NAME;
                let finished = Rc::new(Cell::new(false));
                let task = cx.spawn({
                    let finished = finished.clone();
                    let events = nested.clone();
                    let result_tx = result_tx.clone();
                    async move |_| {
                        let result = result.await;
                        finished.set(true);
                        if !events.was_cancelled_by_user() {
                            events.update_fields(|update| update.status(if result.is_ok() {
                                acp::ToolCallStatus::Completed
                            } else {
                                acp::ToolCallStatus::Failed
                            }));
                        }
                        let result = result.map_err(|error| format!("{error:#}"));
                        if result_tx.send(Reply { id, result }).await.is_err() {
                            return;
                        }
                    }
                });
                Ok(Dispatch::Child(Child {
                    cancellation, events: nested, task: Some(task), finished, terminal,
                }))
            });
            let result = match dispatched {
                Ok(Dispatch::Child(child)) => {
                    children.insert(id, child);
                    continue;
                }
                Ok(Dispatch::Value(value)) => Ok(value),
                Err(error) => Err(error.to_string()),
            };
            send_reply(&sandbox, Reply { id, result })?;
            replies_in_flight += 1;
        }
    }
}

fn send_reply(sandbox: &Sandbox, mut reply: Reply) -> Result<()> {
    match &mut reply.result {
        Ok(value) if serde_json::to_vec(value)?.len() > MAX_MESSAGE_BYTES - 256 => {
            reply.result = Err("Tool result exceeds the Code Mode limit".into());
        }
        Err(error) => error.truncate(error.floor_char_boundary(4096)),
        Ok(_) => {}
    }
    match sandbox.replies.try_send(reply) {
        Ok(()) | Err(async_channel::TrySendError::Closed(_)) => Ok(()),
        Err(async_channel::TrySendError::Full(_)) => Err(anyhow!("Code Mode reply queue is full")),
    }
}

type Catalog = BTreeMap<SharedString, Arc<dyn AnyAgentTool>>;

fn summary(name: &str, tool: &dyn AnyAgentTool) -> Value {
    let description = tool.description();
    let description: &str = description.as_ref();
    json!({ "name": name, "description": &description[..description.floor_char_boundary(512)], "namespace": tool.context_server_namespace() })
}

fn catalog_summaries(catalog: &Catalog, mut bytes: usize) -> Vec<Value> {
    catalog.iter().map_while(|(name, tool)| {
        let entry = summary(name, tool.as_ref());
        bytes = bytes.checked_sub(entry.to_string().len() + 1)?;
        Some(entry)
    }).collect()
}

fn discover(catalog: &Catalog, kind: &str, args: &[Value]) -> Result<Value> {
    let name = args.first().and_then(Value::as_str).context("Expected a string")?;
    match kind {
        "describe" => Ok(catalog.get(name).map_or(Value::Null, |tool| json!({
            "name": name, "description": tool.description(), "inputSchema": tool.input_schema(),
            "namespace": tool.context_server_namespace(),
        }))),
        "namespace" => {
            let tools: Vec<_> = catalog.iter().filter(|(_, tool)| tool.context_server_namespace() == Some(name))
                .map(|(tool_name, _)| tool_name.as_ref()).collect();
            if tools.is_empty() { Ok(Value::Null) } else { Ok(json!({"name": name, "tools": tools})) }
        }
        "search" => {
            let options = args.get(1).filter(|value| !value.is_null());
            ensure!(options.is_none_or(Value::is_object), "Expected search options object");
            let limit = if let Some(limit) = options.and_then(|value| value.get("limit")) {
                limit.as_u64().filter(|limit| (1..=32).contains(limit)).context("Search limit must be between 1 and 32")? as usize
            } else { 8 };
            let namespace = options.and_then(|value| value.get("namespace")).map(|value| {
                value.as_str().context("Search namespace must be a string")
            }).transpose()?;
            let terms: Vec<_> = name.split_whitespace().take(12).map(str::to_lowercase).collect();
            let mut matches: Vec<_> = catalog.iter().filter(|(_, tool)| {
                namespace.is_none_or(|namespace| tool.context_server_namespace() == Some(namespace))
            }).filter_map(|(name, tool)| {
                let description = tool.description().to_lowercase();
                let lower_name = name.to_lowercase();
                let score: usize = terms.iter().map(|term| {
                    2 * usize::from(lower_name.contains(term.as_str())) + usize::from(description.contains(term.as_str()))
                }).sum();
                (score > 0 || terms.is_empty()).then_some((score, name, tool))
            }).collect();
            matches.sort_by_key(|(score, name, _)| (std::cmp::Reverse(*score), *name));
            Ok(Value::Array(matches.into_iter().take(limit).map(|(_, name, tool)| summary(name, tool.as_ref())).collect()))
        }
        _ => Err(anyhow!("Unknown Code Mode request")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codemode_options_reject_unbounded_execution_and_output() {
        let (code, timeout, output) = parse_options("return 1;").unwrap();
        assert_eq!(code, "return 1;");
        assert_eq!(timeout, Duration::from_secs(60));
        assert_eq!(output, 40_000);
        assert!(parse_options(r#"// @options: {"timeout_ms":300001}"#).is_err());
        assert!(parse_options(r#"// @options: {"max_output_tokens":10001}"#).is_err());
        let mut output = Output { limit: 40, ..Output::default() };
        output.push(&"文".repeat(100));
        let output = output.finish();
        assert!(output.len() <= 40 && output.ends_with(TRUNCATED));
    }

    #[test]
    fn codemode_store_bounds_updates_and_supports_deletion() {
        let mut store = BTreeMap::from([("cursor".to_owned(), json!(9))]);
        let changes: StoreChanges = serde_json::from_value(json!({"set":{"other":true},"delete":["cursor"]})).unwrap();
        changes.validate(&store).unwrap();
        changes.apply(&mut store);
        assert_eq!(store, BTreeMap::from([("other".to_owned(), json!(true))]));
        let too_large = StoreChanges {
            set: BTreeMap::from([("text".into(), json!("x".repeat(MAX_STORE_VALUE_BYTES)))]),
            deleted: BTreeSet::new(),
        };
        assert!(too_large.validate(&store).is_err());
    }
}
