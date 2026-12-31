use super::*;
use crate::tools::{
    MAX_READ_BYTES,
    goal_reads::{Access, AccessKind, Root, SearchBudget, is_workspace_trusted},
    merge_ranges,
};
use sha2::Digest as _;
use parking_lot::Mutex;
use project::{ProjectPath, WorktreeId};
use std::collections::VecDeque;
use std::fmt;
use serde_json::{Value, json};

const MAX_REVIEW_REQUESTS: usize = 8;
const MAX_FORMAT_RETRIES: usize = 2;

#[derive(Debug)]
pub(crate) struct StaleSnapshotError(pub(crate) String);

impl fmt::Display for StaleSnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StaleSnapshotError {}

fn stale_error(message: impl Into<String>) -> anyhow::Error {
    StaleSnapshotError(message.into()).into()
}

#[derive(Default)]
pub(super) struct Index {
    start: Option<usize>,
    scanned: usize,
    reviewed: usize,
    reviewed_change: u64,
    cancel: Option<oneshot::Sender<()>>,
    owners: Vec<(usize, ClientUserMessageId)>,
    sources: Vec<Source>,
    instructions: Vec<usize>,
    recent_checks: VecDeque<usize>,
    receipts: HashMap<(usize, ClientUserMessageId, LanguageModelToolUseId), Arc<Mutex<Receipt>>>,
    clock: Arc<Mutex<Clock>>,
    subscription: Option<gpui::Subscription>,
}

struct Source {
    message: usize,
    kind: SourceKind,
}

enum SourceKind {
    Instruction(usize),
    Answer(usize),
    Tool(ToolSource),
}

#[derive(Clone)]
struct ToolSource {
    id: LanguageModelToolUseId,
    name: Arc<str>,
    failed: bool,
    path: Option<String>,
    changes: Option<(u64, u64)>,
    complete_lines: Option<(usize, usize)>,
    receipt: Option<Arc<Mutex<Receipt>>>,
    nested: bool,
}

pub(super) fn tool_path<'a>(name: &str, input: &'a Value) -> Option<&'a str> {
    let path = if name == RenameTool::NAME { input.get("symbol")?.get("file_path")? } else { input.get("path")? };
    path.as_str().filter(|path| !path.is_empty())
}

impl ToolSource {
    fn new(call: &LanguageModelToolUse, result: &LanguageModelToolResult, receipt: Option<Arc<Mutex<Receipt>>>) -> Self {
        let input = match &call.input {
            language_model::LanguageModelToolUseInput::Json(input) => Some(input),
            _ => None,
        };
        let path = input.and_then(|input| tool_path(&call.name, input));
        let edit = matches!(call.name.as_ref(), EditFileTool::NAME | WriteFileTool::NAME);
        let changes = result.output.as_ref().and_then(|output| {
            if !edit || !output.get("has_changes")?.as_bool()? { return None; }
            Some((output.get("lines_added")?.as_u64()?, output.get("lines_removed")?.as_u64()?))
        });
        let path = if edit {
            result.output.as_ref().and_then(|output| output.get("input_path"))
                .and_then(Value::as_str).or(path)
        } else {
            path
        };
        Self {
            id: call.id.clone(),
            name: call.name.clone(),
            failed: result.is_error,
            path: path.map(|path| path.replace('\\', "/")),
            changes,
            complete_lines: match result.content.as_slice() {
                [LanguageModelToolResultContent::Text(text)] if call.name.as_ref() == ReadFileTool::NAME => {
                    crate::tools::complete_review_range(text)
                }
                _ => None,
            },
            receipt,
            nested: false,
        }
    }
}

// Only collapse separators outside shell syntax. The same key controls both display and supersession.
fn command_key(command: &str) -> Arc<str> {
    let command = command.trim();
    if command.bytes().all(|byte| byte.is_ascii_alphanumeric() || b" \t-_./:".contains(&byte)) {
        command.split_ascii_whitespace().collect::<Vec<_>>().join(" ").into()
    } else {
        command.into()
    }
}

fn split_shell_segments(command: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut start = 0;
    let bytes = command.as_bytes();
    let mut index = 0;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if escaped {
            escaped = false;
            index += 1;
            continue;
        }
        if byte == b'\\' && quote != Some(b'\'') {
            escaped = true;
            index += 1;
            continue;
        }
        if let Some(active) = quote {
            if byte == active {
                quote = None;
            }
            index += 1;
            continue;
        }
        if byte == b'"' || byte == b'\'' {
            quote = Some(byte);
            index += 1;
            continue;
        }
        if byte == b';' {
            segments.push(&command[start..index]);
            start = index + 1;
            index += 1;
            continue;
        }
        if byte == b'&' && bytes.get(index + 1) == Some(&b'&') {
            segments.push(&command[start..index]);
            start = index + 2;
            index += 2;
            continue;
        }
        index += 1;
    }
    if start <= command.len() {
        segments.push(&command[start..]);
    }
    segments
}

fn tokenize_shell_segment(segment: &str) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut in_token = false;
    for ch in segment.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            in_token = true;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            escaped = true;
            in_token = true;
            continue;
        }
        if let Some(active) = quote {
            if ch == active {
                quote = None;
            } else {
                current.push(ch);
            }
            in_token = true;
            continue;
        }
        match ch {
            '"' | '\'' => {
                quote = Some(ch);
                in_token = true;
            }
            c if c.is_ascii_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            _ => {
                current.push(ch);
                in_token = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if in_token {
        tokens.push(current);
    }
    Some(tokens)
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        && !name.as_bytes()[0].is_ascii_digit()
}

fn is_sensitive_arg(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    lower.starts_with("--token")
        || lower.starts_with("--password")
        || lower.starts_with("--secret")
        || lower.starts_with("--api-key")
}

fn is_noop_flag(token: &str) -> bool {
    matches!(
        token,
        "--help" | "-h" | "--version" | "-V" | "--list" | "--dry-run" | "--no-run"
    )
}

fn is_verification_task(task: &str) -> bool {
    let base = task.split(':').next().unwrap_or(task);
    matches!(
        base,
        "test"
            | "tests"
            | "pytest"
            | "unittest"
            | "jest"
            | "vitest"
            | "playwright"
            | "check"
            | "clippy"
            | "lint"
            | "typecheck"
            | "build"
            | "compile"
            | "verify"
            | "validate"
            | "bench"
            | "benchmark"
            | "fmt"
            | "format"
            | "e2e"
            | "integration"
    )
}

// Identify known verification commands (including env prefixes, quoted args, and && chains)
// while rejecting no-op flags or commands carrying explicit secret flags.
fn command_scope(command: &str) -> Option<String> {
    if command.len() > 1024 || command.contains(['\n', '\r', '\0']) {
        return None;
    }
    let mut matched: Option<String> = None;
    for segment in split_shell_segments(command) {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }
        let tokens = tokenize_shell_segment(segment)?;
        if tokens.iter().any(|token| is_sensitive_arg(token)) {
            return None;
        }
        let mut cursor = 0;
        while cursor < tokens.len() && is_env_assignment(&tokens[cursor]) {
            cursor += 1;
        }
        while let Some(head) = tokens.get(cursor).map(String::as_str) {
            match head {
                "env" | "time" => cursor += 1,
                "timeout" => cursor += 2,
                _ => break,
            }
        }
        let rest = tokens.get(cursor..)?;
        let runner = rest.first()?.as_str();
        if matches!(runner, "cd" | "set" | "export" | "pushd" | "popd" | "mkdir" | "true") {
            continue;
        }
        if rest.iter().skip(1).any(|word| is_noop_flag(word)) {
            continue;
        }
        let runner_name = Path::new(runner)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(runner);
        let scope = match runner_name {
            "pytest" | "jest" | "vitest" | "playwright" | "ctest" | "eslint" | "ruff" | "mypy"
            | "tsc" | "rustc" | "clippy" => Some(runner_name.to_owned()),
            "python" | "python3" => match rest.get(1).map(String::as_str) {
                Some("-m") => match rest.get(2).map(String::as_str) {
                    Some(task @ ("pytest" | "unittest" | "mypy" | "ruff")) => {
                        Some(format!("python:{task}"))
                    }
                    _ => None,
                },
                _ => None,
            },
            "uv" => match rest.get(1).map(String::as_str) {
                Some("run") => rest.get(2).and_then(|tool| {
                    is_verification_task(tool).then(|| format!("uv:{tool}"))
                }),
                Some(task) if is_verification_task(task) => Some(format!("uv:{task}")),
                _ => None,
            },
            "npm" | "yarn" | "pnpm" | "bun" | "mise" | "turbo" | "nx" => {
                let task = match rest.get(1).map(String::as_str) {
                    Some("run") => rest.get(2).map(String::as_str),
                    other => other,
                };
                task.filter(|task| is_verification_task(task))
                    .map(|task| format!("{runner_name}:{task}"))
            }
            "cargo" | "go" | "make" | "just" | "bazel" | "cmake" | "dotnet" | "mvn"
            | "gradle" | "gradlew" | "deno" => rest
                .get(1)
                .map(String::as_str)
                .filter(|task| is_verification_task(task))
                .map(|task| format!("{runner_name}:{task}")),
            _ if runner.starts_with("./script/")
                || runner.starts_with("./scripts/")
                || runner.starts_with("script/")
                || runner.starts_with("scripts/") =>
            {
                let stem = Path::new(runner)
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .unwrap_or(runner_name);
                is_verification_task(stem).then(|| runner.to_owned())
            }
            _ => None,
        };
        if let Some(found) = scope {
            matched = Some(found);
        }
    }
    matched
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Proof {
    Execution,
    Change,
    File,
    Deliverable,
    Operation,
}

struct Description {
    data: Value,
    proof: Option<Proof>,
    page_proof: Option<Proof>,
    progress: Option<String>,
}

fn is_builtin_read_or_search_tool(name: &str) -> bool {
    matches!(
        name,
        ReadFileTool::NAME
            | EditFileTool::NAME
            | WriteFileTool::NAME
            | DeletePathTool::NAME
            | RenameTool::NAME
            | TerminalTool::NAME
            | DiagnosticsTool::NAME
            | GrepTool::NAME
            | FindPathTool::NAME
            | ListDirectoryTool::NAME
            | FindReferencesTool::NAME
            | GoToDefinitionTool::NAME
            | CodeModeTool::NAME
    )
}

impl Source {
    fn has_retained_text(&self, thread: &Thread) -> bool {
        let Some(Message::Agent(agent)) = thread.messages.get(self.message).map(AsRef::as_ref) else {
            return false;
        };
        match &self.kind {
            SourceKind::Answer(index) => matches!(
                agent.content.get(*index),
                Some(AgentMessageContent::Text(text)) if !text.trim().is_empty()
            ),
            SourceKind::Tool(tool) => agent.tool_results.get(&tool.id).is_some_and(|result| {
                result
                    .content
                    .iter()
                    .filter_map(LanguageModelToolResultContent::to_str)
                    .any(|text| !text.trim().is_empty())
            }),
            SourceKind::Instruction(_) => false,
        }
    }

    fn page(&self, thread: &Thread, page: usize) -> Result<(String, bool, Option<String>)> {
        let message = thread.messages.get(self.message).context("证据消息已移除")?;
        let Message::Agent(agent) = message.as_ref() else { anyhow::bail!("证据来源已变化") };
        let mut parts = Vec::new();
        match &self.kind {
            SourceKind::Answer(index) => {
                let Some(AgentMessageContent::Text(text)) = agent.content.get(*index) else {
                    anyhow::bail!("交付正文已移除");
                };
                parts.push(text.as_str());
            }
            SourceKind::Tool(tool) => {
                let result = agent.tool_results.get(&tool.id).context("工具记录已移除")?;
                if tool.changes.is_some() {
                    let snippets = result.output.as_ref().and_then(|output| output.get("snippets"))
                        .and_then(Value::as_array).context("未保存变更片段")?;
                    for snippet in snippets {
                        parts.push("\n--- before (snippet)\n");
                        parts.push(snippet.get("old_text").and_then(Value::as_str).context("缺少变更前片段")?);
                        parts.push("\n+++ after (snippet)\n");
                        parts.push(snippet.get("new_text").and_then(Value::as_str).context("缺少变更后片段")?);
                    }
                } else {
                    let allowed_text_tool = !tool.nested
                        && (matches!(
                            tool.name.as_ref(),
                            ReadFileTool::NAME
                                | TerminalTool::NAME
                                | DiagnosticsTool::NAME
                                | SpawnAgentTool::NAME
                        ) || !is_builtin_read_or_search_tool(tool.name.as_ref()));
                    ensure!(allowed_text_tool, "此工具没有可安全提供的原始页");
                    parts.extend(result.content.iter().filter_map(LanguageModelToolResultContent::to_str));
                }
            }
            SourceKind::Instruction(_) => anyhow::bail!("用户约束不是工具证据"),
        }
        ensure!(page > 0, "证据页码无效");
        let start = (page - 1).saturating_mul(MAX_READ_BYTES);
        let end = start.saturating_add(MAX_READ_BYTES);
        let mut offset = 0;
        let mut text = String::new();
        for part in &parts {
            // Round both boundaries the same way so a split UTF-8 character starts the next page.
            let from = part.floor_char_boundary(start.saturating_sub(offset));
            let to = part.floor_char_boundary(end.saturating_sub(offset));
            text.push_str(&part[from..to]);
            offset += part.len();
            if offset > end { return Ok((text, true, None)); }
        }
        ensure!(!text.is_empty(), "没有此页已保留的证据");
        let progress = if matches!(&self.kind, SourceKind::Tool(tool) if tool.name.as_ref() == ReadFileTool::NAME) {
            None
        } else {
            let mut hash = Sha256::new();
            for part in parts { hash.update(part.as_bytes()); }
            Some(format!("{:x}", hash.finalize()))
        };
        Ok((text, false, progress))
    }

    fn describe(&self, index: &Index, path: Option<&str>, has_text: bool) -> Description {
        let SourceKind::Tool(tool) = &self.kind else {
            return Description {
                data: json!({"type":"assistant_text", "only_for":"written deliverable"}),
                proof: None, page_proof: Some(Proof::Deliverable), progress: None,
            };
        };
        let receipt = tool.receipt.as_ref().map(|receipt| receipt.lock());
        let clock = index.clock.lock();
        let last_change = receipt.as_ref().map_or(clock.last_change, |receipt| {
            clock.changed_at(receipt.scope.as_ref(), tool.name.as_ref() == TerminalTool::NAME)
        });
        let mut data = json!({"tool":tool.name.as_ref(), "tool_error":tool.failed});
        if let Some(path) = path { data["path"] = json!(path); }
        if tool.nested { data["via"] = json!(CodeModeTool::NAME); }
        let mut progress = None;
        let mut proof = None;
        let mut page_proof = None;
        let current = receipt.as_ref().is_some_and(|r| r.end.is_some() && r.start > last_change);
        if let Some(receipt) = &receipt {
            data["start"] = json!(receipt.start);
            data["end"] = json!(receipt.end);
        }
        if tool.name.as_ref() == TerminalTool::NAME {
            let run = receipt.as_ref().and_then(|receipt| receipt.run.as_ref());
            let latest = run.is_some_and(|key| clock.latest.get(key) == receipt.as_ref().map(|r| &r.start));
            let scope = run.and_then(|(_, command)| Some((command.as_ref(), command_scope(command)?)));
            data["current"] = json!(current && latest);
            data["scope_known"] = json!(scope.is_some());
            if let Some((_, command)) = run {
                let has_secret = command
                    .split_ascii_whitespace()
                    .any(is_sensitive_arg);
                if !has_secret {
                    let preview: String = command.chars().take(200).collect();
                    data["command"] = json!(preview);
                }
            }
            if let Some((_, task)) = &scope {
                data["command_scope"] = json!(task);
            }
            if let Some(status) = receipt.as_ref().and_then(|r| r.terminal.as_ref()) {
                data["status"] = json!(status);
                let ok_exit = current
                    && latest
                    && !tool.failed
                    && status.exit_code == Some(0)
                    && !status.signalled
                    && !status.timed_out
                    && !status.cancelled;
                if ok_exit {
                    if let Some((_, task)) = scope {
                        proof = Some(Proof::Execution);
                        progress = Some(format!("command:{:?}:{task}", path));
                    }
                    if has_text {
                        // Allow citing the completed terminal output page as Proof::Execution
                        // both for non-whitelisted commands and after inspecting whitelisted logs.
                        page_proof = Some(Proof::Execution);
                    }
                }
            }
        } else if let Some(receipt) = receipt.as_ref()
            && let Some(action) = &receipt.action
            && (path.is_some() || (tool.name.as_ref() == DiagnosticsTool::NAME && tool.path.is_none()))
        {
            data["result"] = json!(action);
            let fresh = match action {
                ActionReceipt::Diagnostics { refreshed, .. } => *refreshed && current,
                ActionReceipt::Deleted => receipt.end.is_some(),
                _ => receipt.end.is_some_and(|end| end >= last_change),
            };
            data["current"] = json!(fresh);
            if fresh && !tool.failed {
                proof = Some(Proof::Operation);
                progress = Some(format!("{}:{:?}:{}", tool.name, path, data["result"]));
            }
        } else if let Some((added, removed)) = tool.changes {
            data["added"] = json!(added);
            data["removed"] = json!(removed);
            data["historical_change_only"] = json!(true);
            let fresh = receipt.as_ref().and_then(|record| record.end).is_some_and(|end| end >= last_change);
            data["requires_current_read"] = json!(!fresh);
            if fresh && !tool.failed && path.is_some() { page_proof = Some(Proof::Change); }
        } else if tool.name.as_ref() == ReadFileTool::NAME {
            data["current"] = json!(current);
            data["complete_lines"] = json!(tool.complete_lines);
            if current && !tool.failed && path.is_some() && tool.complete_lines.is_some() {
                page_proof = Some(Proof::File);
            }
        } else if !tool.nested
            && !tool.failed
            && has_text
            && (tool.name.as_ref() == SpawnAgentTool::NAME
                || !is_builtin_read_or_search_tool(tool.name.as_ref()))
        {
            data["current"] = json!(current || receipt.as_ref().is_some_and(|r| r.end.is_some()));
            page_proof = Some(Proof::Operation);
        }
        Description { data, proof, page_proof, progress }
    }
}

const READ_BATCH_SIZE: usize = 3;

fn estimate(text: &str) -> u64 {
    acp_thread::context_breakdown::estimate_tokens([text])
}

struct Review {
    snapshot: Snapshot,
    roots: Vec<Root>,
    remote_workspace: bool,
    header: Value,
    records: Vec<Value>,
    conversation: Vec<LanguageModelRequestMessage>,
    sent_records: usize,
    order: Vec<usize>,
    history_cursor: usize,
    carried: HashSet<usize>,
    search_budget: SearchBudget,
    limits: ModelTokenLimits,
    packet_tokens: u64,
    covered: HashMap<String, Vec<[u32; 2]>>,
    locations: HashSet<(String, usize)>,
    next_read: usize,
    next_entry: usize,
    next_page: usize,
    listed: HashMap<String, (usize, Option<Proof>, usize)>,
    visible: HashMap<String, (Proof, Option<String>)>,
    requested: HashSet<goal::Read>,
    namespace: String,
    requests: usize,
    estimated: u64,
    usage: Option<u64>,
    cost_micros: u64,
}

struct Snapshot {
    goal_id: String,
    profile: AgentProfileId,
    revision: usize,
    messages: usize,
    change: u64,
    progress: Vec<String>,
    workspace_diagnostics: bool,
    accesses: BTreeMap<String, Access>,
}

impl Snapshot {
    fn validate(&self, thread: &Thread, cx: &App) -> Result<()> {
        ensure!(thread.goal.as_ref().is_some_and(|goal| goal.id == self.goal_id && goal.is_active())
            && thread.profile_id == self.profile && !thread.end_turn_at_next_boundary()
            && self.messages == thread.messages.len() && self.revision == thread.retained_history_revision,
            "审查期间目标或对话已变化");
        {
            let mut clock = thread.goal_review.clock.lock();
            if self.workspace_diagnostics && clock.last_change > self.change {
                return Err(stale_error("工作区诊断已过期"));
            }
            for access in self.accesses.values() {
                let path = access.scope()?;
                if clock.changed_at(Some(&path), path.path.is_empty()) > self.change {
                    return Err(stale_error("审查期间相关文件或工作树已变化"));
                }
                if !path.path.is_empty() { clock.files.entry(path.clone()).or_default(); }
                clock.watching.insert(path);
            }
        }
        Access::recheck(&self.accesses, thread.project.read(cx), &thread.profile_id, cx)
            .map_err(|error| stale_error(format!("{error:#}")))
    }
}

impl Review {
    fn new(thread: &Thread, goal: &Goal, limits: ModelTokenLimits, cx: &App) -> Result<Self> {
        let index = &thread.goal_review;
        let project = thread.project.read(cx);
        let remote_workspace = !project.is_local();
        let roots = Root::available(project, cx)?;
        let change = index.clock.lock().last_change;
        let mut constraints = Vec::new();
        for &number in &index.instructions {
            let source = index.sources.get(number).context("目标补充要求已变化")?;
            let SourceKind::Instruction(block) = &source.kind else { anyhow::bail!("目标指令定位失效") };
            let Some(Message::User(user)) = thread.messages.get(source.message).map(AsRef::as_ref) else {
                anyhow::bail!("目标补充要求已变化");
            };
            let Some(UserMessageContent::Text(text)) = user.content.get(*block) else {
                anyhow::bail!("无法恢复目标补充要求");
            };
            constraints.push(text);
        }
        let history_cursor = index.sources.partition_point(|source| source.message < index.reviewed);
        let mut batches: [Vec<usize>; 4] = Default::default();
        let [checks, changes, answers, recent] = &mut batches;
        for (number, source) in index.sources.iter().enumerate().skip(history_cursor).rev() {
            match &source.kind {
                SourceKind::Instruction(_) => continue,
                SourceKind::Tool(tool) if tool.failed || matches!(tool.name.as_ref(), TerminalTool::NAME | DiagnosticsTool::NAME) => checks.push(number),
                SourceKind::Tool(tool) if matches!(tool.name.as_ref(), EditFileTool::NAME | WriteFileTool::NAME | DeletePathTool::NAME | RenameTool::NAME) => changes.push(number),
                SourceKind::Answer(_) => answers.push(number),
                _ => recent.push(number),
            }
        }
        let mut carried = HashSet::default();
        for &number in index.recent_checks.iter().rev().filter(|&&number| number < history_cursor) {
            let Some(source) = index.sources.get(number) else { continue };
            let SourceKind::Tool(tool) = &source.kind else { continue };
            let Some(receipt) = &tool.receipt else { continue };
            let receipt = receipt.lock();
            let clock = index.clock.lock();
            if receipt.run.as_ref().is_some_and(|key| clock.latest.get(key) == Some(&receipt.start))
                && receipt.start > clock.changed_at(receipt.scope.as_ref(), true).min(index.reviewed_change)
            {
                carried.insert(number);
                checks.push(number);
            }
        }
        let order = batches.into_iter().flatten().collect();
        let header = json!({
            "goal":goal.condition, "constraints":constraints,
            "previous_gap":(index.reviewed > 0).then_some(&goal.reason),
            "roots":[],
            "remote_workspace":remote_workspace,
            "workspace_changed_since_review":change != index.reviewed_change,
        });
        Ok(Self {
            snapshot: Snapshot {
                goal_id: goal.id.clone(), profile: thread.profile_id.clone(),
                revision: thread.retained_history_revision, messages: thread.messages.len(),
                change, progress: Vec::new(), workspace_diagnostics: false, accesses: BTreeMap::new(),
            },
            roots, remote_workspace, header, records: Vec::new(),
            conversation: Vec::new(), sent_records: 0,
            order, history_cursor, carried,
            search_budget: SearchBudget::ROUND, limits, packet_tokens: 0,
            covered: HashMap::default(), locations: HashSet::default(),
            next_read: 1, next_entry: 0, next_page: 1,
            listed: HashMap::default(), visible: HashMap::default(), requested: HashSet::default(),
            namespace: Uuid::new_v4().simple().to_string().chars().take(12).collect(),
            requests: 0, estimated: 0, usage: None, cost_micros: 0,
        })
    }

    fn catalog(&mut self, thread: &Thread, cx: &App) -> Result<()> {
        let index = &thread.goal_review;
        let project = thread.project.read(cx);
        let remote_trusted = self.remote_workspace && is_workspace_trusted(project, cx);
        let terminal_enabled = AgentSettings::get_global(cx)
            .profiles
            .get(&thread.profile_id)
            .is_some_and(|profile| profile.is_tool_enabled(TerminalTool::NAME));
        let first = self.next_entry;
        let mut bytes = 0;
        loop {
            if self.requests > 0 && self.next_entry == self.order.len() {
                while self.history_cursor > 0 {
                    self.history_cursor -= 1;
                    let number = self.history_cursor;
                    if !self.carried.contains(&number) && index.sources.get(number)
                        .is_some_and(|source| !matches!(&source.kind, SourceKind::Instruction(_))) {
                        self.order.push(number);
                        break;
                    }
                }
            }
            let Some(&number) = self.order.get(self.next_entry) else { break };
            let source = index.sources.get(number).context("证据目录已变化")?;
            let mut access = None;
            let mut path = None;
            let terminal_path;
            let has_text = source.has_retained_text(thread);
            let mut readable = matches!(&source.kind, SourceKind::Answer(_));
            if let SourceKind::Tool(tool) = &source.kind {
                let terminal = tool.name.as_ref() == TerminalTool::NAME;
                let candidate = if terminal {
                    terminal_path = tool.receipt.as_ref().and_then(|receipt| {
                        let scope = receipt.lock().scope.clone()?;
                        if self.remote_workspace {
                            let worktree = project.worktree_for_id(scope.worktree_id, cx)?;
                            let root_name = worktree.read(cx).root_name_str();
                            Some(if scope.path.is_empty() {
                                root_name.to_owned()
                            } else {
                                format!("{root_name}/{}", scope.path.as_unix_str())
                            })
                        } else {
                            Root::review_path(&self.roots, &scope)
                        }
                    });
                    terminal_path.as_deref()
                } else {
                    tool.path.as_deref()
                };
                let kind = match tool.name.as_ref() {
                    TerminalTool::NAME => AccessKind::Directory,
                    DeletePathTool::NAME => AccessKind::Deleted,
                    _ => AccessKind::File,
                };
                if let Some(candidate) = candidate.filter(|name| name.len() <= 512) {
                    if remote_trusted {
                        path = Some(candidate);
                        readable = !tool.nested
                            && (tool.changes.is_some()
                                || tool.complete_lines.is_some()
                                || (terminal && terminal_enabled && has_text));
                    } else if let Ok(grant) = Access::open(&self.roots, candidate, kind,
                        project, &thread.profile_id, cx)
                    {
                        readable = !tool.nested
                            && (tool.changes.is_some()
                                || tool.complete_lines.is_some()
                                || (terminal && terminal_enabled && has_text));
                        path = Some(candidate);
                        access = Some(grant);
                    }
                }
                if !readable && !tool.nested && has_text {
                    let is_other_readable = (terminal && terminal_enabled)
                        || matches!(
                            tool.name.as_ref(),
                            DiagnosticsTool::NAME | SpawnAgentTool::NAME
                        )
                        || !is_builtin_read_or_search_tool(tool.name.as_ref());
                    if is_other_readable {
                        readable = true;
                    }
                }
            }
            let mut description = source.describe(index, path, has_text);
            if let SourceKind::Tool(tool) = &source.kind
                && tool.path.is_some() && path.is_none()
            {
                description.data["withheld"] = json!("path unavailable or not authorized");
            }
            let id = format!("E{}-{}", self.namespace, number + 1);
            description.data["id"] = json!(id);
            description.data["new"] = json!(source.message >= index.reviewed);
            description.data["readable"] = json!(readable);
            description.data["proof"] = json!(description.proof.is_some());
            if let Some(proof) = description.proof { description.data["proof_kind"] = json!(proof); }
            if access.as_ref().is_some_and(|grant| grant.dirty) {
                description.data["unsaved_buffer"] = json!(true);
            }
            let serialized = description.data.to_string();
            let cost = estimate(&serialized) + 1;
            if bytes + serialized.len() > MAX_READ_BYTES || self.packet_tokens + cost >= self.limits.input { break; }
            bytes += serialized.len();
            if let (Some(grant), Some(path)) = (access, path) {
                grant.remember(&mut self.snapshot.accesses, path, None)?;
            }
            self.packet_tokens += cost;
            if let Some(proof) = description.proof {
                if path.is_none() { self.snapshot.workspace_diagnostics = true; }
                let progress = description.progress.filter(|_| source.message >= index.reviewed);
                self.visible.insert(id.clone(), (proof, progress));
            }
            if readable { self.listed.insert(id, (number, description.page_proof, 1)); }
            self.records.push(description.data);
            self.next_entry += 1;
        }
        ensure!(self.next_entry > first || self.next_entry == self.order.len(), "审查模型的剩余上下文无法容纳证据目录");
        Ok(())
    }

    fn add_text(&mut self, mut record: Value, text: String, proof: Option<Proof>, progress: Option<String>) {
        let id = format!("R{}-{}", self.namespace, self.next_read);
        self.next_read += 1;
        record["id"] = json!(id);
        record["text"] = Value::String(text);
        let proof = proof.filter(|_| record.get("more") != Some(&Value::Bool(true)));
        record["proof"] = json!(proof.is_some());
        if let Some(kind) = proof {
            record["proof_kind"] = json!(kind);
            self.visible.insert(id, (kind, progress));
        }
        self.packet_tokens += estimate(&record.to_string()) + 1;
        self.records.push(record);
    }

    async fn supplement(&mut self, request: goal::Read, pending: &mut VecDeque<goal::Read>,
        thread: &WeakEntity<Thread>, cx: &mut AsyncApp) -> Result<()> {
        thread.read_with(cx, |thread, cx| self.snapshot.validate(thread, cx))??;
        match request {
            goal::Read::ReadEvidence { id, page } if id == "catalog" => {
                ensure!(page == self.next_page && self.has_more(), "目录页码无效或已读完");
                thread.read_with(cx, |thread, cx| self.catalog(thread, cx))??;
                self.next_page += 1;
            }
            goal::Read::ReadEvidence { id, page } => {
                let &(number, proof, expected) = self.listed.get(&id).context("审查请求了未列出或无权读取的证据")?;
                ensure!(page == expected, "必须按顺序补读完整证据，下一页为 {expected}");
                let (text, more, progress) = thread.read_with(cx, |thread, _| {
                    let source = thread.goal_review.sources.get(number).context("证据已失效")?;
                    let (text, more, progress) = source.page(thread, page)?;
                    anyhow::Ok((text, more, progress.filter(|_| source.message >= thread.goal_review.reviewed)))
                })??;
                if more {
                    self.listed.insert(id.clone(), (number, proof, page + 1));
                } else {
                    self.listed.remove(&id);
                }
                self.add_text(json!({"source":id, "page":page, "more":more}), text, proof, progress);
            }
            goal::Read::ReadFile { path, start, end } => {
                ensure!(!self.remote_workspace, "远程工作区不支持直接磁盘补读，请改用 read_evidence");
                let access = thread.read_with(cx, |thread, cx| Access::open(&self.roots, &path,
                    AccessKind::File, thread.project.read(cx), &thread.profile_id, cx))??;
                let covered = self.covered.entry(path.clone()).or_default();
                if start <= end && covered.iter().any(|[first, last]| *first <= start && end <= *last) {
                    return Ok(());
                }
                let (text, version) = access.read(start, end, cx).await?;
                let lines = crate::tools::complete_review_range(&text);
                if let Some((first, last)) = lines {
                    let first = u32::try_from(first)?;
                    let last = u32::try_from(last)?;
                    if covered.iter().any(|[start, end]| *start <= first && last <= *end) { return Ok(()); }
                    covered.push([first, last]);
                    merge_ranges(covered);
                }
                let data = json!({"disk_file":path, "requested_lines":[start,end], "complete_lines":lines, "unsaved_buffer":access.dirty});
                access.remember(&mut self.snapshot.accesses, &path, Some(version))?;
                self.add_text(data, text, lines.map(|_| Proof::File), None);
            }
            goal::Read::Search { path, pattern } => {
                ensure!(!self.remote_workspace, "远程工作区不支持直接磁盘搜索，请改用 read_evidence");
                let mut patterns = vec![pattern];
                pending.retain(|request| {
                    if let goal::Read::Search { path: other, pattern } = request && other == &path {
                        patterns.push(pattern.clone());
                        return false;
                    }
                    true
                });
                let (access, task) = thread.read_with(cx, |thread, cx| {
                    let project = thread.project.read(cx);
                    let access = Access::open(&self.roots, &path, AccessKind::Search, project, &thread.profile_id, cx)?;
                    let task = access.search(patterns.clone(), self.search_budget, project, cx)?;
                    anyhow::Ok((access, task))
                })??;
                access.remember(&mut self.snapshot.accesses, &path, None)?;
                let (hits, budget) = task.await?;
                self.search_budget = budget;
                let mut results = vec![String::new(); patterns.len()];
                for hit in hits {
                    let access = thread.read_with(cx, |thread, cx| Access::open(&self.roots, &hit.path,
                        AccessKind::Hit, thread.project.read(cx), &thread.profile_id, cx))??;
                    access.remember(&mut self.snapshot.accesses, &hit.path, Some(hit.version))?;
                    for (index, line, excerpt) in hit.lines {
                        self.locations.insert((hit.path.clone(), line));
                        let text = results.get_mut(index).context("搜索结果与请求不匹配")?;
                        writeln!(text, "{}:{line}: {excerpt}", hit.path)?;
                    }
                }
                for (pattern, text) in patterns.into_iter().zip(results) {
                    self.add_text(json!({"search":pattern, "path":path, "scan_limit_reached":budget.exhausted(),
                        "scope":"filtered disk hits only, at most 20 excerpts; may be incomplete"}), text, None, None);
                }
            }
        }
        Ok(())
    }

    async fn read_batch(&mut self, need: Vec<goal::Read>, overhead: u64, thread: &WeakEntity<Thread>, cx: &mut AsyncApp) -> Result<bool> {
        let mut pending = need.into_iter().filter(|item| self.requested.insert(item.clone()))
            .collect::<VecDeque<_>>();
        ensure!(!pending.is_empty(), "审查模型重复请求相同证据，没有新进展");
        let previous = self.records.len();
        let previous_entry = self.next_entry;
        let previous_locations = self.locations.len();
        while let Some(item) = pending.pop_front() {
            self.supplement(item, &mut pending, thread, cx).await?;
        }
        let advanced = self.next_entry > previous_entry || self.locations.len() > previous_locations
            || self.records.iter().skip(previous).any(|record| record["proof"] == true || record["more"] == true);
        if self.packet_tokens.saturating_add(overhead) >= self.limits.input {
            // A proof may depend on all preceding pages. Only drop old locators and incomplete disk reads.
            let mut index = 0;
            self.records.retain(|record| {
                let discard = index < previous && (record.get("search").is_some()
                    || (record.get("disk_file").is_some() && record["proof"] == false));
                index += 1;
                if discard { self.packet_tokens -= estimate(&record.to_string()) + 1; }
                !discard
            });
        }
        Ok(advanced)
    }

    fn validate_checks(&mut self, verdict: goal::Verdict, checks: &[goal::Check]) -> Result<()> {
        ensure!(verdict != goal::Verdict::Met || !checks.is_empty(), "缺少逐项完成证据");
        ensure!(verdict != goal::Verdict::Impossible || checks.is_empty(), "无法完成的判定不能附带完成声明");
        let mut seen_requirements = HashSet::default();
        let mut collected_progress = Vec::new();
        for check in checks {
            let requirement = check.requirement.trim();
            ensure!(!requirement.is_empty() && !check.evidence.is_empty(), "缺少要求或对应证据");
            let normalized = requirement.to_lowercase();
            ensure!(seen_requirements.insert(normalized), "checks 包含重复的要求条目");
            let mut written = false;
            let mut action = false;
            for id in &check.evidence {
                let (kind, progress) = self.visible.get(id).context("审查引用了未展示、已过期或仅供定位的证据")?;
                written |= *kind == Proof::Deliverable;
                action |= matches!(kind, Proof::Execution | Proof::Change | Proof::Operation);
                if verdict == goal::Verdict::NotMet && let Some(key) = progress {
                    collected_progress.push(format!("{:x}", Sha256::digest(key.as_bytes())));
                }
            }
            if written {
                ensure!(!action, "文字交付与实际操作必须分别提供证据");
                let original = self.header["goal"].as_str().into_iter().chain(
                    self.header["constraints"].as_array().into_iter().flatten().filter_map(Value::as_str)
                );
                ensure!(original.into_iter().any(|text| text.contains(requirement)), "文字交付必须引用用户原始要求");
            }
        }
        self.snapshot.progress.extend(collected_progress);
        Ok(())
    }

    fn push_user_turn(&mut self, content: String) {
        for message in self.conversation.iter_mut().skip(1) {
            message.cache = false;
        }
        self.conversation.push(LanguageModelRequestMessage {
            role: Role::User,
            content: vec![content.into()],
            cache: true,
            reasoning_details: None,
        });
    }

    fn rebuild_compact_conversation(&mut self, max_reads: usize) {
        self.records.retain(|record| {
            !(record.get("search").is_some()
                || (record.get("disk_file").is_some() && record["proof"] == false))
        });
        let payload = json!({
            "task": self.header,
            "evidence": self.records,
            "max_reads": max_reads,
            "next_catalog_page": self.has_more().then_some(self.next_page),
        });
        self.conversation = vec![
            LanguageModelRequestMessage {
                role: Role::System,
                content: vec![goal::REVIEW_PROMPT.to_owned().into()],
                cache: true,
                reasoning_details: None,
            },
            LanguageModelRequestMessage {
                role: Role::User,
                content: vec![payload.to_string().into()],
                cache: true,
                reasoning_details: None,
            },
        ];
        self.sent_records = self.records.len();
    }

    async fn run(&mut self, thread: &WeakEntity<Thread>, model: &LanguageModel, cx: &mut AsyncApp)
        -> Result<(goal::Verdict, String, bool)>
    {
        ensure!(self.limits.output != Some(0), "审查模型没有可用的输出空间");
        Root::bind(&mut self.roots, cx).await;
        self.header["roots"] = json!(self.roots.iter().filter_map(Root::available_name).collect::<Vec<_>>());
        self.packet_tokens = estimate(goal::REVIEW_PROMPT) + estimate(&self.header.to_string()) + 64;
        ensure!(self.packet_tokens < self.limits.input, "目标和用户约束超过审查模型的上下文容量");
        thread.read_with(cx, |thread, cx| self.catalog(thread, cx))??;
        let mut idle_batches = 0;
        let mut format_retries = 0;
        let mut reported_overhead = 0;
        let mut pending_feedback: Option<String> = None;
        let provider = cx.update(|cx| LanguageModelRegistry::read_global(cx).provider_for_model(model))?;
        loop {
            Access::verify_disk(&mut self.snapshot.accesses, cx).await
                .map_err(|error| stale_error(format!("{error:#}")))?;
            thread.read_with(cx, |thread, cx| self.snapshot.validate(thread, cx))??;
            let reads_exhausted = self.requests + 1 >= MAX_REVIEW_REQUESTS
                || idle_batches >= 2
                || self.packet_tokens.saturating_add(reported_overhead) >= self.limits.input;
            let max_reads = if reads_exhausted { 0 } else { READ_BATCH_SIZE };

            if self.conversation.is_empty() {
                self.conversation.push(LanguageModelRequestMessage {
                    role: Role::System,
                    content: vec![goal::REVIEW_PROMPT.to_owned().into()],
                    cache: true,
                    reasoning_details: None,
                });
                let payload = json!({
                    "task": self.header,
                    "evidence": &self.records[..],
                    "max_reads": max_reads,
                    "next_catalog_page": self.has_more().then_some(self.next_page),
                });
                self.sent_records = self.records.len();
                self.push_user_turn(payload.to_string());
            } else if let Some(feedback) = pending_feedback.take() {
                self.push_user_turn(feedback);
            } else {
                let delta = &self.records[self.sent_records..];
                let payload = json!({
                    "evidence": delta,
                    "max_reads": max_reads,
                    "next_catalog_page": self.has_more().then_some(self.next_page),
                });
                self.sent_records = self.records.len();
                self.push_user_turn(payload.to_string());
            }

            let mut estimated = Thread::estimate_input_tokens(&self.conversation, &[]);
            if estimated.saturating_add(reported_overhead) > self.limits.input
                || estimated.saturating_add(reported_overhead) >= self.limits.window
            {
                self.rebuild_compact_conversation(0);
                estimated = Thread::estimate_input_tokens(&self.conversation, &[]);
            }
            let used = estimated.saturating_add(reported_overhead);
            ensure!(used <= self.limits.input && used < self.limits.window,
                "证据已超过审查模型的可用上下文，无法安全判定");

            let mut request = cx.update(|cx| self.request(model, cx));
            request.max_output_tokens = self.limits.output_tokens_left(used);
            self.estimated = self.estimated.saturating_add(estimated);
            self.requests += 1;
            let mut stream = provider.stream_completion_without_body_capture(model, request, cx).await?;
            let mut reply = String::new();
            let mut usage = None;
            let mut stream_protocol_error: Option<&'static str> = None;
            while let Some(event) = stream.next().await {
                match event? {
                    LanguageModelCompletionEvent::Text(text) => reply.push_str(&text),
                    LanguageModelCompletionEvent::UsageUpdate(update) => {
                        usage = Some(merge_request_usage(usage.unwrap_or_default(), update));
                    }
                    LanguageModelCompletionEvent::Stop(StopReason::EndTurn) => {}
                    LanguageModelCompletionEvent::ToolUse(_)
                    | LanguageModelCompletionEvent::ToolUseJsonParseError { .. } => {
                        stream_protocol_error = Some("审查阶段禁止调用外部工具，请仅返回一个合法的单个 JSON 对象");
                    }
                    LanguageModelCompletionEvent::Stop(_) => {
                        anyhow::bail!("审查响应被截断或被拒绝");
                    }
                    _ => {}
                }
            }
            if let Some(usage) = usage {
                let reported_input = total_input_tokens(usage);
                reported_overhead = reported_input.saturating_sub(estimated);
                let reported_total = reported_input.saturating_add(usage.output_tokens);
                self.usage = Some(self.usage.unwrap_or_default().saturating_add(reported_total));
                if let Some(cost) = model
                    .model_cost_info()
                    .and_then(|price| price.estimate_cost_usd(usage))
                    .filter(|cost| cost.is_finite() && *cost > 0.0)
                {
                    self.cost_micros = self
                        .cost_micros
                        .saturating_add((cost * 1_000_000.0).round() as u64);
                }
            }

            let retryable_error = if let Some(error) = stream_protocol_error {
                Some(error.to_string())
            } else {
                match goal::parse_reply(&reply) {
                    Err(error) => Some(format!("{error:#}")),
                    Ok(goal::Reply::Reads { need }) => {
                        if max_reads == 0 {
                            Some("已达补读上限，max_reads 为 0，请立即基于现有证据返回最终判定 JSON（met/not_met/impossible）".to_string())
                        } else if !(1..=max_reads).contains(&need.len()) {
                            Some(format!("单次补读数量必须在 1..={max_reads} 之间"))
                        } else {
                            match self.read_batch(need, reported_overhead, thread, cx).await {
                                Ok(advanced) => {
                                    self.conversation.push(LanguageModelRequestMessage {
                                        role: Role::Assistant,
                                        content: vec![reply.into()],
                                        cache: false,
                                        reasoning_details: None,
                                    });
                                    idle_batches = if advanced { 0 } else { idle_batches + 1 };
                                    continue;
                                }
                                Err(error) => {
                                    if error.downcast_ref::<StaleSnapshotError>().is_some() {
                                        return Err(error);
                                    }
                                    Some(format!("补读请求无效：{error:#}"))
                                }
                            }
                        }
                    }
                    Ok(goal::Reply::Final { verdict, reason, checks, blocked }) => {
                        let reason = reason.trim();
                        if reason.is_empty() {
                            Some("判定理由 reason 不能为空".to_string())
                        } else if blocked {
                            Access::verify_disk(&mut self.snapshot.accesses, cx).await
                                .map_err(|error| stale_error(format!("{error:#}")))?;
                            return Ok((goal::Verdict::NotMet, reason.to_owned(), true));
                        } else if let Err(error) = self.validate_checks(verdict, &checks) {
                            Some(format!("证据校验未通过：{error:#}"))
                        } else {
                            Access::verify_disk(&mut self.snapshot.accesses, cx).await
                                .map_err(|error| stale_error(format!("{error:#}")))?;
                            return Ok((verdict, reason.to_owned(), false));
                        }
                    }
                }
            };

            if let Some(error) = retryable_error {
                if format_retries < MAX_FORMAT_RETRIES {
                    format_retries += 1;
                    if !reply.trim().is_empty() {
                        self.conversation.push(LanguageModelRequestMessage {
                            role: Role::Assistant,
                            content: vec![reply.into()],
                            cache: false,
                            reasoning_details: None,
                        });
                    }
                    pending_feedback = Some(format!(
                        "上一次回复不符合协议（{error}）。请只返回一个合法的单个 JSON 对象，不要包含多余说明文字或工具调用。"
                    ));
                    continue;
                }
                anyhow::bail!("{error}");
            }
        }
    }

    fn has_more(&self) -> bool {
        self.next_entry < self.order.len() || self.history_cursor > 0
    }

    fn request(&self, model: &LanguageModel, cx: &App) -> LanguageModelRequest {
        let key = format!("goal-review-{}", self.namespace);
        LanguageModelRequest {
            thread_id: Some(key.clone()), prompt_cache_key: Some(key),
            intent: Some(CompletionIntent::ThreadContextSummarization),
            temperature: AgentSettings::temperature_for_model(model, cx),
            messages: self.conversation.clone(),
            ..Default::default()
        }
    }
}

pub(crate) struct Evaluation {
    snapshot: Snapshot,
    verdict: goal::Verdict,
    reason: String,
    blocked: bool,
    review_tokens: u64,
    review_cost_micros: u64,
}

impl Thread {
    pub(crate) fn is_stale_goal_review_error(error: &anyhow::Error) -> bool {
        error.downcast_ref::<StaleSnapshotError>().is_some()
    }

    pub(crate) fn goal_work_usage_totals(&self, goal: &Goal) -> (u64, u64) {
        let Some(anchor) = goal.start.as_ref() else {
            return (0, 0);
        };
        let Some(start) = self.messages.iter().position(|message| {
            matches!(message.as_ref(), Message::User(user) if &user.id == anchor)
        }) else {
            return (0, 0);
        };
        let mut total_tokens = 0u64;
        let mut total_cost_micros = 0u64;
        for message in &self.messages[start..] {
            let Message::User(user) = message.as_ref() else {
                continue;
            };
            let tokens = self
                .turn_token_usage
                .get(&user.id)
                .map(|usage| total_input_tokens(*usage).saturating_add(usage.output_tokens))
                .unwrap_or(0);
            let cost_micros = self
                .turn_cost_usd
                .get(&user.id)
                .and_then(|cost| *cost)
                .filter(|cost| cost.is_finite() && *cost > 0.0)
                .map(|cost| (cost * 1_000_000.0).round() as u64)
                .unwrap_or(0);
            total_tokens = total_tokens.saturating_add(tokens);
            total_cost_micros = total_cost_micros.saturating_add(cost_micros);
        }
        (total_tokens, total_cost_micros)
    }

    pub(crate) fn sync_goal_work_usage(&mut self) {
        let Some(goal) = self.goal.as_ref() else {
            return;
        };
        let (total_tokens, total_cost_micros) = self.goal_work_usage_totals(goal);
        let Some(goal) = self.goal.as_mut() else {
            return;
        };
        let delta_tokens = total_tokens.saturating_sub(goal.work_tokens);
        let delta_cost_micros = total_cost_micros.saturating_sub(goal.work_cost_micros);
        goal.work_tokens = total_tokens;
        goal.work_cost_micros = total_cost_micros;
        if goal.is_active() {
            goal.auto_work_tokens = goal.auto_work_tokens.saturating_add(delta_tokens);
            goal.auto_work_cost_micros = goal
                .auto_work_cost_micros
                .saturating_add(delta_cost_micros);
        }
    }

    pub(crate) fn commit_goal_review(&mut self, evaluation: Evaluation, cx: &mut Context<Self>)
        -> Result<(bool, String, Goal)>
    {
        let Evaluation {
            snapshot,
            verdict,
            reason,
            blocked,
            review_tokens,
            review_cost_micros,
        } = evaluation;
        snapshot.validate(self, cx)?;
        self.sync_goal_work_usage();
        let mut goal = self.goal.clone().context("目标已清除")?;
        let index = &mut self.goal_review;
        ensure!(index.cancel.take().is_some(), "目标审查已取消");
        let new_input = index.instructions.last().and_then(|number| index.sources.get(*number))
            .is_some_and(|source| source.message >= index.reviewed);
        if new_input {
            goal.progress.clear();
            goal.idle_turns = 0;
        }

        goal.review_tokens = goal.review_tokens.saturating_add(review_tokens);
        goal.auto_review_tokens = goal.auto_review_tokens.saturating_add(review_tokens);
        goal.review_cost_micros = goal.review_cost_micros.saturating_add(review_cost_micros);
        goal.auto_review_cost_micros = goal
            .auto_review_cost_micros
            .saturating_add(review_cost_micros);

        if blocked {
            let (_, owner) = index.owners.last().context("审查边界缺少消息归属")?;
            goal.reviewed = Some(goal::ReviewBoundary { owner: owner.clone(), messages: snapshot.messages });
            index.reviewed = snapshot.messages;
            index.reviewed_change = snapshot.change;
            goal.reason = reason.clone();
            goal.pause();
            let message = format!("目标审查需要你的介入，已暂停目标：{reason}\n处理完成后发送新消息或使用 `/goal resume` 继续。");
            self.set_goal(Some(goal.clone()), cx);
            return Ok((false, message, goal));
        }

        let mut progress = new_input;
        let mut limit_reached = false;
        // Bound automatic retries even if the reviewer repeatedly credits new but irrelevant changes.
        for key in snapshot.progress {
            if goal.progress.contains(&key) { continue; }
            if goal.progress.len() >= 32 {
                limit_reached = true;
                break;
            }
            goal.progress.push(key);
            progress = true;
        }
        goal.idle_turns = if progress || verdict != goal::Verdict::NotMet {
            0
        } else {
            goal.idle_turns.saturating_add(1)
        };
        goal.auto_turns = goal.auto_turns.saturating_add(1);
        let stalled = goal.idle_turns >= 2;
        let turn_budget_reached = verdict == goal::Verdict::NotMet && goal.auto_turns >= goal::MAX_AUTO_TURNS;
        let cost_budget_reached = verdict == goal::Verdict::NotMet
            && goal.auto_cost_micros() >= goal::MAX_AUTO_COST_MICROS;
        let work_token_budget_reached = verdict == goal::Verdict::NotMet
            && goal.auto_work_tokens >= goal::MAX_AUTO_WORK_TOKENS;
        let review_token_budget_reached = verdict == goal::Verdict::NotMet
            && goal.auto_review_tokens >= goal::MAX_AUTO_REVIEW_TOKENS;
        let (continues, mut message) = goal::record_verdict(&mut goal, verdict, reason);
        let (_, owner) = index.owners.last().context("审查边界缺少消息归属")?;
        goal.reviewed = Some(goal::ReviewBoundary { owner: owner.clone(), messages: snapshot.messages });
        index.reviewed = snapshot.messages;
        index.reviewed_change = snapshot.change;

        let should_continue = continues
            && !stalled
            && !limit_reached
            && !turn_budget_reached
            && !cost_budget_reached
            && !work_token_budget_reached
            && !review_token_budget_reached;
        if cost_budget_reached {
            goal.pause();
            message.push_str(&format!(
                "\n本段自动续跑已累计消耗约 ${:.2}（主回合 + 审查），已暂停目标以控制成本。使用 `/goal resume` 可继续。",
                goal.auto_cost_micros() as f64 / 1_000_000.0
            ));
        } else if work_token_budget_reached {
            goal.pause();
            message.push_str(&format!(
                "\n本段自动续跑主回合已累计消耗 {} tokens，已暂停目标以控制成本。使用 `/goal resume` 可继续。",
                goal.auto_work_tokens
            ));
        } else if review_token_budget_reached {
            goal.pause();
            message.push_str(&format!(
                "\n本轮连续审查已累计消耗 {} tokens，已暂停目标以控制成本。使用 `/goal resume` 可继续。",
                goal.auto_review_tokens
            ));
        } else if turn_budget_reached {
            goal.pause();
            message.push_str(&format!(
                "\n已连续自动评估 {} 轮，已暂停目标。使用 `/goal resume` 可继续。",
                goal.auto_turns
            ));
        } else if limit_reached {
            goal.pause();
            message.push_str("\n自动继续已累计 32 项进展凭据，已暂停目标。发送新要求或使用 `/goal resume` 后可继续。");
        } else if stalled {
            goal.pause();
            message.push_str("\n连续两次评估没有新有效证据，已暂停目标。请补充说明或使用 `/goal resume` 继续。");
        }
        self.set_goal(Some(goal.clone()), cx);
        Ok((should_continue, message, goal))
    }

    pub(super) fn start_goal_review(&mut self, goal: &Goal, model: LanguageModel, limits: ModelTokenLimits, cx: &mut Context<Self>)
        -> Task<Result<Evaluation>>
    {
        self.goal_review.interrupt();
        self.goal_review.observe(&self.project, cx);
        let mut review = match self.goal_review.update(goal, &self.messages)
            .and_then(|()| Review::new(self, goal, limits, cx))
        {
            Ok(review) => review,
            Err(error) => return Task::ready(Err(error)),
        };
        let (cancel, cancelled) = oneshot::channel();
        self.goal_review.cancel = Some(cancel);
        cx.spawn(async move |thread, cx| {
            let outcome = futures::select_biased! {
                _ = cancelled.fuse() => Err(stale_error("目标审查已中断")),
                result = review.run(&thread, &model, cx).fuse() => result,
            };
            let stop = match &outcome {
                Ok((_, _, true)) => "blocked",
                Ok((goal::Verdict::Met, _, false)) => "met",
                Ok((goal::Verdict::NotMet, _, false)) => "not_met",
                Ok((goal::Verdict::Impossible, _, false)) => "impossible",
                Err(_) => "paused",
            };
            let review_tokens = review.usage.unwrap_or(review.estimated);
            let review_cost_micros = review.cost_micros;
            log::info!("Goal review: requests={}, estimated_input={}, provider_total={:?}, cost_micros={}, stop={stop}",
                review.requests, review.estimated, review.usage, review_cost_micros);
            let (verdict, reason, blocked) = outcome?;
            Ok(Evaluation {
                snapshot: review.snapshot,
                verdict,
                reason,
                blocked,
                review_tokens,
                review_cost_micros,
            })
        })
    }
}

type RunKey = (PathBuf, Arc<str>);

#[derive(Default)]
struct Clock {
    sequence: u64,
    last_change: u64,
    unknown: u64,
    roots: HashMap<WorktreeId, u64>,
    files: HashMap<ProjectPath, u64>,
    watching: HashSet<ProjectPath>,
    latest: HashMap<RunKey, u64>,
}

impl Clock {
    fn tick(&mut self) -> u64 {
        self.sequence += 1;
        self.sequence
    }

    fn changed_at(&self, path: Option<&ProjectPath>, entire_tree: bool) -> u64 {
        let Some(path) = path else { return self.last_change };
        let root = self.roots.get(&path.worktree_id).copied().unwrap_or_default();
        let change = if entire_tree { root } else { self.files.get(path).copied().unwrap_or(root) };
        self.unknown.max(change)
    }

    fn changed(&mut self, path: Option<&ProjectPath>) -> bool {
        let now = self.tick();
        self.last_change = now;
        let Some(path) = path else {
            self.unknown = now;
            return true;
        };
        self.roots.insert(path.worktree_id, now);
        if let Some(change) = self.files.get_mut(path) { *change = now; }
        self.watching.iter().any(|watched| watched.worktree_id == path.worktree_id
            && (watched.path.is_empty() || watched.path == path.path))
    }
}

#[derive(Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
enum ActionReceipt {
    Deleted,
    Renamed { from: String, to: String, saved_files: usize },
    Diagnostics { refreshed: bool, errors: u64, warnings: u64 },
    Edited { added: u64, removed: u64 },
}

#[derive(Default)]
struct Receipt {
    children: Vec<ToolSource>,
    failed: bool,
    action: Option<ActionReceipt>,
    scope: Option<ProjectPath>,
    run: Option<RunKey>,
    start: u64,
    end: Option<u64>,
    terminal: Option<TerminalStatus>,
}

#[derive(Serialize)]
struct TerminalStatus {
    exit_code: Option<i64>,
    signalled: bool,
    timed_out: bool,
    cancelled: bool,
    truncated: bool,
    selected_lines: bool,
}

#[derive(Clone)]
pub(super) struct Tracking {
    clock: Arc<Mutex<Clock>>,
    receipt: Arc<Mutex<Receipt>>,
    writes: bool,
}

impl Tracking {
    fn start(clock: &Arc<Mutex<Clock>>, name: &str, scope: Option<ProjectPath>) -> Self {
        let writes = matches!(name, EditFileTool::NAME | WriteFileTool::NAME | DeletePathTool::NAME
            | RenameTool::NAME | SpawnAgentTool::NAME);
        let start = {
            let mut clock = clock.lock();
            if let Some(path) = &scope { clock.files.entry(path.clone()).or_default(); }
            if writes { clock.changed(scope.as_ref()); }
            clock.tick()
        };
        let receipt = Arc::new(Mutex::new(Receipt { scope, start, ..Default::default() }));
        Self { clock: clock.clone(), receipt, writes }
    }

    pub(super) fn child(&self, id: LanguageModelToolUseId, name: &str, input: &Value, project: &Project, cx: &App) -> Option<Self> {
        if !matches!(name, EditFileTool::NAME | WriteFileTool::NAME | DeletePathTool::NAME
            | RenameTool::NAME | DiagnosticsTool::NAME | TerminalTool::NAME) { return None; }
        let path = tool_path(name, input);
        let scope = path.and_then(|path| project.find_project_path(path, cx));
        let child = Self::start(&self.clock, name, scope);
        self.receipt.lock().children.push(ToolSource {
            id, name: name.into(), path: path.map(|path| path.replace('\\', "/")),
            changes: None, complete_lines: None, nested: true, failed: false, receipt: Some(child.receipt.clone()),
        });
        Some(child)
    }

    pub(super) fn finish_child(&self, failed: bool, output: &Value) {
        {
            let mut receipt = self.receipt.lock();
            receipt.failed = failed;
            if self.writes && !failed && output.get("has_changes") == Some(&Value::Bool(true))
                && let Some(added) = output.get("lines_added").and_then(Value::as_u64)
                && let Some(removed) = output.get("lines_removed").and_then(Value::as_u64)
            {
                receipt.action = Some(ActionReceipt::Edited { added, removed });
            }
        }
        self.finish();
    }

    pub(super) fn finish(&self) {
        let mut receipt = self.receipt.lock();
        let mut clock = self.clock.lock();
        if self.writes { clock.changed(receipt.scope.as_ref()); }
        receipt.end = Some(clock.tick());
    }
}

impl ToolCallEventStream {
    pub(crate) fn goal_deleted(&self) {
        if let Some(tracking) = &self.goal_tracking {
            tracking.receipt.lock().action = Some(ActionReceipt::Deleted);
        }
    }

    pub(crate) fn goal_renamed(&self, from: &str, to: &str, saved_files: usize) {
        if let Some(tracking) = &self.goal_tracking && from.len() <= 256 && to.len() <= 256 {
            tracking.receipt.lock().action = Some(ActionReceipt::Renamed { from: from.into(), to: to.into(), saved_files });
        }
    }

    pub(crate) fn goal_diagnostics(&self, refreshed: bool, errors: u64, warnings: u64) {
        if let Some(tracking) = &self.goal_tracking {
            tracking.receipt.lock().action = Some(ActionReceipt::Diagnostics { refreshed, errors, warnings });
        }
    }

    pub(crate) fn goal_command_started(&self, command: &str, directory: Option<&Path>, project: &Project, cx: &App) {
        let Some(tracking) = &self.goal_tracking else { return };
        let mut receipt = tracking.receipt.lock();
        let mut clock = tracking.clock.lock();
        receipt.start = clock.tick();
        let Some(directory) = directory else { return };
        receipt.scope = project.project_path_for_absolute_path(directory, cx);
        let key = (directory.to_owned(), command_key(command));
        // Replace the previous success before launching: even cancellation or a timeout
        // must not revive a superseded result. Parallel completions can arrive out of order.
        clock.latest.insert(key.clone(), receipt.start);
        receipt.run = Some(key);
    }

    pub(crate) fn goal_command_finished(&self, output: &ProcessOutput, timed_out: bool, cancelled: bool, selected_lines: bool) {
        if let Some(tracking) = &self.goal_tracking {
            let status = output.exit_status.as_ref();
            tracking.receipt.lock().terminal = Some(TerminalStatus {
                exit_code: status.and_then(|status| status.exit_code).map(|code| code as i64),
                signalled: status.is_some_and(|status| status.signal.is_some()),
                timed_out,
                cancelled,
                truncated: output.truncated,
                selected_lines,
            });
        }
    }
}

impl Index {
    fn observe(&mut self, project: &Entity<Project>, cx: &mut Context<Thread>) {
        if self.subscription.is_some() { return; }
        self.subscription = Some(cx.subscribe(project, |thread, project, event, cx| {
            let changed = match event {
                project::Event::WorktreeUpdatedEntries(id, items) => {
                    let tree = project.read(cx).worktree_for_id(*id, cx);
                    let mut clock = thread.goal_review.clock.lock();
                    let mut affected = false;
                    for (path, _, _) in items.iter() {
                        if path.as_unix_str() == ".git" || path.as_unix_str().starts_with(".git/") {
                            continue;
                        }
                        if tree.as_ref().and_then(|tree| tree.read(cx).entry_for_path(path))
                            .is_some_and(|entry| entry.is_ignored || entry.is_dir()) { continue; }
                        affected |= clock.changed(Some(&ProjectPath { worktree_id: *id, path: path.clone() }));
                    }
                    affected
                }
                project::Event::WorktreeRemoved(_) | project::Event::WorktreePathsChanged { .. } => {
                    thread.goal_review.clock.lock().changed(None)
                }
                _ => false,
            };
            if changed { thread.goal_review.interrupt(); }
        }));
    }

    pub(super) fn export_persisted(&self, project: &Entity<Project>, cx: &App) -> goal::PersistedReviewState {
        let project = project.read(cx);
        let clock = self.clock.lock();
        let mut receipts = Vec::new();
        for ((message, owner, tool_use_id), receipt) in &self.receipts {
            let receipt = receipt.lock();
            if receipt.end.is_none() {
                continue;
            }
            let action = receipt.action.as_ref().map(|action| match action {
                ActionReceipt::Deleted => goal::PersistedActionReceipt::Deleted,
                ActionReceipt::Renamed { from, to, saved_files } => goal::PersistedActionReceipt::Renamed {
                    from: from.clone(),
                    to: to.clone(),
                    saved_files: *saved_files,
                },
                ActionReceipt::Diagnostics { refreshed, errors, warnings } => {
                    goal::PersistedActionReceipt::Diagnostics {
                        refreshed: *refreshed,
                        errors: *errors,
                        warnings: *warnings,
                    }
                }
                ActionReceipt::Edited { added, removed } => goal::PersistedActionReceipt::Edited {
                    added: *added,
                    removed: *removed,
                },
            });
            let terminal = receipt.terminal.as_ref().map(|status| goal::PersistedTerminalStatus {
                exit_code: status.exit_code,
                signalled: status.signalled,
                timed_out: status.timed_out,
                cancelled: status.cancelled,
                truncated: status.truncated,
                selected_lines: status.selected_lines,
            });
            let scope_path = receipt.scope.as_ref().and_then(|scope| {
                let tree = project.worktree_for_id(scope.worktree_id, cx)?;
                let root = tree.read(cx).root_name_str();
                Some(if scope.path.is_empty() {
                    root.to_owned()
                } else {
                    format!("{root}/{}", scope.path.as_unix_str())
                })
            });
            let (run_directory, run_command) = match &receipt.run {
                Some((dir, cmd)) => (Some(dir.to_string_lossy().into_owned()), Some(cmd.to_string())),
                None => (None, None),
            };
            receipts.push(goal::PersistedReceipt {
                message: *message,
                owner: owner.clone(),
                tool_use_id: tool_use_id.to_string(),
                failed: receipt.failed,
                action,
                scope_path,
                run_directory,
                run_command,
                start: receipt.start,
                end: receipt.end,
                terminal,
            });
        }
        goal::PersistedReviewState {
            clock_sequence: clock.sequence,
            last_change: clock.last_change,
            reviewed_change: self.reviewed_change,
            receipts,
        }
    }

    pub(super) fn from_persisted(
        state: Option<&goal::PersistedReviewState>,
        project: &Entity<Project>,
        cx: &App,
    ) -> Self {
        let Some(state) = state else {
            return Self::default();
        };
        let project = project.read(cx);
        let mut index = Self {
            reviewed_change: state.reviewed_change,
            ..Default::default()
        };
        {
            let mut clock = index.clock.lock();
            clock.sequence = state.clock_sequence;
            clock.last_change = state.last_change;
            for item in &state.receipts {
                let scope = item.scope_path.as_deref().and_then(|path| {
                    project.find_project_path(path, cx)
                });
                let run = match (&item.run_directory, &item.run_command) {
                    (Some(dir), Some(cmd)) => {
                        let key = (PathBuf::from(dir), Arc::<str>::from(cmd.as_str()));
                        clock.latest.entry(key.clone())
                            .and_modify(|latest| *latest = (*latest).max(item.start))
                            .or_insert(item.start);
                        Some(key)
                    }
                    _ => None,
                };
                let action = item.action.as_ref().map(|action| match action {
                    goal::PersistedActionReceipt::Deleted => ActionReceipt::Deleted,
                    goal::PersistedActionReceipt::Renamed { from, to, saved_files } => {
                        ActionReceipt::Renamed {
                            from: from.clone(),
                            to: to.clone(),
                            saved_files: *saved_files,
                        }
                    }
                    goal::PersistedActionReceipt::Diagnostics { refreshed, errors, warnings } => {
                        ActionReceipt::Diagnostics {
                            refreshed: *refreshed,
                            errors: *errors,
                            warnings: *warnings,
                        }
                    }
                    goal::PersistedActionReceipt::Edited { added, removed } => {
                        ActionReceipt::Edited {
                            added: *added,
                            removed: *removed,
                        }
                    }
                });
                let terminal = item.terminal.as_ref().map(|status| TerminalStatus {
                    exit_code: status.exit_code,
                    signalled: status.signalled,
                    timed_out: status.timed_out,
                    cancelled: status.cancelled,
                    truncated: status.truncated,
                    selected_lines: status.selected_lines,
                });
                let receipt = Arc::new(Mutex::new(Receipt {
                    children: Vec::new(),
                    failed: item.failed,
                    action,
                    scope,
                    run,
                    start: item.start,
                    end: item.end,
                    terminal,
                }));
                index.receipts.insert(
                    (
                        item.message,
                        item.owner.clone(),
                        LanguageModelToolUseId::from(item.tool_use_id.clone()),
                    ),
                    receipt,
                );
            }
        }
        index
    }

    pub(super) fn shift_for_insertion(&mut self, position: usize) {
        self.interrupt();
        if let Some(start) = &mut self.start
            && position <= *start
        {
            *start += 1;
        }
        if position <= self.scanned {
            self.scanned += 1;
        }
        if position < self.reviewed {
            self.reviewed += 1;
        }
        for (message, _) in &mut self.owners {
            if *message >= position {
                *message += 1;
            }
        }
        for source in &mut self.sources {
            if source.message >= position {
                source.message += 1;
            }
        }
        let shifted = self
            .receipts
            .drain()
            .map(|((message, owner, id), receipt)| {
                let message = if message >= position { message + 1 } else { message };
                ((message, owner, id), receipt)
            })
            .collect();
        self.receipts = shifted;
    }

    pub(super) fn track(
        &mut self, project: &Entity<Project>, message: usize, owner: ClientUserMessageId,
        id: LanguageModelToolUseId, name: &str, scope: Option<ProjectPath>, cx: &mut Context<Thread>,
    ) -> Tracking {
        self.observe(project, cx);
        let tracking = Tracking::start(&self.clock, name, scope);
        self.receipts.insert((message, owner, id), tracking.receipt.clone());
        tracking
    }

    pub(super) fn interrupt(&mut self) {
        self.cancel.take();
        self.clock.lock().watching.clear();
    }

    pub(super) fn rewind(&mut self, from: usize) {
        if self.start.is_some_and(|start| from <= start) {
            *self = Self::default();
            return;
        }
        self.receipts.retain(|(message, _, _), _| *message < from);
        if from < self.reviewed {
            self.reviewed = 0;
            self.reviewed_change = 0;
        }
        self.reindex_from(from);
    }

    // A late result replaces one frozen message without removing any later tool calls.
    pub(super) fn reindex_from(&mut self, from: usize) {
        if self.start.is_some_and(|start| from < start) { return; }
        self.interrupt();
        self.scanned = self.scanned.min(from);
        self.owners.truncate(self.owners.partition_point(|(message, _)| *message < from));
        self.sources.truncate(self.sources.partition_point(|source| source.message < from));
        let retained = self.sources.len();
        self.instructions.truncate(self.instructions.partition_point(|number| *number < retained));
        self.recent_checks.retain(|number| *number < retained);
    }

    fn push_source(&mut self, message: usize, kind: SourceKind) {
        if matches!(&kind, SourceKind::Tool(tool) if tool.name.as_ref() == TerminalTool::NAME) {
            if self.recent_checks.len() == 12 { self.recent_checks.pop_front(); }
            self.recent_checks.push_back(self.sources.len());
        }
        self.sources.push(Source { message, kind });
    }

    fn update(&mut self, goal: &Goal, messages: &[Arc<Message>]) -> Result<()> {
        let anchor = goal.start.as_ref().context("旧目标缺少起点，请重新设置 /goal")?;
        if self.start.is_none() {
            let start = messages.iter().position(|message| {
                matches!(message.as_ref(), Message::User(user) if &user.id == anchor)
            }).context("目标起点已不在当前历史中，请重新设置 /goal")?;
            self.start = Some(start);
            self.scanned = start;
            if let Some(boundary) = &goal.reviewed
                && boundary.messages > start
                && let Some(prefix) = messages.get(..boundary.messages)
                && prefix.iter().rev().find_map(|item| match item.as_ref() {
                    Message::User(user) => Some(&user.id),
                    _ => None,
                }) == Some(&boundary.owner)
            {
                self.reviewed = boundary.messages;
            }
        }
        for (message, item) in messages.iter().enumerate().skip(self.scanned) {
            match item.as_ref() {
                Message::User(user) => {
                    self.owners.push((message, user.id.clone()));
                    for &index in &user.authored_text {
                        self.instructions.push(self.sources.len());
                        self.sources.push(Source {
                            message,
                            kind: SourceKind::Instruction(index),
                        });
                    }
                }
                Message::Agent(agent) => {
                    let (_, owner) = self.owners.last().cloned().context("目标消息缺少归属")?;
                    for (index, part) in agent.content.iter().enumerate() {
                        let kind = match part {
                            AgentMessageContent::Text(text) if agent.tool_results.is_empty() && !text.trim().is_empty() => SourceKind::Answer(index),
                            AgentMessageContent::ToolUse(call) => {
                                let Some(result) = agent.tool_results.get(&call.id) else { continue };
                                let receipt = self.receipts.get(&(message, owner.clone(), call.id.clone())).cloned();
                                if call.name.as_ref() == CodeModeTool::NAME && let Some(parent) = &receipt {
                                    for mut child in parent.lock().children.iter().cloned() {
                                        let Some(record) = &child.receipt else { continue };
                                        let record = record.lock();
                                        child.failed = record.failed || record.end.is_none();
                                        drop(record);
                                        self.push_source(message, SourceKind::Tool(child));
                                    }
                                }
                                SourceKind::Tool(ToolSource::new(call, result, receipt))
                            }
                            _ => continue,
                        };
                        self.push_source(message, kind);
                    }
                }
                Message::Resume | Message::Compaction(_) => {}
            }
        }
        self.scanned = messages.len();
        Ok(())
    }
}
