use super::{
    AcpDebugLog,
    weft_mcp::{Bridge, EmbeddedAntigravitySnapshot, ToolCatalog},
};
use acp_thread::{
    AcpThread, CacheUsage, ContextBreakdown, ContextCategory, ContextCategoryKind,
    context_breakdown::{estimate_tokens, scale_to_total},
};
use agent_client_protocol::{v1::schema as acp_v1, v2::schema as acp_v2};
use anyhow::{Context as _, Result};
use collections::{HashMap, HashSet, VecDeque};
use futures::{FutureExt as _, channel::oneshot};
use gpui::{AppContext as _, AsyncApp, FutureExt as _, Task, WeakEntity};
use language_model::{AcpGeneration, AcpUsage, AcpUsageSource, ModelCall, ModelCallStatus, TokenUsage};
use language_models::model_pricing::ModelPricing;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sqlez::{connection::Connection, statement::Statement};
use std::{
    cell::{Cell, RefCell},
    fs::Metadata,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::{Arc, Mutex},
    time::Duration,
};
use util::ResultExt as _;

const STREAM_REFRESH_INTERVAL: Duration = Duration::from_millis(250);
const GENERATION_MIN_INTERVAL: Duration = Duration::from_secs(1);
const GENERATION_FALLBACK: Duration = Duration::from_secs(15);
const RECHECK_AFTER_CHANGED_TURNS: u8 = 64;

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

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Refresh {
    Streaming,
    Settled,
    Rebuild,
}

#[derive(Default)]
struct SessionUsageState {
    fallback_cache: FallbackCacheTotals,
    fallback_used_tokens: u64,
    refresh_task: Option<Task<()>>,
    pending: Option<Refresh>,
    waiting: bool,
    deleting: bool,
    bridge: Weak<Bridge>,
    last_diagnostics: Option<(u64, [u8; 32])>,
}

pub(super) struct AntigravityUsageTracker {
    sessions: HashMap<acp_v2::SessionId, SessionUsageState>,
    debug_log: AcpDebugLog,
}

pub(super) fn prompt_total_tokens(usage: &acp_v1::Usage) -> u64 {
    if usage.total_tokens > 0 {
        return usage.total_tokens;
    }
    // Antigravity reports uncached input and cache counters separately in session/prompt.
    let cached = AcpUsageSource::Prompt
        .cached_input_tokens(usage.cached_read_tokens, usage.cached_write_tokens);
    usage
        .input_tokens
        .saturating_add(cached)
        .saturating_add(usage.output_tokens)
}

impl AntigravityUsageTracker {
    pub(super) fn new(debug_log: AcpDebugLog) -> Self {
        Self {
            sessions: HashMap::default(),
            debug_log,
        }
    }

    pub(super) fn bind_bridge(&mut self, session_id: &acp_v2::SessionId, bridge: &Rc<Bridge>) {
        self.sessions.insert(
            session_id.clone(),
            SessionUsageState {
                bridge: Rc::downgrade(bridge),
                ..Default::default()
            },
        );
    }

    pub(super) fn remove_session(&mut self, session_id: &acp_v2::SessionId) {
        self.sessions.remove(session_id);
    }

    pub(super) fn clear(&mut self) {
        self.sessions.clear();
    }

    pub(super) fn pause_for_delete(
        &mut self,
        session_id: &acp_v2::SessionId,
        cx: &AsyncApp,
    ) -> Option<Task<()>> {
        let session = self.sessions.get_mut(session_id)?;
        session.deleting = true;
        session.pending = None;
        session.waiting = false;
        session.refresh_task.take();
        let database = session.bridge.upgrade()?.monitor.database.take();
        // Wait for any SQLite statement on the worker, not on the UI thread. Old
        // generation watchers must not reopen the file while Windows is deleting it.
        Some(cx.background_executor().spawn(async move {
            let mut database = database.lock().unwrap_or_else(|error| error.into_inner());
            database.closed = true;
            database.reader.take();
        }))
    }

    pub(super) fn resume_after_delete_error(&mut self, session_id: &acp_v2::SessionId) {
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.deleting = false;
        }
    }

    pub(super) fn record_prompt_usage(
        &mut self,
        session_id: &acp_v2::SessionId,
        usage: &acp_v1::Usage,
    ) {
        let read = usage.cached_read_tokens.unwrap_or(0);
        let write = usage.cached_write_tokens.unwrap_or(0);
        let Some(entry) = self.sessions.get_mut(session_id) else {
            return;
        };
        entry.fallback_cache.read = entry.fallback_cache.read.saturating_add(read);
        entry.fallback_cache.write = entry.fallback_cache.write.saturating_add(write);
        entry.fallback_cache.uncached = entry
            .fallback_cache
            .uncached
            .saturating_add(usage.input_tokens);
        let turn_total = prompt_total_tokens(usage);
        if turn_total > 0 {
            entry.fallback_used_tokens = turn_total;
        }
    }

    pub(super) fn schedule_refresh(
        tracker: &Rc<RefCell<Self>>,
        session_id: acp_v2::SessionId,
        thread: WeakEntity<AcpThread>,
        refresh: Refresh,
        cx: &mut AsyncApp,
    ) {
        let mut state = tracker.borrow_mut();
        let Some(session) = state.sessions.get_mut(&session_id) else {
            return;
        };
        if session.deleting {
            return;
        }
        session.pending = session.pending.max(Some(refresh));
        if session.refresh_task.is_some() && (!session.waiting || refresh == Refresh::Streaming) {
            return;
        }
        // A final update can replace the delay, but must not cancel a read that owns the connection.
        session.waiting = refresh == Refresh::Streaming;
        let binding = session.bridge.clone();
        let tracker = Rc::downgrade(tracker);
        session.refresh_task = Some(cx.spawn(async move |cx| {
            let mut delay = refresh == Refresh::Streaming;
            loop {
                if delay {
                    cx.background_executor()
                        .timer(STREAM_REFRESH_INTERVAL)
                        .await;
                }
                let (refresh, database, capture) = {
                    let Some(tracker) = tracker.upgrade() else {
                        return;
                    };
                    let mut state = tracker.borrow_mut();
                    let capture = state.debug_log.capture_generation();
                    let Some(session) = state.sessions.get_mut(&session_id) else {
                        return;
                    };
                    if session.deleting || !session.bridge.ptr_eq(&binding) {
                        return;
                    }
                    session.waiting = false;
                    let Some(refresh) = session.pending.take() else {
                        return;
                    };
                    let Some(bridge) = session.bridge.upgrade() else { return };
                    let database = bridge.monitor.database.borrow().clone();
                    (refresh, database, capture)
                };
                let id = session_id.0.to_string();
                let (totals, declarations) = cx
                    .background_executor()
                    .spawn(async move {
                        let mut database = database.lock().unwrap_or_else(|error| error.into_inner());
                        refresh_database(&id, &mut database, refresh, capture)
                    })
                    .await;

                let Some(owner) = tracker.upgrade() else {
                    return;
                };
                let mut state = owner.borrow_mut();
                let Self {
                    sessions,
                    debug_log,
                } = &mut *state;
                let Some(session) = sessions.get_mut(&session_id) else {
                    return;
                };
                if session.deleting || !session.bridge.ptr_eq(&binding) {
                    return;
                }
                if let Some(bridge) = session.bridge.upgrade() {
                    bridge.monitor.notify();
                }
                if let Some(generation) = capture
                    && debug_log.capture_generation() == Some(generation)
                    && let Some(bridge) = session.bridge.upgrade()
                    && let Some(catalog) = bridge.catalog.get()
                    && let Some(declarations) = declarations
                {
                    let diagnostics = tool_diagnostics(&session_id, catalog, declarations);
                    let encoded = diagnostics.to_string();
                    let digest: [u8; 32] = Sha256::digest(encoded.as_bytes()).into();
                    let fingerprint = (generation, digest);
                    if session.last_diagnostics != Some(fingerprint) {
                        debug_log.record_local("weft/mcpTools", diagnostics, encoded.len());
                        session.last_diagnostics = Some(fingerprint);
                    }
                }
                if session.pending > Some(Refresh::Streaming) {
                    delay = false;
                    continue;
                }
                // A continuous stream must not starve the breakdown or let an older read
                // overwrite the token counts reported while it was in flight.
                let newer_report = session.pending.is_some();
                session.waiting = newer_report;
                if !newer_report {
                    session.refresh_task.take();
                }
                let fallback_cache = session.fallback_cache;
                let fallback_used = session.fallback_used_tokens;
                drop(state);
                if let Some(thread) = thread.upgrade() {
                    let (breakdown, changed) = thread.read_with(cx, |thread, _| {
                        let (used, max) = thread
                            .token_usage()
                            .map(|usage| (usage.used_tokens, usage.max_tokens))
                            .unwrap_or_default();
                        let fallback = if used > 0 { used } else { fallback_used };
                        let breakdown =
                            build_breakdown(totals, fallback, max, fallback_cache, newer_report);
                        // ACP can update the headline numbers independently of the breakdown.
                        let changed = thread.context_breakdown() != breakdown.as_ref()
                            || breakdown.as_ref().is_some_and(|value| {
                                (value.used_tokens > 0 && value.used_tokens != used)
                                    || (value.max_tokens > 0 && value.max_tokens != max)
                            });
                        (breakdown, changed)
                    });
                    if changed {
                        thread.update(cx, |thread, cx| {
                            thread.update_context_breakdown(breakdown, cx)
                        });
                    }
                }
                if !newer_report {
                    return;
                }
                delay = true;
            }
        }));
    }
}

pub(super) fn conversation_path(session_id: &str) -> Option<PathBuf> {
    uuid::Uuid::parse_str(session_id).ok()?;
    Some(
        crate::antigravity::home()
            .join("antigravity-cli/conversations")
            .join(format!("{session_id}.db")),
    )
}

impl EmbeddedAntigravitySnapshot {
    pub async fn saved_usage(
        &self,
        contexts: Vec<u64>,
        saved_model: &str,
        cx: &mut AsyncApp,
    ) -> Result<(u64, Vec<(TokenUsage, Option<f64>)>)> {
        let prices = cx.update(|cx| cx.try_global::<ModelPricing>().cloned().unwrap_or_default());
        let session = self.clone();
        let saved_model = saved_model.to_owned();
        cx.background_spawn(async move { session.read_saved_usage(&contexts, &saved_model, &prices) })
            .await
    }

    fn read_saved_usage(
        &self,
        contexts: &[u64],
        saved_model: &str,
        prices: &ModelPricing,
    ) -> Result<(u64, Vec<(TokenUsage, Option<f64>)>)> {
        let Some(path) = conversation_path(self.session_id()) else { return Ok(Default::default()) };
        let mut database = SessionDatabase::default();
        let Some(reader) = database.open(&path)? else { return Ok(Default::default()) };
        let mut max_tokens = 0;
        let mut turns = Vec::new();
        let mut pending = TokenUsage::default();
        let mut complete = true;
        let mut cost = Some(0.);
        let fallback_price = prices.price(crate::antigravity_price_id(saved_model));
        // The old native history has no generation IDs. Only restore the ledger if
        // every prompt boundary agrees with its saved context and no rows remain.
        Statement::prepare(&reader.connection, "SELECT idx, data FROM gen_metadata ORDER BY idx")?
            .map(|row| {
                let index = row.column_int64(0)?;
                let blob = row.column_blob(1)?;
                if let Some(limit) = generation_context_limit(blob).filter(|limit| *limit > 0) {
                    max_tokens = limit;
                }
                let generation = decode_generation(index, blob);
                let Some(usage) = generation.as_ref().and_then(generation_usage) else {
                    complete = false;
                    return Ok(());
                };
                pending = pending + usage;
                let price = generation.as_ref()
                    .and_then(|row| row.usage.served_model.as_deref())
                    .and_then(|model| prices.price(crate::antigravity_price_id(model)));
                cost = cost.and_then(|prior| {
                    let price = price.as_ref().or(fallback_price.as_ref())?;
                    price.estimate_cost_usd(usage).map(|amount| prior + amount)
                });
                if contexts.get(turns.len()) == Some(&usage.total_tokens()) {
                    turns.push((std::mem::take(&mut pending), cost));
                    cost = Some(0.);
                }
                Ok(())
            })?;
        if !complete || turns.len() != contexts.len() || pending != TokenUsage::default() {
            turns.clear();
        }
        Ok((max_tokens, turns))
    }
}

#[derive(Clone, Copy, Default)]
pub struct AntigravityPromptUsage {
    pub total: TokenUsage,
    pub latest: TokenUsage,
    pub max_tokens: u64,
}

impl AntigravityPromptUsage {
    pub fn from_prompt(usage: &acp_v1::Usage) -> Option<Self> {
        let tokens = TokenUsage {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_read_input_tokens: usage.cached_read_tokens.unwrap_or_default(),
            cache_creation_input_tokens: usage.cached_write_tokens.unwrap_or_default(),
        };
        (tokens != TokenUsage::default()).then_some(Self { total: tokens, latest: tokens, max_tokens: 0 })
    }

    pub fn from_update(update: &acp_v1::UsageUpdate) -> Option<Self> {
        let value = update.meta.as_ref()?.get("antigravity")?.get("turnUsage")?;
        let usage: acp_v1::Usage = serde_json::from_value(value.clone()).log_err()?;
        Self::from_prompt(&usage)
    }

    fn from_generations(rows: &[AcpGeneration], max_tokens: u64) -> Option<Self> {
        let mut usage = Self { max_tokens, ..Self::default() };
        for row in rows {
            if row.input_tokens.is_none() && row.output_tokens.is_none() {
                continue;
            }
            usage.latest = generation_usage(row)?;
            usage.total = usage.total + usage.latest;
        }
        (usage.total != TokenUsage::default()).then_some(usage)
    }
}

fn generation_usage(row: &AcpGeneration) -> Option<TokenUsage> {
    // Unlike session/prompt, gen_metadata counts input plus cache reads, not writes again.
    let input = row.input_tokens?;
    let written = row.cache_write_tokens.unwrap_or_default().min(input);
    Some(TokenUsage {
        input_tokens: input - written,
        output_tokens: row.output_tokens?,
        cache_read_input_tokens: row.cache_read_tokens.unwrap_or_default(),
        cache_creation_input_tokens: written,
    })
}

#[derive(Default)]
pub(super) struct SessionMonitor {
    pub(super) prompt_usage: Cell<Option<AntigravityPromptUsage>>,
    database: RefCell<Arc<Mutex<SessionDatabase>>>,
    wake: RefCell<Option<async_channel::Sender<()>>>,
}

impl SessionMonitor {
    // A model can quote an agy warning verbatim. Only the CLI can commit a terminal
    // error step with the same ID, even when model call logging is disabled.
    pub(super) async fn is_terminal_error(&self, session_id: &str, index: i64, cx: &AsyncApp) -> bool {
        let Some(path) = conversation_path(session_id) else { return false };
        let database = self.database.borrow().clone();
        let executor = cx.background_executor();
        let background = executor.clone();
        executor.spawn(async move {
            // The final ACP response can arrive just before the SQLite commit.
            for attempt in 0..3 {
                if attempt > 0 {
                    background.timer(Duration::from_millis(50)).await;
                }
                let mut session = database.lock().unwrap_or_else(|error| error.into_inner());
                let Some(reader) = session.open(&path)? else { continue };
                let last_error = reader.connection.select_row::<i64>(
                    "SELECT idx FROM steps WHERE idx = (SELECT MAX(idx) FROM steps) AND step_type = 17",
                )?()?;
                if last_error == Some(index) {
                    return anyhow::Ok(true);
                }
            }
            Ok(false)
        }).with_timeout(Duration::from_millis(300), executor).await
            .context("读取 Antigravity 中断记录超时").and_then(|result| result).log_err().unwrap_or(false)
    }

    pub(super) fn notify(&self) {
        let mut wake = self.wake.borrow_mut();
        // A full channel already represents this burst; a closed one has settled.
        if let Some(sender) = wake.as_ref()
            && let Err(async_channel::TrySendError::Closed(_)) = sender.try_send(())
        {
            wake.take();
        }
    }
}

// A recovered session may use a new connection while its previous reader is settling.
#[derive(Default)]
struct GenerationBoundaries(HashMap<PathBuf, async_channel::Receiver<()>>);

impl gpui::Global for GenerationBoundaries {}

pub(super) struct GenerationWatch {
    pub(super) stop: oneshot::Sender<bool>,
    pub(super) usage: oneshot::Receiver<Option<AntigravityPromptUsage>>,
}

pub(super) async fn watch_generations(
    monitor: &SessionMonitor,
    path: PathBuf,
    call: Option<Arc<ModelCall>>,
    cx: &AsyncApp,
) -> Option<GenerationWatch> {
    let executor = cx.background_executor().clone();
    let database = monitor.database.borrow().clone();
    let (boundary, done) = async_channel::bounded::<()>(1);
    let previous = cx.update(|cx| {
        let active = &mut cx.default_global::<GenerationBoundaries>().0;
        active.retain(|_, done| !done.is_closed());
        active.get(&path).cloned()
    });
    if let Some(previous) = previous
        && previous.recv().with_timeout(Duration::from_millis(300), &executor).await.is_err()
    {
        log::debug!("等待上一轮 Antigravity 用量收尾超时");
    }
    cx.update(|cx| {
        let active = &mut cx.default_global::<GenerationBoundaries>().0;
        if let Some(previous) = active.insert(path.clone(), done) {
            // A timed-out reader must not claim rows produced by this request.
            previous.close();
        }
    });
    let mut reader = executor
        .spawn(async move { GenerationReader::new(path, database) })
        .with_timeout(Duration::from_millis(80), &executor)
        .await
        .context("读取 Antigravity 生成记录边界超时")
        .and_then(|reader| reader)
        .log_err()?;
    let (stop, mut stopped) = oneshot::channel::<bool>();
    let (report, usage) = oneshot::channel();
    let (wake, updates) = async_channel::bounded(1);
    monitor.wake.replace(Some(wake));
    cx.background_executor().spawn(async move {
        let mut prompt_usage = None;
        let mut poll = |settled| {
            if boundary.is_closed() {
                return false;
            }
            match reader.refresh(settled) {
                Ok(Some(rows)) if !boundary.is_closed() => {
                    if settled {
                        prompt_usage = AntigravityPromptUsage::from_generations(&rows, reader.max_tokens);
                    }
                    if let Some(call) = &call {
                        call.record_acp_generations(rows);
                    }
                    true
                }
                Ok(_) => false,
                Err(error) => {
                    log::debug!("读取 Antigravity 生成记录失败：{error:#}");
                    true
                }
            }
        };
        let mut earliest_read = executor.now();
        let ended = loop {
            if call.is_none() {
                break stopped.await.unwrap_or(false);
            }
            futures::select_biased! {
                result = stopped => break result.unwrap_or(false),
                update = updates.recv().fuse() => {
                    if update.is_err() { break stopped.await.unwrap_or(false); }
                    let delay = earliest_read.saturating_duration_since(executor.now())
                        .max(STREAM_REFRESH_INTERVAL);
                    futures::select_biased! {
                        result = stopped => break result.unwrap_or(false),
                        _ = executor.timer(delay).fuse() => {},
                    }
                    // Only one more signal can have queued during the coalescing window.
                    updates.try_recv().ok();
                },
                _ = executor.timer(GENERATION_FALLBACK).fuse() => {},
            }
            if boundary.is_closed() { break false; }
            poll(false);
            earliest_read = executor.now() + GENERATION_MIN_INTERVAL;
        };
        // A response can race both appends and updates to an earlier, incomplete row.
        // Require two quiet samples even when the first read found new generations.
        poll(true);
        let mut quiet = 0;
        for _ in 0..5 {
            if boundary.is_closed() || quiet == 2 {
                break;
            }
            executor.timer(Duration::from_millis(50)).await;
            quiet = if poll(true) { 0 } else { quiet + 1 };
        }
        if let Some(call) = call {
            call.finish(ended);
        }
        boundary.close();
        if report.send(prompt_usage).is_err() {
            log::trace!("Antigravity 请求已不再等待用量");
        }
    }).detach();
    Some(GenerationWatch { stop, usage })
}

struct GenerationReader {
    path: PathBuf,
    database: Arc<Mutex<SessionDatabase>>,
    file: Option<Metadata>,
    baseline: i64,
    next: i64,
    max_tokens: u64,
    reconciled: bool,
}

impl GenerationReader {
    fn new(path: PathBuf, database: Arc<Mutex<SessionDatabase>>) -> Result<Self> {
        let (baseline, file) = {
            let mut session = database.lock().unwrap_or_else(|error| error.into_inner());
            match session.open(&path)? {
                Some(reader) => {
                    reader.generation_version = None;
                    let last = reader.connection.select_row::<i64>(
                        "SELECT COALESCE(MAX(idx), -1) FROM gen_metadata",
                    )?()?.context("缺少 Antigravity 生成记录边界")?;
                    (last.saturating_add(1), Some(reader.file.clone()))
                }
                None => (0, None),
            }
        };
        Ok(Self { path, database, baseline, next: baseline, file, max_tokens: 0, reconciled: false })
    }

    fn refresh(&mut self, settled: bool) -> Result<Option<Vec<AcpGeneration>>> {
        let lower = if settled { self.baseline } else { self.next };
        let reconcile = settled && !self.reconciled;
        let mut session = self.database.lock().unwrap_or_else(|error| error.into_inner());
        let Some(database) = session.open(&self.path)? else { return Ok(None) };
        if let Some(file) = &self.file {
            anyhow::ensure!(database.same_file(file), "Antigravity 会话数据库已替换");
        } else {
            self.file = Some(database.file.clone());
        }
        let connection = &database.connection;
        let version = data_version(connection)?;
        if !reconcile && database.generation_version == Some(version) {
            return Ok(None);
        }
        let samples = database.generation_samples(lower, version)?;
        database.generation_version = Some(version);
        self.reconciled = settled;
        if samples.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let mut steps = if samples.iter().any(|sample| !sample.steps.is_empty()) {
            match Statement::prepare(
                connection,
                "SELECT metadata, step_payload, status, error_details, EXISTS (
                    SELECT 1 FROM steps WHERE step_type = 23 AND idx < ?1 AND idx > COALESCE((
                        SELECT MAX(idx) FROM steps WHERE step_type = 15 AND idx < ?1
                    ), -1)
                ), EXISTS (
                    SELECT 1 FROM steps WHERE step_type = 17 AND idx < ?1 AND idx > COALESCE((
                        SELECT MAX(idx) FROM steps WHERE step_type = 15 AND idx < ?1
                    ), -1)
                ) FROM steps WHERE idx = ?1 AND step_type = 15",
            ) {
                Ok(steps) => Some(steps),
                Err(error) => {
                    log::debug!("Antigravity 步骤详情不可用：{error:#}");
                    None
                }
            }
        } else {
            None
        };
        let mut rows = Vec::with_capacity(samples.len());
        let mut pending = None;
        let mut tail = lower;
        let single = settled && samples.len() == 1;
        for sample in samples {
            tail = sample.index;
            if sample.max_tokens > 0 {
                self.max_tokens = sample.max_tokens;
            }
            let mut generation = sample.generation.unwrap_or_else(|| AcpGeneration {
                index: sample.index,
                ..Default::default()
            });
            if let Some(steps) = &mut steps {
                read_generation_steps(sample.steps, steps, &mut generation).log_err();
            }
            if generation.input_tokens.is_none() || generation.output_tokens.is_none() {
                pending.get_or_insert(sample.index);
            }
            if generation.input_tokens.is_none()
                && generation.output_tokens.is_none()
                && generation.cache_write_tokens.is_none()
                && !matches!(generation.status, Some(ModelCallStatus::Failed))
            {
                continue;
            }
            generation.only_generation = single;
            rows.push(generation);
        }
        self.next = pending.unwrap_or(tail);
        Ok(Some(rows))
    }
}

fn data_version(connection: &Connection) -> Result<i64> {
    connection.select_row::<i64>("PRAGMA main.data_version")?()?
        .context("SQLite 未返回 data_version")
}

#[derive(Default)]
struct SessionDatabase {
    reader: Option<UsageDatabase>,
    closed: bool,
}

impl SessionDatabase {
    fn open(&mut self, path: &Path) -> Result<Option<&mut UsageDatabase>> {
        if self.closed {
            return Ok(None);
        }
        let metadata = match path.metadata() {
            Ok(file) if file.is_file() && file.len() > 0 => file,
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if self.reader.as_ref().is_none_or(|reader| !reader.same_file(&metadata)) {
            let reader = UsageDatabase::open(path, metadata)?;
            if reader.connection.select_row::<i64>(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'gen_metadata'",
            )?()?.is_none() {
                return Ok(None);
            }
            self.reader = Some(reader);
        }
        Ok(self.reader.as_mut())
    }
}

fn refresh_database(
    session_id: &str,
    database: &mut SessionDatabase,
    refresh: Refresh,
    capture: Option<u64>,
) -> (Option<UsageTotals>, Option<ToolDeclarations>) {
    let unknown = || (None, capture.map(|_| ToolDeclarations::default()));
    let Some(path) = conversation_path(session_id) else { return unknown() };
    match database.open(&path).and_then(|reader| {
        let Some(reader) = reader else { return Ok(unknown()) };
        let declarations = reader.refresh(refresh, capture)?;
        Ok((reader.history.totals(), declarations))
    }) {
        Ok(result) => result,
        Err(error) => {
            // Drop the failed transaction before the next generation read.
            database.reader.take();
            log::debug!("无法读取 Antigravity 用量，改用 ACP 报告：{error:#}");
            unknown()
        }
    }
}

struct UsageDatabase {
    connection: Connection,
    file: Metadata,
    version: Option<i64>,
    generation_version: Option<i64>,
    history: UsageHistory,
    capture: Option<u64>,
    dirty: bool,
    tail_changed: bool,
    changed_turns: u8,
}

impl UsageDatabase {
    fn open(path: &Path, file: Metadata) -> Result<Self> {
        let path = path.to_str().context("无效的会话数据库路径")?;
        let connection = Connection::open_readonly(path)?;
        Ok(Self {
            connection,
            file,
            version: None,
            generation_version: None,
            history: UsageHistory::default(),
            capture: None,
            dirty: false,
            tail_changed: false,
            changed_turns: 0,
        })
    }

    fn generation_samples(&self, lower: i64, version: i64) -> Result<Vec<GenerationSample>> {
        // A standalone usage update already read this suffix. Only reuse it if it
        // covers the entire requested range and no other writer has committed since.
        let recent = &self.history.recent;
        if self.version == Some(version)
            && (recent.len() as i64 == self.history.row_count()
                || recent.front().is_some_and(|sample| sample.index <= lower))
        {
            return Ok(recent.iter().filter(|sample| sample.index >= lower).cloned().collect());
        }
        Statement::prepare(
            &self.connection,
            "SELECT idx, data FROM gen_metadata WHERE idx >= ? ORDER BY idx",
        )?
        .with_bindings(&lower)?
        .map(|row| Ok(GenerationSample::new(row.column_int64(0)?, row.column_blob(1)?)))
    }

    fn same_file(&self, file: &Metadata) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            self.file.dev() == file.dev() && self.file.ino() == file.ino()
        }
        #[cfg(not(unix))]
        {
            matches!((self.file.created(), file.created()), (Ok(old), Ok(new)) if old == new)
        }
    }

    fn refresh(
        &mut self,
        refresh: Refresh,
        capture: Option<u64>,
    ) -> Result<Option<ToolDeclarations>> {
        let connection = &self.connection;
        // data_version is meaningful only on the same connection. End the read transaction
        // before returning so an idle conversation never pins the writer's WAL snapshot.
        connection.exec("BEGIN")?()?;
        let version = data_version(connection)?;
        let previous_key = self.history.latest_key();
        let mut rebuild = self.version.is_none() || refresh == Refresh::Rebuild;
        if !rebuild && self.version != Some(version) {
            match self.history.read_suffix(connection)? {
                Some(history) => {
                    self.dirty = true;
                    self.tail_changed |= history.latest_key() != previous_key;
                    self.history = history;
                }
                None => rebuild = true,
            }
        }
        if !rebuild && self.dirty && refresh == Refresh::Settled && self.history.row_count() > 2 {
            // data_version covers all tables. Reconcile once per turn, even if the last
            // streaming read already consumed the change. An append can mask a prefix edit.
            self.changed_turns = self.changed_turns.saturating_add(1);
            rebuild = !self.tail_changed
                || self.changed_turns >= RECHECK_AFTER_CHANGED_TURNS
                || connection.select_row::<i64>("SELECT count(*) FROM gen_metadata")?()?
                    != Some(self.history.row_count());
        }
        if rebuild {
            self.history = UsageHistory::rebuild(connection)?;
            self.changed_turns = 0;
        }
        if rebuild || refresh == Refresh::Settled {
            self.dirty = false;
            self.tail_changed = false;
        }
        let declarations = if capture.is_some()
            && (self.capture != capture || rebuild || self.history.latest_key() != previous_key)
        {
            match self.history.declarations(connection) {
                Ok(declarations) => Some(declarations),
                Err(error) => {
                    log::debug!("无法读取 Antigravity 工具声明：{error:#}");
                    Some(ToolDeclarations::default())
                }
            }
        } else {
            None
        };
        connection.exec("COMMIT")?()?;
        self.version = Some(version);
        self.capture = capture;
        Ok(declarations)
    }
}

#[derive(Clone, Copy, Default)]
struct UsageTotals {
    rows: i64,
    read: u64,
    uncached: u64,
    max_tokens: u64,
    billed_context: u64,
    static_counts: Option<[u64; 5]>,
    latest_index: Option<i64>,
    usage: StepUsage,
    estimated_tokens_used: u64,
    full_counts: Option<[u64; CATEGORY_COUNT]>,
}

impl UsageTotals {
    fn push(&mut self, index: i64, blob: &[u8]) {
        self.rows += 1;
        let Some(step) = decode_generator_metadata(blob) else {
            return;
        };
        self.read = self.read.saturating_add(step.usage.cache_read_tokens.unwrap_or_default());
        self.uncached = self.uncached.saturating_add(step.usage.input_tokens.unwrap_or_default());
        if step.max_context_tokens > 0 {
            self.max_tokens = step.max_context_tokens;
        }
        let billed = step.usage.total_context_tokens();
        if billed > 0 {
            self.billed_context = billed;
        }
        self.latest_index = Some(index);
        self.usage = step.usage;
        self.estimated_tokens_used = step.estimated_tokens_used;
        self.full_counts = extract_full_group_breakdown(&step);
        self.static_counts = self
            .full_counts
            .map(|full| {
                [
                    full[SYSTEM],
                    full[TOOLS],
                    full[RULES],
                    full[SKILLS],
                    full[MCP],
                ]
            })
            .or_else(|| estimate_static_from_sources(&step))
            .or(self.static_counts);
    }
}

#[derive(Clone, Copy)]
struct Checkpoint {
    index: i64,
    digest: [u8; 32],
    totals: UsageTotals,
}

#[derive(Clone)]
struct GenerationSample {
    index: i64,
    max_tokens: u64,
    generation: Option<AcpGeneration>,
    steps: Vec<i64>,
}

impl GenerationSample {
    fn new(index: i64, blob: &[u8]) -> Self {
        Self {
            index,
            max_tokens: generation_context_limit(blob).unwrap_or_default(),
            generation: decode_generation(index, blob),
            steps: generation_steps(blob).unwrap_or_default(),
        }
    }
}

#[derive(Default)]
struct UsageHistory {
    // Never retain prompt text or tool schemas in the generation cache.
    recent: VecDeque<GenerationSample>,
    // The last generation can still be edited. Keep the totals immediately before it
    // so replacing it restores even the previous context limit and static estimates.
    previous: Option<Checkpoint>,
    latest: Option<Checkpoint>,
}

impl UsageHistory {
    fn totals(&self) -> Option<UsageTotals> {
        self.latest.map(|row| row.totals)
    }

    fn row_count(&self) -> i64 {
        self.latest.map_or(0, |row| row.totals.rows)
    }

    fn latest_key(&self) -> Option<(i64, [u8; 32])> {
        self.latest.map(|row| (row.index, row.digest))
    }

    fn rebuild(connection: &Connection) -> Result<Self> {
        let mut history = Self::default();
        let mut totals = UsageTotals::default();
        let tail =
            connection.select::<i64>("SELECT idx FROM gen_metadata ORDER BY idx DESC LIMIT 2")?()?;
        let Some(&first_tail) = tail.last() else {
            return Ok(history);
        };
        Statement::prepare(
            connection,
            "SELECT idx, data FROM gen_metadata ORDER BY idx",
        )?
        .map(|row| {
            let index = row.column_int64(0)?;
            let blob = row.column_blob(1)?;
            totals.push(index, blob);
            if index >= first_tail {
                history.recent.push_back(GenerationSample::new(index, blob));
                history.previous = history.latest.replace(Checkpoint {
                    index,
                    digest: Sha256::digest(blob).into(),
                    totals,
                });
            }
            Ok(())
        })?;
        Ok(history)
    }

    fn read_suffix(&self, connection: &Connection) -> Result<Option<Self>> {
        // When both checkpoints cover the whole table, also catch inserts before the first idx.
        let lower = self
            .previous
            .filter(|row| row.totals.rows > 1)
            .map_or(i64::MIN, |row| row.index);
        let mut boundary = self.previous;
        let mut last = self.latest;
        let mut next = Self::default();
        let mut invalid = false;
        Statement::prepare(
            connection,
            "SELECT idx, data FROM gen_metadata WHERE idx >= ? ORDER BY idx",
        )?
        .with_bindings(&lower)?
        .map(|row| {
            if invalid {
                return Ok(());
            }
            let index = row.column_int64(0)?;
            let blob = row.column_blob(1)?;
            if next.recent.len() == 2 {
                next.recent.pop_front();
            }
            next.recent.push_back(GenerationSample::new(index, blob));
            let digest: [u8; 32] = Sha256::digest(blob).into();
            if let Some(anchor) = boundary.take() {
                invalid = anchor.index != index || anchor.digest != digest;
                next.latest = Some(anchor);
                return Ok(());
            }
            let cached = last.take();
            if cached.is_some_and(|row| row.index != index) {
                invalid = true;
                return Ok(());
            }
            let mut totals = next.totals().unwrap_or_default();
            if let Some(cached) = cached.filter(|row| row.digest == digest) {
                totals = cached.totals;
            } else {
                totals.push(index, blob);
            }
            next.previous = next.latest.replace(Checkpoint {
                index,
                digest,
                totals,
            });
            Ok(())
        })?;
        Ok((!invalid && boundary.is_none() && last.is_none()).then_some(next))
    }

    fn declarations(&self, connection: &Connection) -> Result<ToolDeclarations> {
        let Some(index) = self.totals().and_then(|totals| totals.latest_index) else {
            return Ok(ToolDeclarations::default());
        };
        Statement::prepare(connection, "SELECT data FROM gen_metadata WHERE idx = ?")?
            .with_bindings(&index)?
            .single(|row| {
                let step = decode_generator_metadata(row.column_blob(0)?);
                Ok(step
                    .as_ref()
                    .and_then(ToolDeclarations::from_step)
                    .unwrap_or_default())
            })
    }
}

#[derive(Clone, Copy, Default)]
struct StepUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    thinking_output_tokens: Option<u64>,
    response_output_tokens: Option<u64>,
}

impl StepUsage {
    fn apply_to(&self, generation: &mut AcpGeneration) {
        // Protobuf omits zero counters, but a row may also be only partially written.
        generation.input_tokens = self.input_tokens.or_else(|| self.cache_read_tokens.map(|_| 0));
        generation.output_tokens = self
            .output_tokens
            .or(self.response_output_tokens)
            .or(self.thinking_output_tokens)
            .map(|_| self.effective_output_tokens());
        generation.cache_read_tokens = match (self.cache_read_tokens, generation.input_tokens, generation.output_tokens) {
            (None, Some(_), Some(_)) => Some(0),
            (read, _, _) => read,
        };
        generation.cache_write_tokens = self.cache_write_tokens;
        generation.reasoning_tokens = self.thinking_output_tokens;
        generation.usage.text_output_tokens = self.response_output_tokens;
    }

    fn prompt_tokens(&self) -> u64 {
        self.input_tokens.unwrap_or_default()
            .saturating_add(self.cache_read_tokens.unwrap_or_default())
    }

    fn effective_output_tokens(&self) -> u64 {
        self.output_tokens.unwrap_or_else(|| {
            self.thinking_output_tokens.unwrap_or_default()
                .saturating_add(self.response_output_tokens.unwrap_or_default())
        })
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

impl ToolDef {
    fn estimated_tokens(&self) -> u64 {
        estimate_tokens([
            self.name.as_str(),
            self.description.as_str(),
            self.json_schema.as_str(),
        ])
    }
}

#[derive(Default)]
struct ToolDeclarations {
    names: Vec<(String, String)>,
    estimated_tokens: u64,
}

impl ToolDeclarations {
    fn from_step(step: &DecodedStep) -> Option<Self> {
        if step.tools.is_empty() || step.tools.iter().any(|tool| tool.name.is_empty()) {
            return None;
        }
        Some(Self {
            names: step
                .tools
                .iter()
                .map(|tool| (tool.server_name.clone(), tool.name.clone()))
                .collect(),
            estimated_tokens: step.tools.iter().map(ToolDef::estimated_tokens).sum(),
        })
    }
}

fn tool_diagnostics(
    session_id: &acp_v2::SessionId,
    catalog: &ToolCatalog,
    declarations: ToolDeclarations,
) -> Value {
    let third_party = catalog
        .names
        .iter()
        .filter(|name| name.starts_with("mcp__"))
        .count();
    let mut diagnostics = json!({
        "sessionId": session_id.0.as_ref(),
        "requestedLoading": "eager",
        "offered": catalog.names.len(),
        "builtIn": catalog.names.len() - third_party,
        "thirdParty": third_party,
        "latestMetadata": "unknown",
    });
    if declarations.names.is_empty() {
        return diagnostics;
    }
    let mut unmatched = catalog.names.clone();
    let mut helpers = Vec::new();
    for (server, name) in &declarations.names {
        if let Some(short) = catalog.resolve((!server.is_empty()).then_some(server.as_str()), name)
        {
            unmatched.remove(short);
        } else if server.is_empty()
            && matches!(
                name.as_str(),
                "call_mcp_tool" | "list_resources" | "read_resource" | "manage_task"
            )
        {
            helpers.push(name);
        }
    }
    // This is an observation of a single generation, not proof of absence or authorization.
    diagnostics["latestMetadata"] = json!({
        "declared": declarations.names.len(),
        "matchedWeft": catalog.names.len() - unmatched.len(),
        "unmatchedWeft": unmatched,
        "observedHelpers": helpers,
        "estimatedDeclarationTokens": declarations.estimated_tokens,
    });
    diagnostics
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

fn build_breakdown(
    totals: Option<UsageTotals>,
    fallback_used_tokens: u64,
    fallback_max_tokens: u64,
    fallback_cache: FallbackCacheTotals,
    newer_report: bool,
) -> Option<ContextBreakdown> {
    let latest = totals.unwrap_or_default();
    let max_tokens = if latest.max_tokens == 0 || (newer_report && fallback_max_tokens > 0) {
        fallback_max_tokens
    } else {
        latest.max_tokens
    };
    let cache = if latest.read > 0 || latest.uncached > 0 {
        CacheUsage::from_counts(latest.read, fallback_cache.write, latest.uncached)
    } else {
        CacheUsage::from_counts(
            fallback_cache.read,
            fallback_cache.write,
            fallback_cache.uncached,
        )
    };

    let latest_prompt = latest.usage.prompt_tokens();
    let latest_output = latest.usage.effective_output_tokens();
    let billed = latest_prompt.saturating_add(latest_output);
    let prefer_report = newer_report
        && fallback_used_tokens > 0
        && (latest_prompt == 0 || fallback_used_tokens != billed);
    let (used_tokens, prompt_target, append_output) = if prefer_report {
        (fallback_used_tokens, fallback_used_tokens, 0)
    } else if latest_prompt > 0 {
        (billed, latest_prompt, latest_output)
    } else if latest.estimated_tokens_used > 0 {
        (
            latest.estimated_tokens_used,
            latest.estimated_tokens_used,
            0,
        )
    } else if latest.billed_context > 0 {
        (latest.billed_context, latest.billed_context, 0)
    } else {
        (fallback_used_tokens, fallback_used_tokens, 0)
    };

    if used_tokens == 0 && max_tokens == 0 && cache.basis_points.is_none() {
        return None;
    }

    let mut counts = [0_u64; CATEGORY_COUNT];

    if let Some(mut raw_full) = latest.full_counts {
        scale_to_total(&mut raw_full, prompt_target);
        raw_full[CONVERSATION] = raw_full[CONVERSATION].saturating_add(append_output);
        counts = raw_full;
    } else if let Some(mut static_counts) = latest.static_counts {
        if static_counts.iter().copied().sum::<u64>() > prompt_target {
            scale_to_total(&mut static_counts, prompt_target);
        }
        counts[..5].copy_from_slice(&static_counts);
        counts[CONVERSATION] = used_tokens.saturating_sub(static_counts.iter().sum());
    } else {
        counts[CONVERSATION] = used_tokens;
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
        counts[bucket] = counts[bucket].saturating_add(tool.estimated_tokens());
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

    // Distinguish clean end of input from a truncated protobuf field.
    fn next_message(&mut self, field: u32) -> Option<Option<&'a [u8]>> {
        while !self.is_eof() {
            let (number, wire) = self.read_tag()?;
            if (number, wire) == (field, 2) {
                return self.read_bytes().map(Some);
            }
            self.skip_field(wire)?;
        }
        Some(None)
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
    chat_metadata(blob).map(decode_chat_model_metadata)
}

fn chat_metadata(blob: &[u8]) -> Option<&[u8]> {
    ProtoCursor::new(blob).next_message(1)?
}

fn duration_ms(bytes: &[u8]) -> Option<u64> {
    let mut cursor = ProtoCursor::new(bytes);
    let mut seconds = 0;
    let mut nanos = 0;
    while !cursor.is_eof() {
        match cursor.read_tag()? {
            (1, 0) => seconds = cursor.read_varint()?,
            (2, 0) => nanos = cursor.read_varint()?,
            (_, wire) => cursor.skip_field(wire)?,
        }
    }
    if nanos >= 1_000_000_000 {
        return None;
    }
    seconds.checked_mul(1000)?.checked_add(nanos / 1_000_000)
}

fn generation_context_limit(blob: &[u8]) -> Option<u64> {
    let start = ProtoCursor::new(chat_metadata(blob)?).next_message(9)??;
    let context = ProtoCursor::new(start).next_message(10)??;
    let mut cursor = ProtoCursor::new(context);
    while !cursor.is_eof() {
        let (field, wire) = cursor.read_tag()?;
        if (field, wire) == (4, 0) {
            return cursor.read_varint();
        }
        cursor.skip_field(wire)?;
    }
    None
}

fn decode_generation(index: i64, blob: &[u8]) -> Option<AcpGeneration> {
    // Skip prompt sections and tool schemas rather than materializing them for each call.
    let mut cursor = ProtoCursor::new(chat_metadata(blob)?);
    let mut usage = StepUsage::default();
    let mut first_output_ms = None;
    let mut stream_ms = None;
    let mut served_model = None;
    let mut failed = false;
    let mut error_message = None;
    while !cursor.is_eof() {
        match cursor.read_tag()? {
            (4, 2) => usage = decode_model_usage(cursor.read_bytes()?)?,
            (11, 2) => first_output_ms = duration_ms(cursor.read_bytes()?),
            (12, 2) => stream_ms = duration_ms(cursor.read_bytes()?),
            (17, 2) => {
                let (end_failed, end_error) = decode_chat_end_error(cursor.read_bytes()?)?;
                failed |= end_failed;
                if end_error.is_some() {
                    error_message = end_error;
                }
            }
            (field @ (19 | 22), 2) => {
                let name = cursor.read_bytes()?;
                if (field == 22 || served_model.is_none())
                    && (1..=96).contains(&name.len())
                    && name.iter().all(u8::is_ascii_graphic)
                {
                    served_model = Some(std::str::from_utf8(name).ok()?.to_owned());
                }
            }
            (_, wire) => cursor.skip_field(wire)?,
        }
    }
    let mut generation = AcpGeneration {
        index,
        status: failed.then_some(ModelCallStatus::Failed),
        error_message,
        first_output_ms,
        duration_ms: first_output_ms
            .zip(stream_ms)
            .map(|(first, stream)| first.saturating_add(stream)),
        usage: AcpUsage {
            served_model,
            stream_ms,
            ..Default::default()
        },
        ..Default::default()
    };
    usage.apply_to(&mut generation);
    Some(generation)
}

fn decode_chat_end_error(bytes: &[u8]) -> Option<(bool, Option<String>)> {
    let mut cursor = ProtoCursor::new(bytes);
    let mut has_error = false;
    let mut message = None;
    while !cursor.is_eof() {
        match cursor.read_tag()? {
            (3, 2) => {
                let text = cursor.read_string()?;
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    message = Some(trimmed.to_owned());
                }
            }
            (5, 0) => has_error = cursor.read_varint()? != 0,
            (_, wire) => cursor.skip_field(wire)?,
        }
    }
    Some((has_error || message.is_some(), message))
}

fn generation_steps(blob: &[u8]) -> Option<Vec<i64>> {
    let mut cursor = ProtoCursor::new(blob);
    let mut indices = Vec::new();
    while !cursor.is_eof() {
        match cursor.read_tag()? {
            (2, 0) => indices.push(i64::try_from(cursor.read_varint()?).ok()?),
            (2, 2) => {
                let mut packed = ProtoCursor::new(cursor.read_bytes()?);
                while !packed.is_eof() {
                    indices.push(i64::try_from(packed.read_varint()?).ok()?);
                }
            }
            (_, wire) => cursor.skip_field(wire)?,
        }
    }
    indices.sort_unstable();
    indices.dedup();
    Some(indices)
}

enum PlannerStep {
    Unique {
        timing: Option<(u64, Option<u64>, Option<u64>)>,
        tools: Option<usize>,
        usage: Option<StepUsage>,
        status: Option<ModelCallStatus>,
        error: Option<String>,
        checkpoint: bool,
        after_error_step: bool,
    },
    Ambiguous,
}

fn step_status(status: i64) -> Option<ModelCallStatus> {
    match status {
        3 => Some(ModelCallStatus::Completed),
        6 => Some(ModelCallStatus::Cancelled),
        7 => Some(ModelCallStatus::Failed),
        _ => None,
    }
}

fn decode_error_details(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    let mut cursor = ProtoCursor::new(bytes);
    let mut user_message = None;
    let mut short_error = None;
    let mut model_message = None;
    while !cursor.is_eof() {
        match cursor.read_tag()? {
            (1, 2) => {
                let text = cursor.read_string()?;
                let trimmed = text.trim();
                if user_message.is_none() && !trimmed.is_empty() {
                    user_message = Some(trimmed.to_owned());
                }
            }
            (2, 2) => {
                let text = cursor.read_string()?;
                let trimmed = text.trim();
                if short_error.is_none() && !trimmed.is_empty() {
                    short_error = Some(trimmed.to_owned());
                }
            }
            (9, 2) => {
                let text = cursor.read_string()?;
                let trimmed = text.trim();
                if model_message.is_none() && !trimmed.is_empty() {
                    model_message = Some(trimmed.to_owned());
                }
            }
            (_, wire) => cursor.skip_field(wire)?,
        }
    }
    short_error.or(user_message).or(model_message)
}

fn read_generation_steps(
    indices: Vec<i64>,
    steps: &mut Statement<'_>,
    generation: &mut AcpGeneration,
) -> Result<()> {
    let needs_usage = generation.input_tokens.is_none() || generation.output_tokens.is_none();
    let mut planner = None;
    for index in indices {
        steps.with_bindings(&index)?.map(|row| {
            let metadata = row.column_blob(0)?;
            let timing = step_timing(metadata);
            let usage = if needs_usage {
                ProtoCursor::new(metadata)
                    .next_message(9)
                    .flatten()
                    .and_then(decode_model_usage)
            } else {
                None
            };
            let tools = planner_tool_count(row.column_blob(1)?);
            let status = step_status(row.column_int64(2)?);
            let error = decode_error_details(row.column_blob(3)?);
            // Multiple model steps are not a unique attribution for one generation.
            if planner.is_some() {
                planner = Some(PlannerStep::Ambiguous);
            } else {
                let checkpoint = row.column_int64(4)? != 0;
                let after_error_step = row.column_int64(5)? != 0;
                planner = Some(PlannerStep::Unique {
                    timing,
                    tools,
                    usage,
                    status,
                    error,
                    checkpoint,
                    after_error_step,
                });
            }
            Ok(())
        })?;
    }
    let Some(PlannerStep::Unique {
        timing,
        tools,
        usage,
        status,
        error,
        checkpoint,
        after_error_step,
    }) = planner
    else {
        return Ok(());
    };
    generation.usage.native_checkpoint = Some(checkpoint);
    generation.usage.after_error_step = Some(after_error_step);
    match status {
        Some(ModelCallStatus::Completed) => {
            // A completed planner step supersedes a transient attempt error in gen_metadata.
            generation.status = Some(ModelCallStatus::Completed);
            generation.error_message = None;
        }
        Some(ModelCallStatus::Cancelled) => {
            generation.status = Some(ModelCallStatus::Cancelled);
            generation.error_message = None;
        }
        Some(ModelCallStatus::Failed) => {
            generation.status = Some(ModelCallStatus::Failed);
            if let Some(error) = error {
                generation.error_message = Some(error);
            }
        }
        Some(ModelCallStatus::Running) | None => {}
    }
    if let Some(usage) = usage
        && (usage.input_tokens.is_some() || usage.cache_read_tokens.is_some())
        && usage.output_tokens.is_some()
    {
        usage.apply_to(generation);
        generation.usage.source = AcpUsageSource::Step;
    }
    generation.tool_count = tools;
    if let Some((start, first, end)) = timing {
        generation.started_at_ms = i64::try_from(start).ok();
        generation.ended = end.is_some();
        if let Some(stream) = end.zip(first).and_then(|(end, first)| end.checked_sub(first)) {
            generation.usage.stream_ms = Some(stream);
        }
        generation.first_output_ms = first.or(generation.first_output_ms);
        generation.duration_ms = end.or(generation.duration_ms);
    }
    Ok(())
}

fn step_timing(metadata: &[u8]) -> Option<(u64, Option<u64>, Option<u64>)> {
    let mut cursor = ProtoCursor::new(metadata);
    let mut start = None;
    let mut first = None;
    let mut end = None;
    while !cursor.is_eof() {
        match cursor.read_tag()? {
            (1, 2) => start = duration_ms(cursor.read_bytes()?),
            (6, 2) => first = duration_ms(cursor.read_bytes()?),
            (7, 2) => end = duration_ms(cursor.read_bytes()?),
            (_, wire) => cursor.skip_field(wire)?,
        }
    }
    let start = start.filter(|start| *start > 0)?;
    Some((start, first.and_then(|time| time.checked_sub(start)), end.and_then(|time| time.checked_sub(start))))
}

fn planner_tool_count(payload: &[u8]) -> Option<usize> {
    let mut cursor = ProtoCursor::new(payload);
    let mut count = None;
    while let Some(planner) = cursor.next_message(20)? {
        let mut planner = ProtoCursor::new(planner);
        let count = count.get_or_insert(0);
        while let Some(tool) = planner.next_message(7)? {
            let name = ProtoCursor::new(tool).next_message(2)??;
            if name.is_empty() {
                return None;
            }
            *count += 1;
        }
    }
    count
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
                    step.usage = decode_model_usage(usage_bytes).unwrap_or_default();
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

fn decode_model_usage(bytes: &[u8]) -> Option<StepUsage> {
    let mut usage = StepUsage::default();
    let mut cursor = ProtoCursor::new(bytes);
    while !cursor.is_eof() {
        match cursor.read_tag()? {
            (2, 0) => usage.input_tokens = Some(cursor.read_varint()?),
            (3, 0) => usage.output_tokens = Some(cursor.read_varint()?),
            (4, 0) => usage.cache_write_tokens = Some(cursor.read_varint()?),
            (5, 0) => usage.cache_read_tokens = Some(cursor.read_varint()?),
            (9, 0) => usage.thinking_output_tokens = Some(cursor.read_varint()?),
            (10, 0) => usage.response_output_tokens = Some(cursor.read_varint()?),
            (_, wire) => cursor.skip_field(wire)?,
        }
    }
    Some(usage)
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

#[cfg(test)]
mod generation_tests {
    use super::*;
    use futures::FutureExt as _;
    use language_model::{ModelCallEvent, ModelCallRecord};

    fn database(path: &Path) -> Result<Connection> {
        let database = Connection::open_file(path.to_str().context("invalid test database path")?);
        database.exec(
            "CREATE TABLE gen_metadata(idx INTEGER PRIMARY KEY, data BLOB);
             CREATE TABLE steps(idx INTEGER PRIMARY KEY, step_type INTEGER, status INTEGER, metadata BLOB, error_details BLOB, step_payload BLOB);",
        )?()?;
        Ok(database)
    }

    #[test]
    fn reader_reconciles_partial_rows_and_matches_planner_steps() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("session.db");
        let database = database(&path)?;
        database.exec("INSERT INTO gen_metadata VALUES(0, x'0a06220410011802')")?()?;
        let mut reader = GenerationReader::new(path.clone(), Default::default())?;
        // Index 1 lacks usage; 2 has input and a packed step reference; 3 is complete.
        database.exec(
            "INSERT INTO gen_metadata VALUES
                (1, x'0a00'), (2, x'0a0422021009120108'), (3, x'0a062204100418031009');
             INSERT INTO steps(idx, step_type, metadata, step_payload) VALUES
                (8, 15, x'0a020864320208653a020866', x'a2010a3a031201613a03120162'),
                (9, 15, x'0a02086a', x'a2010f3a031201613a031201623a03120163');",
        )?()?;
        let rows = reader.refresh(false)?.context("new generations")?;
        let [second, third] = rows.as_slice() else { anyhow::bail!("unexpected generations: {rows:?}") };
        assert_eq!((second.index, third.index), (2, 3));
        assert_eq!((second.tool_count, third.tool_count), (Some(2), Some(3)));
        assert_eq!(second.started_at_ms, Some(100_000));
        assert_eq!((second.first_output_ms, second.duration_ms), (Some(1000), Some(2000)));
        assert!(second.ended && !third.ended);
        assert_eq!(second.output_tokens, None);
        assert_eq!(third.cache_write_tokens, None);
        assert!(reader.refresh(false)?.is_none());

        database.exec(
            "UPDATE gen_metadata SET data = x'0a0c220a10031804200028054802' WHERE idx = 1;
             UPDATE gen_metadata SET data = x'0a06220410091807120108' WHERE idx = 2;",
        )?()?;
        let rows = reader.refresh(false)?.context("in-place updates")?;
        let [first, second, _] = rows.as_slice() else { anyhow::bail!("missing late generation") };
        assert_eq!(first.index, 1);
        assert_eq!((first.input_tokens, first.output_tokens), (Some(3), Some(4)));
        assert_eq!((first.cache_write_tokens, first.reasoning_tokens), (Some(0), Some(2)));
        assert_eq!((second.index, second.output_tokens), (2, Some(7)));
        let mut successor = GenerationReader::new(path, reader.database.clone())?;
        database.exec("INSERT INTO gen_metadata VALUES(4, x'0a06220410011802')")?()?;
        let rows = successor.refresh(true)?.context("successor")?;
        assert!(matches!(rows.as_slice(), [row] if row.index == 4 && row.tool_count.is_none()));
        Ok(())
    }

    #[test]
    fn missing_database_and_malformed_usage_do_not_invent_generations() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut reader = GenerationReader::new(directory.path().join("missing.db"), Default::default())?;
        assert!(reader.refresh(true)?.is_none());
        assert!(decode_generation(1, &[10, 5, 34, 3, 16, 1, 24]).is_none());
        assert!(conversation_path("../not-a-session").is_none());
        Ok(())
    }

    #[gpui::test]
    async fn late_commit_after_first_final_read_is_not_lost(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("session.db");
        let database = database(&path).expect("create session");
        let (sender, events) = async_channel::unbounded();
        let call = ModelCall::new(ModelCallRecord { id: "turn".into(), ..Default::default() }, sender);
        let monitor = SessionMonitor::default();
        let stop = watch_generations(&monitor, path.clone(), Some(call), &cx.to_async())
            .await.expect("monitor").stop;
        database.exec("INSERT INTO gen_metadata VALUES(1, x'0a06220410011802')")
            .expect("prepare first")().expect("insert first");
        stop.send(true).expect("finish prompt");
        cx.run_until_parked();
        let (next_sender, next_events) = async_channel::unbounded();
        let next = ModelCall::new(ModelCallRecord::default(), next_sender);
        let async_cx = cx.to_async();
        let mut successor = Box::pin(watch_generations(&monitor, path, Some(next), &async_cx));
        assert!(successor.as_mut().now_or_never().is_none());
        database.exec("INSERT INTO gen_metadata VALUES(2, x'0a06220410031804')")
            .expect("prepare last")().expect("insert last");
        for _ in 0..3 {
            cx.executor().advance_clock(Duration::from_millis(50));
            cx.run_until_parked();
        }
        let stop = successor.await.expect("next monitor").stop;
        database.exec("INSERT INTO gen_metadata VALUES(3, x'0a06220410051806')")
            .expect("prepare next")().expect("insert next");
        drop(stop);
        cx.run_until_parked();
        for _ in 0..2 {
            cx.executor().advance_clock(Duration::from_millis(50));
            cx.run_until_parked();
        }
        let mut finished = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let ModelCallEvent::Finished { record, bodies } = event {
                assert!(bodies.is_none());
                assert_eq!(record.status, ModelCallStatus::Completed);
                finished.push((record.acp_generation, record.total_tokens));
            }
        }
        assert_eq!(finished, [(Some(1), Some(3)), (Some(2), Some(7))]);
        let mut cancelled = Vec::new();
        while let Ok(event) = next_events.try_recv() {
            if let ModelCallEvent::Finished { record, .. } = event {
                assert_eq!(record.status, ModelCallStatus::Cancelled);
                cancelled.push((record.acp_generation, record.total_tokens));
            }
        }
        assert_eq!(cancelled, [(Some(3), Some(11))]);
    }
}
