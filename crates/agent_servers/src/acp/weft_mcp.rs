use super::antigravity_usage::SessionMonitor;
use crate::AntigravityTools;
use agent_client_protocol::{v1::schema as acp, v2::schema as acp_v2};
use anyhow::{Context as _, Result, ensure};
use context_server::types::{self, CallToolParams};
use db::kvp::KeyValueStore;
use futures::{FutureExt as _, channel::oneshot, future::Shared};
use gpui::{App, AppContext as _, AsyncApp, Entity, FutureExt as _, Task, WeakEntity};
use language_model::{AcpCallContext, AcpRolloverReason, AcpSessionMode};
use project::{Project, trusted_worktrees::TrustedWorktrees};
use sha2::{Digest as _, Sha256};
use serde_json::{Value, json};
use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::{BTreeMap, BTreeSet, HashMap},
    io::Read,
    rc::Rc,
    sync::{Arc, atomic::{AtomicBool, Ordering}},
};
use tiny_http::{Header, Method, Request, Response, Server};
use util::ResultExt as _;
use uuid::Uuid;

const MAX_BODY: u64 = 8 * 1024 * 1024;

struct Message {
    request: Request,
    body: Value,
}

struct Listener {
    server: Arc<Server>,
    stopped: Arc<AtomicBool>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        self.server.unblock();
    }
}

fn receive(mut request: Request, host: &str, secret: &str) -> std::io::Result<Option<Message>> {
    let status = if request.url() != "/mcp" {
        404
    } else if !request.headers().iter().any(|header| header.field.equiv("Host") && header.value.as_str() == host)
        || request.headers().iter().any(|header| header.field.equiv("Origin") || (header.field.equiv("Host") && header.value.as_str() != host)) {
        403
    } else if !request.headers().iter().any(|header| header.field.equiv("Authorization") && header.value.as_str() == secret) {
        401
    } else if request.method() != &Method::Post {
        405
    } else if request.body_length().is_some_and(|length| length as u64 > MAX_BODY) {
        413
    } else {
        let mut bytes = Vec::new();
        request.as_reader().take(MAX_BODY + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BODY {
            413
        } else if let Ok(body) = serde_json::from_slice::<Value>(&bytes)
            && body.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
            && body.get("method").is_some_and(Value::is_string)
            && body.get("id").is_none_or(|id| id.is_string() || id.is_i64())
        {
            return Ok(Some(Message { request, body }));
        } else {
            400
        }
    };
    request.respond(Response::empty(status))?;
    Ok(None)
}

fn listen() -> Result<(Listener, acp::McpServer, async_channel::Receiver<Message>)> {
    let server = Arc::new(Server::http(("127.0.0.1", 0)).map_err(|error| anyhow::anyhow!("{error}"))?);
    let host = server.server_addr().to_ip().context("无法获取 Weft MCP 端口")?.to_string();
    let secret = format!("Bearer weft-{}", Uuid::new_v4());
    let config = acp::McpServer::Http(
        acp::McpServerHttp::new("weft", format!("http://{host}/mcp"))
            .headers(vec![acp::HttpHeader::new("Authorization", secret.clone())]),
    );
    let (sender, receiver) = async_channel::bounded(32);
    let stopped = Arc::new(AtomicBool::new(false));
    let listener = Listener { server: server.clone(), stopped: stopped.clone() };
    std::thread::Builder::new().name("weft-mcp".into()).spawn(move || {
        while !stopped.load(Ordering::Acquire) {
            let request = match server.recv() {
                Ok(request) => request,
                Err(error) => {
                    if !stopped.load(Ordering::Acquire) {
                        log::error!("Weft MCP 接收失败：{error}");
                    }
                    break;
                }
            };
            if let Some(Some(message)) = receive(request, &host, &secret).log_err()
                && sender.send_blocking(message).is_err()
            {
                break;
            }
        }
    })?;
    Ok((listener, config, receiver))
}

fn reply(request: Request, id: Option<Value>, result: Result<Value, (i32, String)>, cx: &AsyncApp) {
    cx.background_spawn(async move {
        let Some(id) = id else {
            request.respond(Response::empty(202)).log_err();
            return;
        };
        let body = match result {
            Ok(result) => json!({"jsonrpc":"2.0", "id":id, "result":result}),
            Err((code, message)) => json!({"jsonrpc":"2.0", "id":id, "error":{"code":code, "message":message}}),
        };
        let Ok(header) = Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]) else {
            log::error!("无法构造 MCP 响应头");
            return;
        };
        request.respond(Response::from_string(body.to_string()).with_header(header)).log_err();
    }).detach();
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct Snapshot {
    pub(super) model: String,
    pub(super) roots: Vec<std::path::PathBuf>,
    pub(super) plan: bool,
    #[serde(default)]
    history: Option<Value>,
    digest: String,
    #[serde(default)]
    defer_system_information: bool,
    #[serde(default)]
    catalog_digest: Option<String>,
}

impl Snapshot {
    pub(super) fn key(id: &str) -> String {
        format!("weft-antigravity-session:{id}")
    }

    pub(super) fn read(store: &KeyValueStore, id: &str) -> Result<Option<Self>> {
        store.read_kvp(&Self::key(id))?.map(|value| serde_json::from_str(&value))
            .transpose().context("无法读取 Antigravity 会话快照")
    }
}

struct ActiveTurn {
    id: Uuid,
    session_id: String,
    model: String,
    plan: bool,
    revoked: bool,
    pending_warning: Option<acp::ContentChunk>,
}

const MAX_WARNING_BYTES: usize = 512;

fn interruption_notice(chunk: &acp::ContentChunk) -> Option<(i64, &str)> {
    let step = chunk.message_id.as_ref()?.0.strip_prefix("step-")?.parse().ok()?;
    let acp::ContentBlock::Text(text) = &chunk.content else { return None };
    let detail = text.text.trim().strip_prefix('⚠')?.trim_start_matches('\u{fe0f}').trim();
    let message = detail.strip_prefix("Agent execution terminated due to error: ").unwrap_or(detail);
    let interrupted = matches!(message.trim_end_matches('.'),
        "FAILED_PRECONDITION (code 400): User location is not supported for the API use"
        | "PERMISSION_DENIED (code 403): Your location is not eligible for this service at this time. Detected location: CN"
        | "There was a network issue connecting to the server, please try again"
        | "The stream was interrupted. Please continue the task you were working on"
    ) || message.contains("unexpected EOF")
        || (message.contains("stream chunk") && message.contains("keep-alive"))
        || message.contains("connection reset by peer")
        || message.contains("An existing connection was forcibly closed by the remote host");
    interrupted.then_some((step, detail))
}

type PendingSave = Shared<Task<Result<(), Arc<anyhow::Error>>>>;

// ACP v1 drops non-standard top-level fields. Keep Antigravity's MCP identity alongside
// the SDK fields so a conflicting server cannot disappear during deserialization.
pub(super) fn preserve_tool_identity(line: String) -> String {
    const KEYS: [&str; 4] = ["mcpServerName", "serverName", "mcpToolName", "toolName"];
    if !line.contains("\"toolCallId\"") || !KEYS.iter().any(|key| line.contains(*key)) {
        return line;
    }
    let Ok(mut message) = serde_json::from_str::<Value>(&line) else { return line };
    let path = match message.get("method").and_then(Value::as_str) {
        Some("session/update") => "/params/update",
        Some("session/request_permission") => "/params/toolCall",
        _ => return line,
    };
    let Some(call) = message.pointer_mut(path).and_then(Value::as_object_mut) else { return line };
    if !KEYS.iter().any(|key| call.contains_key(*key)) {
        return line;
    }
    let mut meta = match call.remove("_meta") {
        Some(Value::Object(meta)) => meta,
        Some(Value::Null) | None => acp::Meta::new(),
        _ => return line,
    };
    for key in KEYS {
        if let Some(value) = call.remove(key) {
            if meta.get(key).is_some_and(|previous| previous != &value) {
                // A non-string identity is rejected by ToolSource::observe.
                meta.insert(key.to_owned(), Value::Null);
            } else {
                meta.insert(key.to_owned(), value);
            }
        }
    }
    call.insert("_meta".into(), Value::Object(meta));
    message.to_string()
}

#[derive(Default)]
struct ToolSource {
    weft_server: bool,
    name: Option<String>,
    kind: Option<acp::ToolKind>,
    rejected: bool,
    finished: bool,
    previewing: bool,
}

impl ToolSource {
    // ACP can split the identity across tool_call, tool_call_update and request_permission.
    // Never infer it from the display title or caller-controlled rawInput.
    fn observe(
        &mut self,
        catalog: &ToolCatalog,
        name: Option<&str>,
        meta: Option<&acp::Meta>,
        kind: Option<acp::ToolKind>,
        status: Option<acp::ToolCallStatus>,
    ) {
        if self.rejected || self.finished {
            return;
        }
        self.finished = matches!(status, Some(acp::ToolCallStatus::Completed | acp::ToolCallStatus::Failed));
        if let Some(kind) = kind.filter(|kind| *kind != acp::ToolKind::Other) {
            if self.kind.is_some_and(|previous| previous != kind) {
                self.rejected = true;
                return;
            }
            self.kind = Some(kind);
        }
        if let Some(name) = name {
            self.observe_name(catalog, name);
        }
        if let Some(meta) = meta {
            for fields in std::iter::once(meta).chain(meta.get("antigravity").and_then(Value::as_object)) {
                for (key, value) in fields {
                    match key.as_str() {
                        "mcpServerName" | "serverName" | "server" => match value.as_str() {
                            Some("weft") => self.weft_server = true,
                            Some("") => (),
                            _ => self.rejected = true,
                        },
                        "mcpToolName" | "toolName" | "tool" | "name" | acp_thread::TOOL_NAME_META_KEY => {
                            if let Some(name) = value.as_str() {
                                self.observe_name(catalog, name);
                            } else {
                                self.rejected = true;
                            }
                        }
                        _ => (),
                    }
                }
            }
        }
    }

    fn observe_update(&mut self, catalog: &ToolCatalog, update: &acp::ToolCallUpdate) {
        self.observe(
            catalog,
            update.fields.name.as_deref(),
            update.meta.as_ref(),
            update.fields.kind,
            update.fields.status,
        );
    }

    fn observe_name(&mut self, catalog: &ToolCatalog, name: &str) {
        if name.is_empty() || name == "call_mcp_tool" {
            return;
        }
        let short = if let Some(short) = catalog.resolve(None, name) {
            self.weft_server = true;
            short
        } else if catalog.names.contains(name) {
            name
        } else {
            self.rejected = true;
            return;
        };
        if let Some(previous) = &self.name {
            self.rejected |= previous != short;
        } else {
            self.name = Some(short.to_owned());
        }
    }

    fn weft_name(&self) -> Option<&str> {
        self.name.as_deref().filter(|_| self.weft_server && !self.rejected)
    }
}

pub(super) struct ToolCatalog {
    pub(super) names: BTreeSet<String>,
    digest: String,
}

impl ToolCatalog {
    fn new(tools: &mut [Value]) -> Result<Self> {
        // The producer uses a BTreeMap, but schema objects may arrive in any key order.
        let mut names = BTreeSet::new();
        for tool in tools.iter_mut() {
            names.insert(tool["name"].as_str().context("无效的 Weft 工具名称")?.to_owned());
            tool.sort_all_objects();
        }
        let digest = format!("{:x}", Sha256::digest(serde_json::to_vec(tools)?));
        Ok(Self { names, digest })
    }

    pub(super) fn resolve<'a>(&self, server: Option<&str>, name: &'a str) -> Option<&'a str> {
        if server.is_some_and(|server| server != "weft") {
            return None;
        }
        let declared = declared_tool_name(name, |candidate| self.names.contains(candidate))?;
        // A bare name alone is not evidence that an ACP permission request belongs to Weft.
        (server.is_some() || declared != name).then_some(declared)
    }
}

fn declared_tool_name<'a>(name: &'a str, contains: impl Fn(&str) -> bool) -> Option<&'a str> {
    // A mounted MCP server can itself be called `weft`. Prefer its exact registered
    // name and unwrap at most one outer namespace added by the ACP runtime.
    if contains(name) {
        return Some(name);
    }
    name.strip_prefix("mcp_weft_")
        .or_else(|| name.strip_prefix("mcp__weft__"))
        .filter(|candidate| contains(candidate))
}

const DYNAMIC_TOOL: &str = "call_dynamic_tool";

#[derive(PartialEq, serde::Serialize, serde::Deserialize)]
struct HostContext {
    // Keep the old layout on resume: reordering a saved prefix would resend all instructions.
    #[serde(default)]
    defer_system_information: bool,
    prompt: String,
    tools: BTreeMap<String, Value>,
}

impl HostContext {
    fn read(&self, tools: &dyn AntigravityTools, model: &str, cx: &mut App) -> Result<Self> {
        let prompt = tools.system_prompt(model, self.defer_system_information, cx)?;
        Self::new(prompt, self.defer_system_information, tools.catalog(cx))
    }

    fn new(prompt: String, defer_system_information: bool, tools: Vec<Value>) -> Result<Self> {
        let mut definitions = BTreeMap::new();
        for definition in tools {
            let name = definition["name"].as_str().context("无效的 Weft 工具名称")?;
            ensure!(name != DYNAMIC_TOOL, "Weft 工具名称 {DYNAMIC_TOOL} 已保留");
            definitions.insert(name.to_owned(), definition);
        }
        Ok(Self { prompt, defer_system_information, tools: definitions })
    }

    fn declared_tools(&self) -> Vec<Value> {
        let mut tools: Vec<_> = self.tools.values().cloned().collect();
        tools.push(json!({
            "name": DYNAMIC_TOOL,
            "description": "Invoke a tool added or given a new input schema by a later Host tool update. Use only when that update specifies this route.",
            "inputSchema": {
                "type": "object",
                "properties": { "name": {"type": "string"}, "arguments": {"type": "object"} },
                "required": ["name", "arguments"], "additionalProperties": false
            }
        }));
        tools
    }

    fn needs_dynamic_call(&self, name: &str, definition: &Value) -> bool {
        self.tools.get(name).is_none_or(|initial| initial["inputSchema"] != definition["inputSchema"])
    }
}

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AntigravityWorkspace {
    roots: Vec<std::path::PathBuf>,
    restricted: bool,
}

impl AntigravityWorkspace {
    pub fn capture(project: &Entity<Project>, cx: &App) -> Self {
        let project = project.read(cx);
        // default_path_list substitutes the home directory or a file's parent. Neither
        // proves that the same worktree is still part of the project.
        let roots = project.visible_worktrees(cx)
            .map(|tree| tree.read(cx).abs_path().to_path_buf())
            .collect();
        Self {
            roots,
            restricted: TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx),
        }
    }

    pub fn check_current(&self, project: &Entity<Project>, cx: &App) -> Result<()> {
        ensure!(self == &Self::capture(project, cx), "工作区或信任状态在请求准备期间发生变化，请重新发送");
        Ok(())
    }

    fn root_listing<'a>(&self, prompt: &'a str) -> Option<(&'a str, &'a str, &'a str)> {
        const HEADING: &str = "The current project contains the following root directories:";
        let (before, after) = prompt.split_once(HEADING)?;
        if after.contains(HEADING) {
            return None;
        }
        let after = after.strip_prefix("\n\n").or_else(|| after.strip_prefix("\r\n\r\n"))?;
        let mut rest = after;
        for root in &self.roots {
            let (line, tail) = rest.split_once('\n')?;
            let line = line.strip_suffix('\r').unwrap_or(line);
            if line.strip_prefix("- `")?.strip_suffix('`')? != root.to_str()? {
                return None;
            }
            rest = tail;
        }
        if rest.starts_with("- `") {
            return None;
        }
        Some((before, after.get(..after.len() - rest.len())?, rest))
    }

    fn check_transition(&self, next: &Self) -> Result<()> {
        if self == next {
            return Ok(());
        }
        ensure!(!self.restricted && !next.restricted,
            "工作区受限或信任状态已变化，请还原工作区或新建对话");
        ensure!(self.roots.iter().any(|root| next.roots.contains(root)),
            "工作区已移空或没有保留原项目根目录，请还原工作区或新建对话");
        Ok(())
    }
}

// Keep the exact prefix and the last submitted state separate. A replacement CLI needs
// the former for resume, while the next prompt only needs changes since the latter.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct EmbeddedAntigravitySnapshot {
    session_id: String,
    #[serde(flatten)]
    workspace: AntigravityWorkspace,
    #[serde(default)]
    roots_are_worktrees: bool,
    initial: Arc<HostContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current: Option<Arc<HostContext>>,
}

impl EmbeddedAntigravitySnapshot {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn checked_workspace<'a>(
        &'a self,
        next: &'a AntigravityWorkspace,
    ) -> Result<&'a AntigravityWorkspace> {
        // Older snapshots only stored working directories. Use the rendered roots
        // to disambiguate empty projects and single files from their parents.
        if !self.roots_are_worktrees {
            let host = self.current.as_ref().unwrap_or(&self.initial);
            if self.workspace.restricted == next.restricted && next.root_listing(&host.prompt).is_some() {
                return Ok(next);
            }
            ensure!(self.workspace.root_listing(&host.prompt).is_some(),
                "旧版 Antigravity 快照无法确认根目录变化，请先在原工作区恢复会话");
        }
        self.workspace.check_transition(next)?;
        Ok(&self.workspace)
    }

    pub(super) fn restore(
        &self, project: &Entity<Project>, workspace: &AntigravityWorkspace,
    ) -> Option<Rc<EmbeddedContext>> {
        Uuid::parse_str(&self.session_id).ok()?;
        let current = self.current.as_ref().unwrap_or(&self.initial);
        for context in [&self.initial, current] {
            if context.tools.iter().any(|(name, tool)| {
                name == DYNAMIC_TOOL || tool["name"].as_str() != Some(name.as_str())
            }) {
                return None;
            }
        }
        Some(Rc::new(EmbeddedContext {
            project: project.downgrade(),
            initial: self.initial.clone(),
            current: RefCell::new(SubmittedContext {
                workspace: workspace.clone(),
                host: current.clone(),
            }),
        }))
    }
}

struct SubmittedContext {
    workspace: AntigravityWorkspace,
    host: Arc<HostContext>,
}

pub(super) struct EmbeddedContext {
    project: WeakEntity<Project>,
    initial: Arc<HostContext>,
    current: RefCell<SubmittedContext>,
}

impl EmbeddedContext {
    pub(super) fn snapshot(&self, session_id: &str) -> EmbeddedAntigravitySnapshot {
        let current = self.current.borrow();
        EmbeddedAntigravitySnapshot {
            session_id: session_id.to_owned(),
            workspace: current.workspace.clone(),
            roots_are_worktrees: true,
            initial: self.initial.clone(),
            current: (current.host != self.initial).then(|| current.host.clone()),
        }
    }

    pub(super) fn check_workspace(&self, project: &Entity<Project>, next: &AntigravityWorkspace) -> Result<()> {
        ensure!(self.project.entity_id() == project.entity_id(), "Antigravity 会话属于其他项目，请在原项目中继续");
        self.current.borrow().workspace.check_transition(next)
    }

    fn matches_workspace(&self, cx: &App) -> bool {
        self.project.upgrade().is_some_and(|project| {
            self.current.borrow().workspace.check_current(&project, cx).is_ok()
        })
    }

    fn instruction_delta(previous: &str, next: &str) -> String {
        // Count occurrences so sparse edits do not resend the unchanged rules between them.
        fn compare<'a>(text: &'a str, other: &str) -> (Vec<&'a str>, Vec<(usize, &'a str)>) {
            let mut counts = HashMap::<&str, usize>::new();
            for line in other.split_inclusive('\n') {
                *counts.entry(line).or_default() += 1;
            }
            let mut retained = Vec::new();
            let mut unmatched = Vec::new();
            for (index, line) in text.split_inclusive('\n').enumerate() {
                if let Some(count) = counts.get_mut(line) && *count > 0 {
                    *count -= 1;
                    retained.push(line);
                } else {
                    unmatched.push((index + 1, line));
                }
            }
            (retained, unmatched)
        }
        let (old_order, removed) = compare(previous, next);
        let (new_order, added) = compare(next, previous);
        if old_order != new_order {
            return format!("[Host instructions updated] The following reordered workspace instructions replace the previous ones:\n{next}");
        }
        format!(
            "[Host instructions updated] Apply these changes to the previous workspace instructions. Removed lines no longer apply. Each entry is [line number, text].\n{}",
            json!({"removed": removed, "added": added}),
        )
    }

    fn delta(&self, next: &HostContext, workspace: &AntigravityWorkspace) -> String {
        let current = self.current.borrow();
        let previous = &current.host;
        let mut notices = Vec::new();
        if previous.prompt != next.prompt {
            // Project rules also follow worktree order. Only shorten the update when
            // everything outside the rendered root listing stayed byte-identical.
            let old = &current.workspace;
            let notice = if old.roots != workspace.roots
                && old.roots.len() == workspace.roots.len()
                && old.roots.iter().all(|root| workspace.roots.contains(root))
                && let Some((before, _, after)) = old.root_listing(&previous.prompt)
                && let Some((prefix, listing, suffix)) = workspace.root_listing(&next.prompt)
                && before == prefix && after == suffix
            {
                format!("[Host instructions updated] Replace the project root directory list with this order:\n{listing}")
            } else {
                Self::instruction_delta(&previous.prompt, &next.prompt)
            };
            notices.push(notice);
        }
        if previous.tools != next.tools {
            let removed = previous.tools.keys().filter(|name| !next.tools.contains_key(*name)).collect::<Vec<_>>();
            let mut direct = Vec::new();
            let mut dynamic = Vec::new();
            for (name, definition) in &next.tools {
                if previous.tools.get(name) == Some(definition) { continue; }
                if self.initial.needs_dynamic_call(name, definition) {
                    dynamic.push(definition);
                } else {
                    direct.push(definition);
                }
            }
            notices.push(format!(
                "[Host tool update] Removed tools are unavailable. Call direct tools as declared. For dynamic tools use the Weft tool `{DYNAMIC_TOOL}` with {{\"name\":\"<exact name from dynamic>\",\"arguments\":{{...}}}}. These definitions supersede earlier ones.\n{}",
                json!({"removed": removed, "direct": direct, "dynamic": dynamic}),
            ));
        }
        notices.join("\n\n")
    }

    fn resolve_call(&self, name: &str, mut arguments: Value) -> Result<(String, Value)> {
        let current = self.current.borrow();
        let current = &current.host;
        let dynamic = name == DYNAMIC_TOOL;
        let name = if dynamic {
            let target = arguments.get("name").and_then(Value::as_str).context("缺少 Weft 工具名称")?;
            let target = declared_tool_name(target, |candidate| {
                current.tools.contains_key(candidate) || self.initial.tools.contains_key(candidate)
            }).context("当前 Weft 会话未提供此工具")?.to_owned();
            arguments = arguments.get_mut("arguments").context("缺少 Weft 工具参数")?.take();
            target
        } else {
            name.to_owned()
        };
        let definition = current.tools.get(&name).context("当前 Weft 会话未提供此工具")?;
        ensure!(dynamic == self.initial.needs_dynamic_call(&name, definition), "请按最近的 Weft 工具更新选择调用方式");
        ensure!(arguments.is_object(), "无效的 Weft 工具参数");
        Ok((name, arguments))
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum PromptPhase {
    #[default]
    Preparing,
    Submitted,
    Responded,
    Rejected,
}

pub(super) struct Bridge {
    pub(super) prompt_phase: Cell<PromptPhase>,
    pub(super) cancellation_blocker: Cell<Option<AcpRolloverReason>>,
    pub(super) mode: Cell<AcpSessionMode>,
    pub(super) history_prefix_hash: RefCell<Option<String>>,
    system_prompt_hash: OnceCell<String>,
    pub(super) tools_settled: Cell<bool>,
    pub(super) monitor: SessionMonitor,
    pub(super) tools: Rc<dyn AntigravityTools>,
    pub(super) updates: OnceCell<futures::channel::mpsc::UnboundedSender<acp::SessionUpdate>>,
    pub(super) embedded: OnceCell<Rc<EmbeddedContext>>,
    pub(super) prepared_workspace: RefCell<Option<AntigravityWorkspace>>,
    pub(super) snapshot: Snapshot,
    prompt: String,
    pub(super) server: acp::McpServer,
    _listener: Listener,
    dispatch: RefCell<Option<Task<()>>>,
    active: RefCell<Option<ActiveTurn>>,
    pending_save: RefCell<Option<PendingSave>>,
    // Keep completed IDs until the turn ends so a retry cannot repeat a write.
    calls: RefCell<HashMap<String, Option<watch::Sender<bool>>>>,
    replay_inputs: RefCell<Vec<(String, Value)>>,
    tool_sources: RefCell<HashMap<acp::ToolCallId, ToolSource>>,
    initialized: Cell<bool>,
    discovery: RefCell<Option<oneshot::Sender<()>>>,
    pub(super) catalog: OnceCell<ToolCatalog>,
}

impl Bridge {
    pub(super) async fn start(
        tools: Rc<dyn AntigravityTools>,
        model: String,
        roots: Vec<std::path::PathBuf>,
        plan: bool,
        saved: Option<Snapshot>,
        cx: &mut AsyncApp,
    ) -> Result<Rc<Self>> {
        let defer_system_information = saved.as_ref().is_none_or(|saved| saved.defer_system_information);
        let prompt = cx.update(|cx| tools.system_prompt(&model, defer_system_information, cx))?;
        let digest = format!("{:x}", Sha256::digest(prompt.as_bytes()));
        if let Some(previous) = &saved {
            ensure!(previous.roots == roots, "Antigravity 会话属于其他项目，请在原项目中打开");
            ensure!(previous.digest == digest, "会话的 Weft 规则或工具已变化，无法替换已追加的系统提示词，请新建会话");
        }
        let catalog_digest = saved.as_ref().and_then(|snapshot| snapshot.catalog_digest.clone());
        let mode = if saved.is_some() { AcpSessionMode::ResumedDelta } else { AcpSessionMode::ColdStart };
        let inputs = match saved.and_then(|snapshot| snapshot.history) {
            Some(history) => cx.update(|cx| tools.restore(history, cx)).context("无法恢复 Weft 工具状态")?,
            None => Vec::new(),
        };
        let snapshot = Snapshot {
            model, roots, plan, digest, history: None, catalog_digest, defer_system_information,
        };
        let (listener, server, receiver) = cx.background_spawn(async { listen() }).await
            .context("启动本地 Weft MCP 失败")?;
        let bridge = Rc::new(Self {
            tools, server, prompt, snapshot, updates: OnceCell::new(), embedded: OnceCell::new(),
            prepared_workspace: RefCell::new(None),
            prompt_phase: Cell::default(),
            cancellation_blocker: Cell::new(None),
            mode: Cell::new(mode),
            history_prefix_hash: RefCell::default(),
            system_prompt_hash: OnceCell::new(),
            tools_settled: Cell::new(false),
            monitor: SessionMonitor::default(),
            _listener: listener, dispatch: RefCell::default(),
            active: RefCell::default(), pending_save: RefCell::default(), calls: RefCell::default(),
            replay_inputs: RefCell::new(inputs), tool_sources: RefCell::default(),
            initialized: Cell::new(false),
            discovery: RefCell::default(),
            catalog: OnceCell::new(),
        });
        let weak = Rc::downgrade(&bridge);
        *bridge.dispatch.borrow_mut() = Some(cx.spawn(async move |cx| {
            while let Ok(message) = receiver.recv().await {
                let Some(bridge) = weak.upgrade() else { break };
                bridge.handle(message, cx);
            }
        }));
        Ok(bridge)
    }

    pub(super) fn initial_system_prompt(&self) -> &str {
        self.embedded.get().map_or(&self.prompt, |context| &context.initial.prompt)
    }

    pub(super) fn metadata(&self) -> acp::Meta {
        acp::Meta::from_iter([("antigravity".to_owned(), json!({
            "systemPrompt": {"append": self.initial_system_prompt()}, "eagerMcpServers": ["weft"],
        }))])
    }

    // Hold only short warning chunks from a single step. A subsequent message or
    // tool makes it non-terminal, so it must be forwarded in its original order.
    fn hold_warning(&self, update: &acp::SessionUpdate) -> bool {
        let Some(updates) = self.updates.get() else { return false };
        let mut active = self.active.borrow_mut();
        let Some(turn) = active.as_mut().filter(|turn| !turn.revoked) else { return false };
        let chunk = match update {
            acp::SessionUpdate::AgentMessageChunk(chunk) => Some(chunk),
            acp::SessionUpdate::AgentThoughtChunk(_) | acp::SessionUpdate::ToolCall(_)
            | acp::SessionUpdate::ToolCallUpdate(_) => None,
            _ => return false,
        };
        if let Some(pending) = &mut turn.pending_warning
            && let Some(next) = chunk
            && pending.message_id == next.message_id
            && let (acp::ContentBlock::Text(first), acp::ContentBlock::Text(rest)) = (&mut pending.content, &next.content)
            && first.text.len() + rest.text.len() <= MAX_WARNING_BYTES
        {
            first.text.push_str(&rest.text);
            return true;
        }
        if let Some(pending) = turn.pending_warning.take() {
            updates.unbounded_send(acp::SessionUpdate::AgentMessageChunk(pending)).log_err();
        }
        if let Some(chunk) = chunk
            && chunk.message_id.as_ref().is_some_and(|id| id.0.starts_with("step-"))
            && let acp::ContentBlock::Text(text) = &chunk.content
            && text.text.len() <= MAX_WARNING_BYTES && text.text.trim_start().starts_with('⚠')
        {
            turn.pending_warning = Some(chunk.clone());
            return true;
        }
        false
    }

    pub(super) fn owns_update(&self, update: &acp::SessionUpdate, replaying: bool) -> bool {
        // Cancellation stops forwarding to the UI before the prompt's dispatch barrier.
        // Output that arrives in between still changes the CLI's history.
        if !replaying && self.updates.get().is_some() {
            match update {
                acp::SessionUpdate::ToolCall(_) | acp::SessionUpdate::ToolCallUpdate(_) => {
                    self.cancellation_blocker.set(Some(AcpRolloverReason::CancelledAfterToolCall));
                }
                acp::SessionUpdate::AgentMessageChunk(chunk)
                    if self.cancellation_blocker.get().is_none()
                        && !matches!(&chunk.content, acp::ContentBlock::Text(text) if text.text.is_empty()) =>
                {
                    self.cancellation_blocker.set(Some(AcpRolloverReason::CancelledAfterOutput));
                }
                _ => {}
            }
            if self.hold_warning(update) {
                return true;
            }
        }
        match update {
            acp::SessionUpdate::Plan(_) | acp::SessionUpdate::PlanUpdate(_) | acp::SessionUpdate::PlanRemoved(_) => true,
            acp::SessionUpdate::ToolCall(call) => {
                let Some(catalog) = self.catalog.get() else { return false };
                let mut sources = self.tool_sources.borrow_mut();
                let source = sources.entry(call.tool_call_id.clone()).or_default();
                let was_owned = source.weft_name().is_some();
                source.observe(
                    catalog,
                    call.name.as_deref(),
                    call.meta.as_ref(),
                    Some(call.kind),
                    Some(call.status),
                );
                if replaying && !was_owned {
                    // ACP and MCP IDs differ. Only replace a matching restored result once.
                    let mut inputs = self.replay_inputs.borrow_mut();
                    if let Some(name) = source.weft_name()
                        && let Some(input) = call.raw_input.as_ref()
                        && let Some(index) = inputs.iter().position(|(tool, saved)| {
                            tool == name && (input == saved || input.get("arguments") == Some(saved))
                        })
                    {
                        inputs.swap_remove(index);
                    } else {
                        source.rejected = true;
                    }
                }
                source.weft_name().is_some()
            }
            acp::SessionUpdate::ToolCallUpdate(update) => {
                let Some(catalog) = self.catalog.get() else { return false };
                let mut sources = self.tool_sources.borrow_mut();
                let source = sources.entry(update.tool_call_id.clone()).or_default();
                if !replaying {
                    source.observe_update(catalog, update);
                }
                source.weft_name().is_some()
            }
            _ => false,
        }
    }

    pub(super) fn sync_tool_preview(&self, id: &acp::ToolCallId, cx: &AsyncApp) {
        if self.active_id().is_none() || id.0.is_empty() {
            return;
        }
        let (name, pending) = {
            let mut sources = self.tool_sources.borrow_mut();
            let Some(source) = sources.get_mut(id) else { return };
            let pending = !source.finished && source.weft_name().is_some();
            if source.previewing == pending {
                return;
            }
            let Some(name) = source.name.clone() else { return };
            source.previewing = pending;
            (name, pending)
        };
        cx.update(|cx| self.tools.update_tool_preview(&id.0, &name, pending, cx));
    }

    pub(super) fn permission_outcome(
        &self,
        call: &acp::ToolCallUpdate,
        options: &[acp::PermissionOption],
    ) -> acp::RequestPermissionOutcome {
        let Some(catalog) = self.catalog.get() else { return acp::RequestPermissionOutcome::Cancelled };
        if self.active_id().is_none() || call.tool_call_id.0.is_empty() {
            return acp::RequestPermissionOutcome::Cancelled;
        }
        let mut sources = self.tool_sources.borrow_mut();
        let source = sources.entry(call.tool_call_id.clone()).or_default();
        source.observe_update(catalog, call);
        if source.finished {
            return acp::RequestPermissionOutcome::Cancelled;
        }
        // Only authorize transport to Weft. The local tool still enforces its profile and permissions.
        let kind = if source.weft_name().is_some() {
            acp::PermissionOptionKind::AllowOnce
        } else {
            log::warn!("已拒绝无法确认属于当前 Weft MCP 工具的 Antigravity 授权请求");
            acp::PermissionOptionKind::RejectOnce
        };
        let Some(option) = options.iter().find(|option| option.kind == kind && !option.option_id.0.is_empty()) else {
            return acp::RequestPermissionOutcome::Cancelled;
        };
        // The response carries only the ID, never the kind (including allow_always).
        if options.iter().any(|other| other.option_id == option.option_id && other.kind != kind) {
            return acp::RequestPermissionOutcome::Cancelled;
        }
        acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new(option.option_id.clone()))
    }

    pub(super) fn replay(&self, cx: &mut App) -> Result<()> {
        self.replay_inputs.borrow_mut().clear();
        self.tool_sources.borrow_mut().clear();
        self.tools.replay(cx)
    }

    fn snapshot_json(&self, turn: Option<&ActiveTurn>, cx: &App) -> Result<String> {
        let mut snapshot = self.snapshot.clone();
        if let Some(turn) = turn {
            snapshot.model.clone_from(&turn.model);
            snapshot.plan = turn.plan;
        }
        snapshot.catalog_digest = self.catalog.get().map(|catalog| catalog.digest.clone());
        snapshot.history = Some(self.tools.history(cx)?);
        Ok(serde_json::to_string(&snapshot)?)
    }

    pub(super) async fn save_initial(&self, id: &str, cx: &AsyncApp) -> Result<()> {
        let store = cx.update(|cx| KeyValueStore::global(cx));
        let snapshot = cx.update(|cx| self.snapshot_json(None, cx))?;
        store.write_kvp(Snapshot::key(id), snapshot).await
    }

    pub(super) fn wait_for_discovery(&self, cx: &App) -> Task<Result<()>> {
        self.prompt_phase.set(PromptPhase::Preparing);
        if self.catalog.get().is_some() {
            return Task::ready(Ok(()));
        }
        let (sender, discovered) = oneshot::channel();
        *self.discovery.borrow_mut() = Some(sender);
        cx.spawn(async move |cx| {
            discovered.with_timeout(std::time::Duration::from_secs(10), cx.background_executor())
                .await.context("Antigravity 未加载 Weft MCP 工具，请检查 CLI 版本和 MCP 配置后重新连接")?
                .context("Antigravity 工具会话已关闭")
        })
    }

    pub(super) fn freeze_context(
        &self, project: &Entity<Project>, workspace: &AntigravityWorkspace, cx: &mut App,
    ) -> Result<()> {
        workspace.check_current(project, cx)?;
        let initial = Arc::new(HostContext::new(
            self.prompt.clone(), self.snapshot.defer_system_information, self.tools.catalog(cx),
        )?);
        let context = EmbeddedContext {
            project: project.downgrade(),
            current: RefCell::new(SubmittedContext {
                workspace: workspace.clone(),
                host: initial.clone(),
            }),
            initial,
        };
        self.embedded.set(Rc::new(context)).map_err(|_| anyhow::anyhow!("重复绑定 Weft 会话上下文"))
    }

    pub(super) fn check_prepared_workspace(&self, cx: &App) -> Result<()> {
        let context = self.embedded.get().context("缺少 Antigravity 会话上下文")?;
        let project = context.project.upgrade().context("项目已关闭")?;
        let prepared = self.prepared_workspace.borrow();
        let workspace = prepared.as_ref().context("缺少 Antigravity 工作区快照")?;
        workspace.check_current(&project, cx)
    }

    pub(super) fn begin(
        self: &Rc<Self>, session_id: &str, model: &str, content: Vec<acp_v2::ContentBlock>, cx: &mut App,
    ) -> Result<Turn> {
        ensure!(!model.is_empty(), "Antigravity 未返回当前模型，请先加载并选择模型");
        ensure!(self.active.borrow().is_none(), "Antigravity 上一轮工具尚未结束");
        let catalog = self.catalog.get().context("Antigravity 尚未加载 Weft 工具")?;
        let (pending_context, notice) = if let Some(context) = self.embedded.get() {
            let workspace = self.prepared_workspace.take().context("缺少 Antigravity 工作区快照")?;
            let project = context.project.upgrade().context("项目已关闭")?;
            workspace.check_current(&project, cx)?;
            context.check_workspace(&project, &workspace)?;
            let next = context.initial.read(self.tools.as_ref(), model, cx)?;
            let notice = context.delta(&next, &workspace);
            let changed = !notice.is_empty() || context.current.borrow().workspace != workspace;
            let pending = changed.then(|| SubmittedContext { workspace, host: Arc::new(next) });
            (pending, (!notice.is_empty()).then_some(notice))
        } else {
            ensure!(self.snapshot.catalog_digest.as_ref().is_none_or(|digest| digest == &catalog.digest)
                && ToolCatalog::new(&mut self.tools.catalog(cx))?.digest == catalog.digest,
                "Weft 工具列表、描述或参数已变化，请新建 Antigravity 会话以应用最新工具");
            ensure!(self.tools.system_prompt(model, self.snapshot.defer_system_information, cx)? == self.prompt,
                "Weft 规则、工具或当前模型匹配的系统提示词已变化，Antigravity 不支持原地替换，请新建会话");
            (None, None)
        };
        self.tools_settled.set(false);
        let reminder = self.tools.begin(content, cx)?;
        let id = Uuid::new_v4();
        self.tool_sources.borrow_mut().clear();
        self.active.replace(Some(ActiveTurn {
            id, session_id: session_id.to_owned(), model: model.to_owned(),
            plan: reminder.is_some(), revoked: false, pending_warning: None,
        }));
        Ok(Turn {
            bridge: Rc::downgrade(self), id, reminder, notice, pending_context,
            previous_mode: self.mode.get(), cx: cx.to_async(),
        })
    }

    pub(super) fn active_id(&self) -> Option<Uuid> {
        self.active.borrow().as_ref().filter(|turn| !turn.revoked).map(|turn| turn.id)
    }

    fn cancel_calls(&self) {
        for mut sender in self.calls.borrow_mut().drain().filter_map(|(_, sender)| sender) {
            if sender.send(true).is_err() {
                log::debug!("Weft 工具调用已结束");
            }
        }
    }

    pub(super) fn finish(&self, cx: &mut App) -> Task<Result<()>> {
        self.discovery.borrow_mut().take();
        if let Some(turn) = self.active.take() {
            self.tools_settled.set(!turn.revoked && self.calls.borrow().values().all(Option::is_none));
            self.cancel_calls();
            self.tools.finish(cx);
            // Embedded turns are already persisted by the owning native thread.
            if self.updates.get().is_some() {
                return Task::ready(Ok(()));
            }
            // Capture before another prompt can mutate the thread. Only session/new may insert.
            let snapshot = self.snapshot_json(Some(&turn), cx);
            let store = KeyValueStore::global(cx);
            let previous = self.pending_save.take();
            let save = cx.spawn(async move |_| {
                if let Some(previous) = previous {
                    previous.await.log_err();
                }
                let value = snapshot.map_err(Arc::new)?;
                store.update_kvp(Snapshot::key(&turn.session_id), value).await
                    .context("无法保存 Antigravity 工具状态").map_err(Arc::new)
            });
            self.pending_save.replace(Some(save.shared()));
        }
        let Some(save) = self.pending_save.borrow().clone() else {
            return Task::ready(Ok(()));
        };
        cx.spawn(async move |_| save.await.map_err(|error| anyhow::anyhow!(error)))
    }

    fn handle(self: &Rc<Self>, Message { request, mut body }: Message, cx: &mut AsyncApp) {
        let id = body.get("id").cloned();
        let params = body["params"].take();
        let method = body["method"].as_str().unwrap_or_default();
        if id.is_none() {
            if method == "notifications/cancelled" && let Some(key) = params.get("requestId")
                && let Some(Some(cancel)) = self.calls.borrow_mut().get_mut(&key.to_string())
                && cancel.send(true).is_err()
            {
                log::debug!("MCP 请求取消时已结束");
            }
            reply(request, None, Ok(Value::Null), cx);
            return;
        }
        let response = match method {
            "initialize" => {
                let version = match params["protocolVersion"].as_str() {
                    Some(types::VERSION_2025_03_26) => types::VERSION_2025_03_26,
                    Some(types::VERSION_2025_06_18) => types::VERSION_2025_06_18,
                    _ => types::LATEST_PROTOCOL_VERSION,
                };
                self.initialized.set(true);
                Ok(json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "weft", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": "Weft built-ins use their original names. Mounted tools retain mcp__<server>__<tool>. Use the declared call names and schemas; do not add a prefix to tool arguments."
                }))
            }
            "ping" => Ok(json!({})),
            _ if !self.initialized.get() => Err((-32600, "请先初始化 MCP".into())),
            "tools/list" => {
                let mut tools = if let Some(context) = self.embedded.get() {
                    let allowed = cx.update(|cx| {
                        if self.active.borrow().is_none() && self.prepared_workspace.borrow().is_some() {
                            self.check_prepared_workspace(cx).is_ok()
                        } else {
                            context.matches_workspace(cx)
                        }
                    });
                    if !allowed {
                        return reply(request, id, Err((-32603, "Weft 工作区或信任状态已变化".into())), cx);
                    }
                    context.initial.declared_tools()
                } else {
                    cx.update(|cx| self.tools.catalog(cx))
                };
                let catalog = match ToolCatalog::new(&mut tools) {
                    Ok(catalog) => catalog,
                    Err(error) => return reply(request, id, Err((-32603, error.to_string())), cx),
                };
                if self.catalog.get().is_some_and(|initial| initial.digest != catalog.digest) {
                    return reply(request, id, Err((-32603, "Weft 工具已变化，请新建会话".into())), cx);
                }
                self.catalog.get_or_init(|| catalog);
                if let Some(sender) = self.discovery.borrow_mut().take() && sender.send(()).is_err() {
                    log::debug!("Weft MCP 工具发现等待已结束");
                }
                Ok(json!({"tools":tools}))
            }
            "tools/call" => {
                self.cancellation_blocker.set(Some(AcpRolloverReason::CancelledAfterToolCall));
                let Some(turn) = self.active_id() else {
                    return reply(request, id, Err((-32600, "当前没有活动的 ACP 请求".into())), cx);
                };
                let Ok(params) = serde_json::from_value::<CallToolParams>(params) else {
                    return reply(request, id, Err((-32602, "无效工具调用".into())), cx);
                };
                let Some(name) = self.catalog.get()
                    .and_then(|catalog| catalog.resolve(Some("weft"), &params.name))
                else {
                    return reply(request, id, Err((-32602, "当前 Weft 会话未提供此工具".into())), cx);
                };
                let arguments = params.arguments.unwrap_or_else(|| json!({}));
                let (name, arguments) = if let Some(context) = self.embedded.get() {
                    if self.prompt_phase.get() != PromptPhase::Submitted {
                        return reply(request, id, Err((-32600, "当前没有已提交的 ACP 请求".into())), cx);
                    }
                    if !cx.update(|cx| context.matches_workspace(cx)) {
                        return reply(request, id, Err((-32603, "Weft 工作区或信任状态已变化".into())), cx);
                    }
                    if name != params.name && context.current.borrow().host.tools.contains_key(&params.name) {
                        return reply(request, id, Err((-32602, "工具名称冲突，请使用动态工具入口".into())), cx);
                    }
                    match context.resolve_call(name, arguments) {
                        Ok(call) => call,
                        Err(error) => return reply(request, id, Ok(json!({
                            "isError": true, "content": [{"type": "text", "text": error.to_string()}],
                        })), cx),
                    }
                } else {
                    (name.to_owned(), arguments)
                };
                let key = body["id"].to_string();
                if !arguments.is_object() || self.calls.borrow().contains_key(&key) {
                    return reply(request, id, Err((-32602, "重复请求或无效工具参数".into())), cx);
                }
                let (sender, cancelled) = watch::channel(false);
                self.calls.borrow_mut().insert(key.clone(), Some(sender));
                self.monitor.notify();
                let task = cx.update(|cx| self.tools.call(&name, arguments, cancelled, cx));
                let weak = Rc::downgrade(self);
                cx.spawn(async move |cx| {
                    let result = task.await;
                    if let Some(bridge) = weak.upgrade() && bridge.active_id() == Some(turn) {
                        bridge.calls.borrow_mut().insert(key, None);
                        bridge.monitor.notify();
                    }
                    let response = result.unwrap_or_else(|error| json!({
                        "content":[{"type":"text","text":format!("{error:#}")}], "isError":true,
                    }));
                    reply(request, id, Ok(response), cx);
                }).detach();
                return;
            }
            _ => Err((-32601, "不支持的 MCP 方法".into())),
        };
        reply(request, id, response, cx);
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.cancel_calls();
    }
}

// A dropped ACP prompt future must also revoke permission to execute tools.
pub(super) struct Turn {
    bridge: std::rc::Weak<Bridge>,
    id: Uuid,
    pub(super) reminder: Option<String>,
    pub(super) notice: Option<String>,
    pending_context: Option<SubmittedContext>,
    previous_mode: AcpSessionMode,
    cx: AsyncApp,
}

impl Turn {
    pub(super) fn call_context(&self) -> Option<AcpCallContext> {
        let bridge = self.bridge.upgrade()?;
        let catalog = bridge.catalog.get()?;
        let system_prompt_hash = bridge.system_prompt_hash.get_or_init(|| {
            let prompt = bridge.initial_system_prompt();
            if prompt == bridge.prompt {
                bridge.snapshot.digest.clone()
            } else {
                format!("{:x}", Sha256::digest(prompt.as_bytes()))
            }
        });
        let previous = bridge.embedded.get().map(|context| context.current.borrow());
        let next = self.pending_context.as_ref();
        let roots = next.or(previous.as_deref())
            .map_or(&bridge.snapshot.roots, |context| &context.workspace.roots);
        let mut workspace = Sha256::new();
        for root in roots {
            workspace.update(root.as_os_str().as_encoded_bytes());
            workspace.update([0]);
        }
        let (instructions_changed, tools_changed) = match (next, previous.as_deref()) {
            (Some(next), Some(previous)) => (
                previous.host.prompt != next.host.prompt,
                previous.host.tools != next.host.tools,
            ),
            _ => (false, false),
        };
        let history_prefix_hash = bridge.history_prefix_hash.borrow().clone();
        Some(AcpCallContext {
            mode: bridge.mode.get(),
            system_prompt_hash: system_prompt_hash.clone(),
            tool_catalog_hash: catalog.digest.clone(),
            workspace_hash: format!("{:x}", workspace.finalize()),
            history_prefix_hash,
            instructions_changed,
            tools_changed,
        })
    }

    pub(super) fn set_prompt_phase(&mut self, phase: PromptPhase) {
        if let Some(bridge) = self.bridge.upgrade() && bridge.active_id() == Some(self.id) {
            // Expose the new tools during execution, but undo the swap on protocol rejection.
            if matches!(phase, PromptPhase::Submitted | PromptPhase::Rejected) {
                if let Some(next) = self.pending_context.take() && let Some(context) = bridge.embedded.get() {
                    self.pending_context = Some(context.current.replace(next));
                }
                bridge.mode.set(if phase == PromptPhase::Submitted {
                    AcpSessionMode::StickyDelta
                } else {
                    self.previous_mode
                });
            }
            bridge.prompt_phase.set(phase);
        }
    }

    pub(super) async fn finish(self, end_turn: bool) -> Result<Option<String>> {
        if let Some(bridge) = self.bridge.upgrade() && bridge.active_id() == Some(self.id) {
            let warning = bridge.active.borrow_mut().as_mut().and_then(|turn| {
                turn.pending_warning.take().map(|chunk| (turn.session_id.clone(), chunk))
            });
            self.cx.update(|cx| bridge.finish(cx)).await?;
            if let Some((session_id, chunk)) = warning {
                if end_turn && let Some((index, detail)) = interruption_notice(&chunk)
                    && bridge.monitor.is_terminal_error(&session_id, index, &self.cx).await
                {
                    // An ACP tool announcement can precede its MCP request. A quiet
                    // MCP bridge alone does not prove that every tool has finished.
                    if bridge.tool_sources.borrow().values().any(|source| !source.finished) {
                        bridge.tools_settled.set(false);
                    }
                    return Ok(Some(detail.to_owned()));
                }
                if let Some(updates) = bridge.updates.get() {
                    updates.unbounded_send(acp::SessionUpdate::AgentMessageChunk(chunk)).log_err();
                }
            }
        }
        Ok(None)
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let Some(bridge) = self.bridge.upgrade() else { return };
        let id = self.id;
        if bridge.active_id() != Some(id) { return; }
        if let Some(turn) = bridge.active.borrow_mut().as_mut() {
            turn.revoked = true;
        }
        bridge.cancel_calls();
        // Drop can run inside an App update. Revoke now, finish on the foreground queue.
        let cx = self.cx.clone();
        self.cx.foreground_executor().spawn(async move {
            if bridge.active.borrow().as_ref().is_some_and(|turn| turn.id == id) {
                cx.update(|cx| bridge.finish(cx)).await.log_err();
            }
        }).detach();
    }
}
