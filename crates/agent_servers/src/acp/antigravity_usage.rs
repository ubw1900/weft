use acp_thread::{
    AcpThread, CacheUsage, ContextBreakdown, ContextCategory, ContextCategoryKind,
    context_breakdown::{estimate_tokens, scale_to_total},
};
use agent_client_protocol::{v1::schema as acp_v1, v2::schema as acp_v2};
use collections::{HashMap, HashSet};
use gpui::{AsyncApp, Task, WeakEntity};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant},
};

const REFRESH_THROTTLE: Duration = Duration::from_millis(750);

const SYSTEM: usize = 0;
const TOOLS: usize = 1;
const RULES: usize = 2;
const SKILLS: usize = 3;
const MCP: usize = 4;
const CONVERSATION: usize = 5;
const CATEGORY_COUNT: usize = 6;

const CATEGORY_ORDER: [ContextCategoryKind; CATEGORY_COUNT] = [
    ContextCategoryKind::SystemPrompt,
    ContextCategoryKind::Tools,
    ContextCategoryKind::Rules,
    ContextCategoryKind::Skills,
    ContextCategoryKind::Mcp,
    ContextCategoryKind::Conversation,
];

#[derive(Clone, Copy, Default)]
struct FallbackCacheTotals {
    read: u64,
    write: u64,
    uncached: u64,
}

#[derive(Default)]
struct SessionUsageState {
    fallback_cache: FallbackCacheTotals,
    fallback_used_tokens: u64,
    last_refresh: Option<Instant>,
    refresh_task: Option<Task<()>>,
}

#[derive(Default)]
pub(super) struct AntigravityUsageTracker {
    enabled: bool,
    sessions: HashMap<acp_v2::SessionId, SessionUsageState>,
}

impl AntigravityUsageTracker {
    pub(super) fn enable(&mut self) {
        self.enabled = true;
    }

    pub(super) fn remove_session(&mut self, session_id: &acp_v2::SessionId) {
        self.sessions.remove(session_id);
    }

    pub(super) fn record_prompt_usage(
        &mut self,
        session_id: &acp_v2::SessionId,
        usage: &acp_v1::Usage,
    ) {
        if !self.enabled {
            return;
        }
        let read = usage.cached_read_tokens.unwrap_or(0);
        let write = usage.cached_write_tokens.unwrap_or(0);
        // ACP v1 `Usage.input_tokens` includes cached tokens.
        let uncached = usage.input_tokens.saturating_sub(read.saturating_add(write));
        let entry = self.sessions.entry(session_id.clone()).or_default();
        entry.fallback_cache.read = entry.fallback_cache.read.saturating_add(read);
        entry.fallback_cache.write = entry.fallback_cache.write.saturating_add(write);
        entry.fallback_cache.uncached = entry.fallback_cache.uncached.saturating_add(uncached);
        let turn_total = if usage.total_tokens > 0 {
            usage.total_tokens
        } else {
            usage.input_tokens.saturating_add(usage.output_tokens)
        };
        if turn_total > 0 {
            entry.fallback_used_tokens = turn_total;
        }
    }

    pub(super) fn schedule_refresh(
        tracker: &Rc<RefCell<Self>>,
        session_id: acp_v2::SessionId,
        thread: WeakEntity<AcpThread>,
        force: bool,
        cx: &mut AsyncApp,
    ) {
        let (fallback_cache, recorded_used_tokens) = {
            let mut state = tracker.borrow_mut();
            if !state.enabled {
                return;
            }
            let session = state.sessions.entry(session_id.clone()).or_default();
            if !force
                && session
                    .last_refresh
                    .is_some_and(|last| last.elapsed() < REFRESH_THROTTLE)
            {
                return;
            }
            session.last_refresh = Some(Instant::now());
            (session.fallback_cache, session.fallback_used_tokens)
        };

        let existing_usage = thread
            .read_with(cx, |thread, _| {
                thread
                    .token_usage()
                    .map(|usage| (usage.used_tokens, usage.max_tokens))
            })
            .ok()
            .flatten()
            .unwrap_or((0, 0));
        let fallback_used_tokens = if existing_usage.0 > 0 {
            existing_usage.0
        } else {
            recorded_used_tokens
        };

        let session_id_str = session_id.0.to_string();
        let background = cx.background_executor().spawn(async move {
            read_session_breakdown(
                &session_id_str,
                fallback_used_tokens,
                existing_usage.1,
                fallback_cache,
            )
        });

        let task = cx.spawn({
            let thread = thread.clone();
            async move |cx| {
                let Some(breakdown) = background.await else {
                    return;
                };
                if let Some(thread) = thread.upgrade() {
                    thread.update(cx, |thread, cx| {
                        thread.update_context_breakdown(Some(breakdown), cx);
                    });
                }
            }
        });

        let mut state = tracker.borrow_mut();
        if let Some(session) = state.sessions.get_mut(&session_id) {
            session.refresh_task = Some(task);
        }
    }
}

fn read_session_breakdown(
    session_id: &str,
    fallback_used_tokens: u64,
    fallback_max_tokens: u64,
    fallback_cache: FallbackCacheTotals,
) -> Option<ContextBreakdown> {
    if let Some(path) = find_conversation_db_path(session_id) {
        if let Some(breakdown) = read_breakdown_from_db(
            &path,
            fallback_used_tokens,
            fallback_max_tokens,
            fallback_cache,
        ) {
            return Some(breakdown);
        }
    }

    let cache = CacheUsage::from_counts(
        fallback_cache.read,
        fallback_cache.write,
        fallback_cache.uncached,
    );
    if fallback_used_tokens == 0 && fallback_max_tokens == 0 && cache.basis_points.is_none() {
        return None;
    }

    let categories = CATEGORY_ORDER
        .into_iter()
        .map(|kind| ContextCategory {
            kind,
            tokens: if kind == ContextCategoryKind::Conversation {
                fallback_used_tokens
            } else {
                0
            },
        })
        .collect();

    Some(ContextBreakdown {
        used_tokens: fallback_used_tokens,
        max_tokens: fallback_max_tokens,
        categories,
        cache,
    })
}

fn is_valid_session_uuid(session_id: &str) -> bool {
    uuid::Uuid::parse_str(session_id).is_ok()
}

fn find_conversation_db_path(session_id: &str) -> Option<PathBuf> {
    if !is_valid_session_uuid(session_id) {
        return None;
    }
    let filename = format!("{session_id}.db");

    if let Ok(custom_dir) = std::env::var("ANTIGRAVITY_CONVERSATIONS_DIR") {
        let candidate = PathBuf::from(custom_dir).join(&filename);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    let gemini_dir = util::paths::home_dir().join(".gemini");
    for product_dir in ["antigravity-acp", "antigravity-cli", "antigravity"] {
        let candidate = gemini_dir
            .join(product_dir)
            .join("conversations")
            .join(&filename);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    None
}

fn read_breakdown_from_db(
    path: &Path,
    fallback_used_tokens: u64,
    fallback_max_tokens: u64,
    fallback_cache: FallbackCacheTotals,
) -> Option<ContextBreakdown> {
    let uri = path.to_str()?;
    let connection = sqlez::connection::Connection::open_readonly(uri).ok()?;
    let mut query = connection
        .select::<Vec<u8>>("SELECT data FROM gen_metadata ORDER BY idx ASC")
        .ok()?;
    let rows = query().ok()?;
    if rows.is_empty() {
        return None;
    }

    let steps: Vec<DecodedStep> = rows
        .iter()
        .filter_map(|blob| decode_generator_metadata(blob))
        .collect();
    if steps.is_empty() {
        return None;
    }

    build_breakdown_from_steps(
        &steps,
        fallback_used_tokens,
        fallback_max_tokens,
        fallback_cache,
    )
}

#[derive(Default)]
struct StepUsage {
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    thinking_output_tokens: u64,
    response_output_tokens: u64,
}

impl StepUsage {
    fn prompt_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.cache_read_tokens)
    }

    fn effective_output_tokens(&self) -> u64 {
        if self.output_tokens > 0 {
            self.output_tokens
        } else {
            self.thinking_output_tokens
                .saturating_add(self.response_output_tokens)
        }
    }

    fn total_context_tokens(&self) -> u64 {
        self.prompt_tokens()
            .saturating_add(self.effective_output_tokens())
    }
}

struct TokenGroupChild {
    name: String,
    token_type: u32,
    num_tokens: u64,
}

struct TopTokenGroup {
    name: String,
    token_type: u32,
    num_tokens: u64,
    children: Vec<TokenGroupChild>,
}

struct ToolDef {
    name: String,
    description: String,
    json_schema: String,
    server_name: String,
}

struct PromptSection {
    title: String,
    content: String,
    token_type: u32,
}

#[derive(Default)]
struct DecodedStep {
    usage: StepUsage,
    estimated_tokens_used: u64,
    max_context_tokens: u64,
    groups: Vec<TopTokenGroup>,
    tools: Vec<ToolDef>,
    prompt_sections: Vec<PromptSection>,
}

fn build_breakdown_from_steps(
    steps: &[DecodedStep],
    fallback_used_tokens: u64,
    fallback_max_tokens: u64,
    fallback_cache: FallbackCacheTotals,
) -> Option<ContextBreakdown> {
    let mut total_read = 0_u64;
    let mut total_uncached = 0_u64;
    let mut max_tokens = 0_u64;
    let mut latest_billed_context = 0_u64;

    for step in steps {
        total_read = total_read.saturating_add(step.usage.cache_read_tokens);
        total_uncached = total_uncached.saturating_add(step.usage.input_tokens);
        if step.max_context_tokens > 0 {
            max_tokens = step.max_context_tokens;
        }
        let step_context = step.usage.total_context_tokens();
        if step_context > 0 {
            latest_billed_context = step_context;
        }
    }

    if max_tokens == 0 {
        max_tokens = fallback_max_tokens;
    }

    let cache = if total_read > 0 || total_uncached > 0 {
        CacheUsage::from_counts(total_read, fallback_cache.write, total_uncached)
    } else {
        CacheUsage::from_counts(
            fallback_cache.read,
            fallback_cache.write,
            fallback_cache.uncached,
        )
    };

    let latest = steps.last()?;
    let latest_prompt = latest.usage.prompt_tokens();
    let latest_output = latest.usage.effective_output_tokens();

    let (used_tokens, prompt_target, append_output) = if latest_prompt > 0 {
        (
            latest_prompt.saturating_add(latest_output),
            latest_prompt,
            latest_output,
        )
    } else if latest.estimated_tokens_used > 0 {
        (latest.estimated_tokens_used, latest.estimated_tokens_used, 0)
    } else if latest_billed_context > 0 {
        (latest_billed_context, latest_billed_context, 0)
    } else {
        (fallback_used_tokens, fallback_used_tokens, 0)
    };

    if used_tokens == 0 && max_tokens == 0 && cache.basis_points.is_none() {
        return None;
    }

    let mut counts = [0_u64; CATEGORY_COUNT];

    if let Some(mut raw_full) = extract_full_group_breakdown(latest) {
        scale_to_total(&mut raw_full, prompt_target);
        raw_full[CONVERSATION] = raw_full[CONVERSATION].saturating_add(append_output);
        counts = raw_full;
    } else {
        let mut static_estimates = estimate_static_from_sources(latest).or_else(|| {
            steps.iter().rev().skip(1).find_map(|step| {
                extract_full_group_breakdown(step)
                    .map(|full| [full[SYSTEM], full[TOOLS], full[RULES], full[SKILLS], full[MCP]])
                    .or_else(|| estimate_static_from_sources(step))
            })
        });

        if let Some(static_counts) = &mut static_estimates {
            let static_sum: u64 = static_counts.iter().copied().sum();
            if static_sum > prompt_target {
                scale_to_total(static_counts, prompt_target);
            }
            counts[..5].copy_from_slice(static_counts);
            let assigned_static: u64 = counts[..5].iter().copied().sum();
            counts[CONVERSATION] = used_tokens.saturating_sub(assigned_static);
        } else {
            counts[CONVERSATION] = used_tokens;
        }
    }

    let categories = CATEGORY_ORDER
        .into_iter()
        .enumerate()
        .map(|(index, kind)| ContextCategory {
            kind,
            tokens: counts[index],
        })
        .collect();

    Some(ContextBreakdown {
        used_tokens,
        max_tokens,
        categories,
        cache,
    })
}

fn is_mcp_tool_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("mcp_")
        || matches!(
            lower.as_str(),
            "call_mcp_tool" | "list_resources" | "read_resource"
        )
}

fn classify_system_section_name(name: &str) -> usize {
    let lower = name.to_ascii_lowercase();
    if lower == "user_rules" || lower == "rules" || lower.contains("rule") {
        RULES
    } else if lower == "skills" || lower == "skill" || lower.contains("skill") {
        SKILLS
    } else if lower == "mcp_servers" || lower == "mcp_tools" || lower.contains("mcp") {
        MCP
    } else {
        SYSTEM
    }
}

fn extract_full_group_breakdown(step: &DecodedStep) -> Option<[u64; CATEGORY_COUNT]> {
    if step.groups.is_empty() {
        return None;
    }

    let mcp_tool_names: HashSet<&str> = step
        .tools
        .iter()
        .filter(|tool| !tool.server_name.is_empty() || is_mcp_tool_name(&tool.name))
        .map(|tool| tool.name.as_str())
        .collect();

    let mut counts = [0_u64; CATEGORY_COUNT];
    let mut has_static_group = false;

    for group in &step.groups {
        match group.token_type {
            // Unspecified (e.g. `identity`) or System Prompt
            0 | 1 => {
                has_static_group = true;
                if group.children.is_empty() {
                    let bucket = classify_system_section_name(&group.name);
                    counts[bucket] = counts[bucket].saturating_add(group.num_tokens);
                } else {
                    let mut child_sum = 0_u64;
                    for child in &group.children {
                        let bucket = match child.token_type {
                            3 => RULES,
                            4 => MCP,
                            5 => SKILLS,
                            6 | 7 => CONVERSATION,
                            _ => classify_system_section_name(&child.name),
                        };
                        counts[bucket] = counts[bucket].saturating_add(child.num_tokens);
                        child_sum = child_sum.saturating_add(child.num_tokens);
                    }
                    if group.num_tokens > child_sum {
                        counts[SYSTEM] =
                            counts[SYSTEM].saturating_add(group.num_tokens - child_sum);
                    }
                }
            }
            // Tools
            2 => {
                has_static_group = true;
                if group.children.is_empty() {
                    counts[TOOLS] = counts[TOOLS].saturating_add(group.num_tokens);
                } else {
                    let mut child_sum = 0_u64;
                    for child in &group.children {
                        let bucket = if child.token_type == 4
                            || mcp_tool_names.contains(child.name.as_str())
                            || is_mcp_tool_name(&child.name)
                        {
                            MCP
                        } else {
                            TOOLS
                        };
                        counts[bucket] = counts[bucket].saturating_add(child.num_tokens);
                        child_sum = child_sum.saturating_add(child.num_tokens);
                    }
                    if group.num_tokens > child_sum {
                        counts[TOOLS] = counts[TOOLS].saturating_add(group.num_tokens - child_sum);
                    }
                }
            }
            // Rules
            3 => {
                has_static_group = true;
                counts[RULES] = counts[RULES].saturating_add(group.num_tokens);
            }
            // MCP Tools
            4 => {
                has_static_group = true;
                counts[MCP] = counts[MCP].saturating_add(group.num_tokens);
            }
            // Skills
            5 => {
                has_static_group = true;
                counts[SKILLS] = counts[SKILLS].saturating_add(group.num_tokens);
            }
            // Subagents / Chat Messages
            6 | 7 => {
                counts[CONVERSATION] = counts[CONVERSATION].saturating_add(group.num_tokens);
            }
            // Workflows / Plugins / Flows
            _ => {
                has_static_group = true;
                counts[SYSTEM] = counts[SYSTEM].saturating_add(group.num_tokens);
            }
        }
    }

    if !has_static_group || counts.iter().copied().sum::<u64>() == 0 {
        return None;
    }

    Some(counts)
}

fn estimate_static_from_sources(step: &DecodedStep) -> Option<[u64; 5]> {
    if step.prompt_sections.is_empty() && step.tools.is_empty() {
        return None;
    }

    let mut counts = [0_u64; 5];

    for section in &step.prompt_sections {
        let bucket = match section.token_type {
            3 => RULES,
            4 => MCP,
            5 => SKILLS,
            _ => classify_system_section_name(&section.title),
        };
        let tokens = estimate_tokens([section.content.as_str()]);
        counts[bucket] = counts[bucket].saturating_add(tokens);
    }

    for tool in &step.tools {
        let bucket = if !tool.server_name.is_empty() || is_mcp_tool_name(&tool.name) {
            MCP
        } else {
            TOOLS
        };
        let tokens = estimate_tokens([
            tool.name.as_str(),
            tool.description.as_str(),
            tool.json_schema.as_str(),
        ]);
        counts[bucket] = counts[bucket].saturating_add(tokens);
    }

    if counts.iter().copied().sum::<u64>() == 0 {
        return None;
    }

    Some(counts)
}

// ---------------------------------------------------------------------------
// Minimal Protobuf wire decoder for Antigravity `gen_metadata` blobs
// ---------------------------------------------------------------------------

struct ProtoCursor<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> ProtoCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn is_eof(&self) -> bool {
        self.offset >= self.bytes.len()
    }

    fn read_varint(&mut self) -> Option<u64> {
        let mut value = 0_u64;
        let mut shift = 0_u32;
        while shift < 64 {
            let byte = *self.bytes.get(self.offset)?;
            self.offset += 1;
            value |= ((byte & 0x7f) as u64) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
            shift += 7;
        }
        // Handle 10-byte negative int64/varint continuation byte.
        let byte = *self.bytes.get(self.offset)?;
        self.offset += 1;
        if byte & 0x80 == 0 {
            Some(value)
        } else {
            None
        }
    }

    fn read_tag(&mut self) -> Option<(u32, u8)> {
        let tag = self.read_varint()?;
        let field_number = u32::try_from(tag >> 3).ok()?;
        let wire_type = (tag & 7) as u8;
        if field_number == 0 {
            return None;
        }
        Some((field_number, wire_type))
    }

    fn read_bytes(&mut self) -> Option<&'a [u8]> {
        let length = usize::try_from(self.read_varint()?).ok()?;
        let end = self.offset.checked_add(length)?;
        let slice = self.bytes.get(self.offset..end)?;
        self.offset = end;
        Some(slice)
    }

    fn read_string(&mut self) -> Option<String> {
        let slice = self.read_bytes()?;
        Some(String::from_utf8_lossy(slice).into_owned())
    }

    fn skip_field(&mut self, wire_type: u8) -> Option<()> {
        match wire_type {
            0 => {
                self.read_varint()?;
                Some(())
            }
            1 => {
                let end = self.offset.checked_add(8)?;
                if end > self.bytes.len() {
                    return None;
                }
                self.offset = end;
                Some(())
            }
            2 => {
                self.read_bytes()?;
                Some(())
            }
            5 => {
                let end = self.offset.checked_add(4)?;
                if end > self.bytes.len() {
                    return None;
                }
                self.offset = end;
                Some(())
            }
            _ => None,
        }
    }
}

fn decode_generator_metadata(blob: &[u8]) -> Option<DecodedStep> {
    let mut cursor = ProtoCursor::new(blob);
    while !cursor.is_eof() {
        let (field_number, wire_type) = cursor.read_tag()?;
        if field_number == 1 && wire_type == 2 {
            let chat_bytes = cursor.read_bytes()?;
            return Some(decode_chat_model_metadata(chat_bytes));
        }
        cursor.skip_field(wire_type)?;
    }
    None
}

fn decode_chat_model_metadata(bytes: &[u8]) -> DecodedStep {
    let mut step = DecodedStep::default();
    let mut cursor = ProtoCursor::new(bytes);

    while !cursor.is_eof() {
        let Some((field_number, wire_type)) = cursor.read_tag() else {
            break;
        };
        match (field_number, wire_type) {
            (4, 2) => {
                if let Some(usage_bytes) = cursor.read_bytes() {
                    step.usage = decode_model_usage(usage_bytes);
                }
            }
            (8, 2) => {
                if let Some(tool_bytes) = cursor.read_bytes() {
                    step.tools.push(decode_tool_def(tool_bytes));
                }
            }
            (9, 2) => {
                if let Some(chat_start_bytes) = cursor.read_bytes() {
                    decode_chat_start_metadata(chat_start_bytes, &mut step);
                }
            }
            (16, 2) => {
                if let Some(section_bytes) = cursor.read_bytes() {
                    step.prompt_sections
                        .push(decode_prompt_section(section_bytes));
                }
            }
            _ => {
                if cursor.skip_field(wire_type).is_none() {
                    break;
                }
            }
        }
    }

    step
}

fn decode_model_usage(bytes: &[u8]) -> StepUsage {
    let mut usage = StepUsage::default();
    let mut cursor = ProtoCursor::new(bytes);

    while !cursor.is_eof() {
        let Some((field_number, wire_type)) = cursor.read_tag() else {
            break;
        };
        match (field_number, wire_type) {
            (2, 0) => {
                if let Some(value) = cursor.read_varint() {
                    usage.input_tokens = value;
                }
            }
            (3, 0) => {
                if let Some(value) = cursor.read_varint() {
                    usage.output_tokens = value;
                }
            }
            (5, 0) => {
                if let Some(value) = cursor.read_varint() {
                    usage.cache_read_tokens = value;
                }
            }
            (9, 0) => {
                if let Some(value) = cursor.read_varint() {
                    usage.thinking_output_tokens = value;
                }
            }
            (10, 0) => {
                if let Some(value) = cursor.read_varint() {
                    usage.response_output_tokens = value;
                }
            }
            _ => {
                if cursor.skip_field(wire_type).is_none() {
                    break;
                }
            }
        }
    }

    usage
}

fn decode_chat_start_metadata(bytes: &[u8], step: &mut DecodedStep) {
    let mut cursor = ProtoCursor::new(bytes);
    while !cursor.is_eof() {
        let Some((field_number, wire_type)) = cursor.read_tag() else {
            break;
        };
        if field_number == 10 && wire_type == 2 {
            if let Some(ctx_bytes) = cursor.read_bytes() {
                decode_context_window_metadata(ctx_bytes, step);
            }
        } else if cursor.skip_field(wire_type).is_none() {
            break;
        }
    }
}

fn decode_context_window_metadata(bytes: &[u8], step: &mut DecodedStep) {
    let mut cursor = ProtoCursor::new(bytes);
    while !cursor.is_eof() {
        let Some((field_number, wire_type)) = cursor.read_tag() else {
            break;
        };
        match (field_number, wire_type) {
            (1, 0) => {
                if let Some(value) = cursor.read_varint() {
                    step.estimated_tokens_used = value;
                }
            }
            (3, 2) => {
                if let Some(breakdown_bytes) = cursor.read_bytes() {
                    decode_token_breakdown(breakdown_bytes, &mut step.groups);
                }
            }
            (4, 0) => {
                if let Some(value) = cursor.read_varint() {
                    step.max_context_tokens = value;
                }
            }
            _ => {
                if cursor.skip_field(wire_type).is_none() {
                    break;
                }
            }
        }
    }
}

fn decode_token_breakdown(bytes: &[u8], groups: &mut Vec<TopTokenGroup>) {
    let mut cursor = ProtoCursor::new(bytes);
    while !cursor.is_eof() {
        let Some((field_number, wire_type)) = cursor.read_tag() else {
            break;
        };
        if field_number == 1 && wire_type == 2 {
            if let Some(group_bytes) = cursor.read_bytes() {
                groups.push(decode_top_token_group(group_bytes));
            }
        } else if cursor.skip_field(wire_type).is_none() {
            break;
        }
    }
}

fn decode_top_token_group(bytes: &[u8]) -> TopTokenGroup {
    let mut name = String::new();
    let mut token_type = 0_u32;
    let mut num_tokens = 0_u64;
    let mut children = Vec::new();
    let mut cursor = ProtoCursor::new(bytes);

    while !cursor.is_eof() {
        let Some((field_number, wire_type)) = cursor.read_tag() else {
            break;
        };
        match (field_number, wire_type) {
            (1, 2) => {
                if let Some(value) = cursor.read_string() {
                    name = value;
                }
            }
            (2, 0) => {
                if let Some(value) = cursor.read_varint() {
                    token_type = value as u32;
                }
            }
            (4, 0) => {
                if let Some(value) = cursor.read_varint() {
                    num_tokens = value;
                }
            }
            (5, 2) => {
                if let Some(child_bytes) = cursor.read_bytes() {
                    children.push(decode_child_token_group(child_bytes));
                }
            }
            _ => {
                if cursor.skip_field(wire_type).is_none() {
                    break;
                }
            }
        }
    }

    TopTokenGroup {
        name,
        token_type,
        num_tokens,
        children,
    }
}

fn decode_child_token_group(bytes: &[u8]) -> TokenGroupChild {
    let mut name = String::new();
    let mut token_type = 0_u32;
    let mut num_tokens = 0_u64;
    let mut cursor = ProtoCursor::new(bytes);

    while !cursor.is_eof() {
        let Some((field_number, wire_type)) = cursor.read_tag() else {
            break;
        };
        match (field_number, wire_type) {
            (1, 2) => {
                if let Some(value) = cursor.read_string() {
                    name = value;
                }
            }
            (2, 0) => {
                if let Some(value) = cursor.read_varint() {
                    token_type = value as u32;
                }
            }
            (3 | 4, 0) => {
                if let Some(value) = cursor.read_varint() {
                    num_tokens = value;
                }
            }
            _ => {
                if cursor.skip_field(wire_type).is_none() {
                    break;
                }
            }
        }
    }

    TokenGroupChild {
        name,
        token_type,
        num_tokens,
    }
}

fn decode_tool_def(bytes: &[u8]) -> ToolDef {
    let mut name = String::new();
    let mut description = String::new();
    let mut json_schema = String::new();
    let mut server_name = String::new();
    let mut cursor = ProtoCursor::new(bytes);

    while !cursor.is_eof() {
        let Some((field_number, wire_type)) = cursor.read_tag() else {
            break;
        };
        match (field_number, wire_type) {
            (1, 2) => {
                if let Some(value) = cursor.read_string() {
                    name = value;
                }
            }
            (2, 2) => {
                if let Some(value) = cursor.read_string() {
                    description = value;
                }
            }
            (3, 2) => {
                if let Some(value) = cursor.read_string() {
                    json_schema = value;
                }
            }
            (6, 2) => {
                if let Some(value) = cursor.read_string() {
                    server_name = value;
                }
            }
            _ => {
                if cursor.skip_field(wire_type).is_none() {
                    break;
                }
            }
        }
    }

    ToolDef {
        name,
        description,
        json_schema,
        server_name,
    }
}

fn decode_prompt_section(bytes: &[u8]) -> PromptSection {
    let mut title = String::new();
    let mut content = String::new();
    let mut token_type = 0_u32;
    let mut cursor = ProtoCursor::new(bytes);

    while !cursor.is_eof() {
        let Some((field_number, wire_type)) = cursor.read_tag() else {
            break;
        };
        match (field_number, wire_type) {
            (1, 2) => {
                if let Some(value) = cursor.read_string() {
                    title = value;
                }
            }
            (2, 2) => {
                if let Some(value) = cursor.read_string() {
                    content = value;
                }
            }
            (6, 0) => {
                if let Some(value) = cursor.read_varint() {
                    token_type = value as u32;
                }
            }
            _ => {
                if cursor.skip_field(wire_type).is_none() {
                    break;
                }
            }
        }
    }

    PromptSection {
        title,
        content,
        token_type,
    }
}
