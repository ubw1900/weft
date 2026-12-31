use crate::{
    AgentMessage, AgentMessageContent, AgentTool, CreatePlanTool, StoreChanges, UserMessage,
    UserMessageContent, plan_document,
};
use acp_thread::{ClientUserMessageId, MentionUri};
use agent_client_protocol::v2::schema as acp_v2;
use agent_settings::AgentProfileId;
use anyhow::{Result, anyhow};
use chrono::{DateTime, Utc};
use collections::{HashMap, HashSet, IndexMap};
use futures::{FutureExt, future::Shared};
use gpui::{BackgroundExecutor, Global, Task};
use indoc::indoc;
use language_model::Speed;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sqlez::{
    bindable::{Bind, Column},
    connection::Connection,
    statement::Statement,
};
use std::{
    io::{BufWriter, Write as _},
    path::Path,
    sync::Arc,
};
use ui::{App, SharedString};
use util::{ResultExt, path_list::PathList};
use zed_env_vars::ZED_STATELESS;

pub type DbMessage = crate::Message;
pub type DbLanguageModel = crate::legacy_thread::SerializedLanguageModel;

#[derive(Debug, Clone)]
pub struct DbThreadMetadata {
    pub id: acp_v2::SessionId,
    pub parent_session_id: Option<acp_v2::SessionId>,
    pub title: SharedString,
    pub updated_at: DateTime<Utc>,
    pub created_at: Option<DateTime<Utc>>,
    /// The workspace folder paths this thread was created against, sorted
    /// lexicographically. Used for grouping threads by project in the sidebar.
    pub folder_paths: PathList,
}

impl From<&DbThreadMetadata> for acp_thread::AgentSessionInfo {
    fn from(meta: &DbThreadMetadata) -> Self {
        Self {
            session_id: meta.id.clone(),
            work_dirs: Some(meta.folder_paths.clone()),
            title: Some(meta.title.clone()),
            updated_at: Some(meta.updated_at),
            created_at: meta.created_at,
            meta: None,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct AntigravityRecovery {
    pub(crate) version: u32,
    pub(crate) thread_id: String,
    pub(crate) synced_up_to: usize,
    pub(crate) history_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cancelled_user_id: Option<ClientUserMessageId>,
    pub(crate) generation: String,
    pub(crate) login_scope: String,
    pub(crate) session: agent_servers::EmbeddedAntigravitySnapshot,
}

impl std::fmt::Debug for AntigravityRecovery {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("AntigravityRecovery").finish_non_exhaustive()
    }
}

impl AntigravityRecovery {
    pub(crate) const VERSION: u32 = 1;

    fn deserialize_optional<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Arc<Self>>, D::Error> {
        // A newer or damaged recovery point must never make local messages unreadable.
        let value = serde_json::Value::deserialize(deserializer)?;
        Ok(serde_json::from_value::<Self>(value).ok()
            .filter(|point| point.version == Self::VERSION && point.synced_up_to > 0)
            .map(Arc::new))
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DbThread {
    pub title: SharedString,
    pub messages: Vec<Arc<DbMessage>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub codemode_store: Vec<(ClientUserMessageId, StoreChanges)>,
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub detailed_summary: Option<SharedString>,
    #[serde(default)]
    pub request_token_usage: HashMap<acp_thread::ClientUserMessageId, language_model::TokenUsage>,
    /// Usage of every request in each turn, summed for the conversation's cache stats.
    #[serde(default)]
    pub turn_token_usage: HashMap<acp_thread::ClientUserMessageId, language_model::TokenUsage>,
    /// A missing entry predates cost tracking; an explicit null means pricing was unavailable.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub turn_cost_usd: HashMap<ClientUserMessageId, Option<f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub antigravity_usage: Option<acp_thread::TokenUsage>,
    #[serde(default)]
    pub model: Option<DbLanguageModel>,
    #[serde(default)]
    pub profile: Option<AgentProfileId>,
    #[serde(default)]
    pub subagent_context: Option<crate::SubagentContext>,
    #[serde(default)]
    pub speed: Option<Speed>,
    #[serde(default)]
    pub thinking_effort: Option<String>,
    #[serde(default)]
    pub context_window: Option<u64>,
    #[serde(default)]
    pub thread_only: bool,
    #[serde(default)]
    pub profile_downgraded_for_restricted_workspace: bool,
    #[serde(default)]
    pub draft_prompt: Option<Vec<acp_v2::ContentBlock>>,
    #[serde(default)]
    pub ui_scroll_position: Option<SerializedScrollPosition>,
    #[serde(default)]
    pub checkpoints: Vec<Arc<action_log::Checkpoint>>,
    #[serde(default)]
    pub checkpoint_blobs: HashMap<String, Arc<str>>,
    #[serde(default)]
    pub goal: Option<crate::goal::Goal>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "AntigravityRecovery::deserialize_optional")]
    pub antigravity_recovery: Option<Arc<AntigravityRecovery>>,
    // This is read from the guard table, never from an asynchronously saved thread blob.
    #[serde(skip)]
    pub antigravity_generation: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SerializedScrollPosition {
    pub item_ix: usize,
    pub offset_in_item: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedThread {
    pub title: SharedString,
    pub messages: Vec<Arc<DbMessage>>,
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub model: Option<DbLanguageModel>,
    pub version: String,
}

impl SharedThread {
    pub const VERSION: &'static str = "1.0.0";

    pub fn from_db_thread(thread: &DbThread) -> Self {
        Self {
            title: thread.title.clone(),
            messages: thread.messages.clone(),
            updated_at: thread.updated_at,
            model: thread.model.clone(),
            version: Self::VERSION.to_string(),
        }
    }

    pub fn to_db_thread(self) -> DbThread {
        DbThread {
            title: format!("🔗 {}", self.title).into(),
            messages: self.messages,
            codemode_store: Vec::new(),
            updated_at: self.updated_at,
            detailed_summary: None,
            request_token_usage: Default::default(),
            turn_token_usage: Default::default(),
            turn_cost_usd: Default::default(),
            antigravity_usage: None,
            model: self.model,
            profile: None,
            subagent_context: None,
            speed: None,
            thinking_effort: None,
            context_window: None,
            thread_only: false,
            profile_downgraded_for_restricted_workspace: false,
            draft_prompt: None,
            ui_scroll_position: None,
            checkpoints: Vec::new(),
            checkpoint_blobs: HashMap::default(),
            goal: None,
            antigravity_recovery: None,
            antigravity_generation: None,
        }
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        const COMPRESSION_LEVEL: i32 = 3;
        let json = serde_json::to_vec(self)?;
        let compressed = zstd::encode_all(json.as_slice(), COMPRESSION_LEVEL)?;
        Ok(compressed)
    }

    pub fn from_bytes(data: &[u8]) -> Result<Self> {
        let decompressed = zstd::decode_all(data)?;
        Ok(serde_json::from_slice(&decompressed)?)
    }
}

impl DbThread {
    pub const VERSION: &'static str = "0.3.0";

    pub fn to_markdown(&self) -> String {
        crate::messages_to_markdown(&self.messages)
    }

    /// Copies the conversation up to (excluding) `before_user_message_id`,
    /// or the whole conversation when it is `None`.
    pub fn fork(mut self, before_user_message_id: Option<&ClientUserMessageId>) -> Result<Self> {
        if let Some(before_user_message_id) = before_user_message_id {
            let position = self
                .messages
                .iter()
                .position(|message| {
                    matches!(&**message, DbMessage::User(UserMessage { id, .. }) if id == before_user_message_id)
                })
                .ok_or_else(|| anyhow!("派生对话失败：未找到截取点对应的用户消息"))?;
            self.messages.truncate(position);
            self.antigravity_usage = None;
            if let Some(goal) = &mut self.goal { goal.truncate_review(position); }
        }

        let user_message_ids = self
            .messages
            .iter()
            .filter_map(|message| match &**message {
                DbMessage::User(UserMessage { id, .. }) => Some(id.clone()),
                _ => None,
            })
            .collect::<HashSet<_>>();
        if before_user_message_id.is_some() && self.goal.as_ref().is_some_and(|goal| {
            goal.start.as_ref().is_none_or(|id| !user_message_ids.contains(id))
        }) {
            self.goal = None;
        }
        let checkpoint_ids = user_message_ids
            .iter()
            .map(|id| id.as_shared_string())
            .collect::<HashSet<_>>();

        self.request_token_usage
            .retain(|id, _| user_message_ids.contains(id));
        self.turn_token_usage
            .retain(|id, _| user_message_ids.contains(id));
        self.turn_cost_usd
            .retain(|id, _| user_message_ids.contains(id));
        self.codemode_store
            .retain(|(id, _)| user_message_ids.contains(id));
        self.checkpoints
            .retain(|checkpoint| checkpoint_ids.contains(&checkpoint.id));
        let referenced_blobs = self
            .checkpoints
            .iter()
            .flat_map(|checkpoint| checkpoint.files.iter())
            .filter_map(|(_, sha)| sha.as_ref())
            .collect::<HashSet<_>>();
        self.checkpoint_blobs
            .retain(|sha, _| referenced_blobs.contains(sha));

        if !self.title.is_empty() {
            self.title = format!("{} (派生)", self.title).into();
        }
        self.detailed_summary = None;
        self.draft_prompt = None;
        self.ui_scroll_position = None;
        self.subagent_context = None;
        self.antigravity_recovery = None;
        self.antigravity_generation = None;
        Ok(self)
    }

    pub fn from_json(json: &[u8]) -> Result<Self> {
        // Skip messages and checkpoint blobs when probing the version instead of building
        // a second in-memory representation of the entire conversation.
        #[derive(Deserialize)]
        struct Header {
            #[serde(default)]
            version: serde_json::Value,
        }
        let header: Header = serde_json::from_slice(json)?;
        if header.version.as_str() != Some(Self::VERSION) {
            return Self::upgrade_from_agent_1(crate::legacy_thread::SerializedThread::from_json(
                json,
            )?);
        }
        let mut thread: Self = serde_json::from_slice(json)?;
        for (owner, writes) in std::mem::take(&mut thread.codemode_store) {
            writes.record(owner, &mut thread.codemode_store);
        }
        Ok(thread)
    }

    fn upgrade_from_agent_1(thread: crate::legacy_thread::SerializedThread) -> Result<Self> {
        let mut messages = Vec::new();
        let mut request_token_usage = HashMap::default();

        let mut last_user_message_id = None;
        for (ix, msg) in thread.messages.into_iter().enumerate() {
            let message = match msg.role {
                language_model::Role::User => {
                    let mut content = Vec::new();

                    // Convert segments to content
                    for segment in msg.segments {
                        match segment {
                            crate::legacy_thread::SerializedMessageSegment::Text { text } => {
                                content.push(UserMessageContent::Text(text));
                            }
                            crate::legacy_thread::SerializedMessageSegment::Thinking {
                                text,
                                ..
                            } => {
                                // User messages don't have thinking segments, but handle gracefully
                                content.push(UserMessageContent::Text(text));
                            }
                            crate::legacy_thread::SerializedMessageSegment::RedactedThinking {
                                ..
                            } => {
                                // User messages don't have redacted thinking, skip.
                            }
                        }
                    }

                    // If no content was added, add context as text if available
                    if content.is_empty() && !msg.context.is_empty() {
                        content.push(UserMessageContent::Text(msg.context));
                    }

                    let id = ClientUserMessageId::new();
                    last_user_message_id = Some(id.clone());

                    crate::Message::User(UserMessage {
                        // MessageId from old format can't be meaningfully converted, so generate a new one
                        id,
                        content: Arc::from(content),
                        authored_text: Vec::new(),
                        approved_plan: None,
                        delegated: None,
                        collaboration_model: None,
                        system_reminder: None,
                        plan_mode: None,
                        plan_build_model: None,
                    })
                }
                language_model::Role::Assistant => {
                    let mut content = Vec::new();

                    // Convert segments to content
                    for segment in msg.segments {
                        match segment {
                            crate::legacy_thread::SerializedMessageSegment::Text { text } => {
                                content.push(AgentMessageContent::Text(text));
                            }
                            crate::legacy_thread::SerializedMessageSegment::Thinking {
                                text,
                                signature,
                            } => {
                                content.push(AgentMessageContent::Thinking { text, signature });
                            }
                            crate::legacy_thread::SerializedMessageSegment::RedactedThinking {
                                data,
                            } => {
                                content.push(AgentMessageContent::RedactedThinking(data));
                            }
                        }
                    }

                    // Convert tool uses
                    let mut tool_names_by_id = HashMap::default();
                    for tool_use in msg.tool_uses {
                        tool_names_by_id.insert(tool_use.id.clone(), tool_use.name.clone());
                        content.push(AgentMessageContent::ToolUse(
                            language_model::LanguageModelToolUse {
                                id: tool_use.id,
                                name: tool_use.name.into(),
                                raw_input: serde_json::to_string(&tool_use.input)
                                    .unwrap_or_default(),
                                input: language_model::LanguageModelToolUseInput::Json(
                                    tool_use.input,
                                ),
                                is_input_complete: true,
                                thought_signature: None,
                            },
                        ));
                    }

                    // Convert tool results
                    let mut tool_results = IndexMap::default();
                    for tool_result in msg.tool_results {
                        let name = tool_names_by_id
                            .remove(&tool_result.tool_use_id)
                            .unwrap_or_else(|| SharedString::from("unknown"));
                        tool_results.insert(
                            tool_result.tool_use_id.clone(),
                            language_model::LanguageModelToolResult {
                                tool_use_id: tool_result.tool_use_id,
                                tool_name: name.into(),
                                is_error: tool_result.is_error,
                                content: vec![tool_result.content],
                                output: tool_result.output,
                                loaded_tools: Vec::new(),
                            },
                        );
                    }

                    if let Some(last_user_message_id) = &last_user_message_id
                        && let Some(token_usage) = thread.request_token_usage.get(ix).copied()
                    {
                        request_token_usage.insert(last_user_message_id.clone(), token_usage);
                    }

                    crate::Message::Agent(AgentMessage {
                        content,
                        tool_results,
                        ..Default::default()
                    })
                }
                language_model::Role::System => {
                    // Skip system messages as they're not supported in the new format
                    continue;
                }
            };

            messages.push(Arc::new(message));
        }

        Ok(Self {
            title: thread.summary,
            messages,
            codemode_store: Vec::new(),
            updated_at: thread.updated_at,
            detailed_summary: match thread.detailed_summary_state {
                crate::legacy_thread::DetailedSummaryState::NotGenerated
                | crate::legacy_thread::DetailedSummaryState::Generating => None,
                crate::legacy_thread::DetailedSummaryState::Generated { text, .. } => Some(text),
            },
            request_token_usage,
            turn_token_usage: HashMap::default(),
            turn_cost_usd: HashMap::default(),
            antigravity_usage: None,
            model: thread.model,
            profile: thread.profile,
            subagent_context: None,
            speed: None,
            thinking_effort: None,
            context_window: None,
            thread_only: false,
            profile_downgraded_for_restricted_workspace: false,
            draft_prompt: None,
            ui_scroll_position: None,
            checkpoints: Vec::new(),
            checkpoint_blobs: HashMap::default(),
            goal: None,
            antigravity_recovery: None,
            antigravity_generation: None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DataType {
    #[serde(rename = "json")]
    Json,
    #[serde(rename = "zstd")]
    Zstd,
}

impl Bind for DataType {
    fn bind(&self, statement: &Statement, start_index: i32) -> Result<i32> {
        let value = match self {
            DataType::Json => "json",
            DataType::Zstd => "zstd",
        };
        value.bind(statement, start_index)
    }
}

impl Column for DataType {
    fn column(statement: &mut Statement, start_index: i32) -> Result<(Self, i32)> {
        let (value, next_index) = String::column(statement, start_index)?;
        let data_type = match value.as_str() {
            "json" => DataType::Json,
            "zstd" => DataType::Zstd,
            _ => anyhow::bail!("Unknown data type: {}", value),
        };
        Ok((data_type, next_index))
    }
}

pub(crate) struct ThreadsDatabase {
    executor: BackgroundExecutor,
    connection: Arc<Mutex<Connection>>,
    /// In production, saves take real time (serialization, zstd, disk I/O) while
    /// the user keeps typing, so new save requests routinely arrive mid-write.
    /// The test executor completes writes instantly, so tests use this gate to
    /// hold a write in flight and interleave more save requests with it.
    #[cfg(test)]
    write_gate: Mutex<Option<Shared<futures::channel::oneshot::Receiver<()>>>>,
    #[cfg(test)]
    save_count: std::sync::atomic::AtomicUsize,
}

const LIST_THREADS_QUERY: &str = "SELECT id, parent_id, folder_paths, folder_paths_order, summary, updated_at, created_at FROM threads ORDER BY updated_at DESC, created_at DESC";

struct GlobalThreadsDatabase(Shared<Task<Result<Arc<ThreadsDatabase>, Arc<anyhow::Error>>>>);

impl Global for GlobalThreadsDatabase {}

impl ThreadsDatabase {
    pub fn connect(cx: &mut App) -> Shared<Task<Result<Arc<ThreadsDatabase>, Arc<anyhow::Error>>>> {
        if let Some(database) = cx.try_global::<GlobalThreadsDatabase>()
            && !matches!(database.0.peek(), Some(Err(_)))
        {
            return database.0.clone();
        }
        let executor = cx.background_executor().clone();
        let task = executor
            .spawn({
                let executor = executor.clone();
                async move {
                    match ThreadsDatabase::new(executor) {
                        Ok(db) => Ok(Arc::new(db)),
                        Err(err) => Err(Arc::new(err)),
                    }
                }
            })
            .shared();

        cx.set_global(GlobalThreadsDatabase(task.clone()));
        task
    }

    pub fn new(executor: BackgroundExecutor) -> Result<Self> {
        let connection = if *ZED_STATELESS {
            Connection::open_memory(Some("THREAD_FALLBACK_DB"))
        } else if cfg!(any(feature = "test-support", test)) {
            // rust stores the name of the test on the current thread.
            // We use this to automatically create a database that will
            // be shared within the test (for the test_retrieve_old_thread)
            // but not with concurrent tests.
            let thread = std::thread::current();
            let test_name = thread.name();
            Connection::open_memory(Some(&format!(
                "THREAD_FALLBACK_{}",
                test_name.unwrap_or_default()
            )))
        } else {
            let sessions_dir = paths::sessions_dir();
            std::fs::create_dir_all(&sessions_dir)?;
            let sqlite_path = sessions_dir.join("threads.db");
            Connection::open_file(&sqlite_path.to_string_lossy())
        };

        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS threads (
                id TEXT PRIMARY KEY,
                summary TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                data_type TEXT NOT NULL,
                data BLOB NOT NULL
            )
        "})?()
        .map_err(|e| e.context("无法创建对话线程表"))?;

        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS antigravity_generations (
                thread_id TEXT PRIMARY KEY,
                generation TEXT NOT NULL
            )
        "})?()?;

        if let Ok(mut s) = connection.exec(indoc! {"
            ALTER TABLE threads ADD COLUMN parent_id TEXT
        "})
        {
            s().ok();
        }

        if let Ok(mut s) = connection.exec(indoc! {"
            ALTER TABLE threads ADD COLUMN folder_paths TEXT;
            ALTER TABLE threads ADD COLUMN folder_paths_order TEXT;
        "})
        {
            s().ok();
        }

        if let Ok(mut s) = connection.exec(indoc! {"
            ALTER TABLE threads ADD COLUMN created_at TEXT;
        "})
        {
            if s().is_ok() {
                connection.exec(indoc! {"
                    UPDATE threads SET created_at = updated_at WHERE created_at IS NULL
                "})?()?;
            }
        }

        // The columns added above are stored after the `data` blob, so reading
        // them from the table walks every thread's overflow pages. This index
        // covers `LIST_THREADS_QUERY`, so listing threads never touches the blobs.
        connection
            .exec(indoc! {"
                CREATE INDEX IF NOT EXISTS threads_list_metadata ON threads (
                    updated_at, created_at, id, parent_id, folder_paths, folder_paths_order, summary
                )
            "})
            .and_then(|mut create_index| create_index())
            .map_err(|e| e.context("Failed to create threads list index"))
            .log_err();

        let db = Self {
            executor,
            connection: Arc::new(Mutex::new(connection)),
            #[cfg(test)]
            write_gate: Mutex::new(None),
            #[cfg(test)]
            save_count: Default::default(),
        };

        Ok(db)
    }

    fn save_thread_sync(
        connection: &Arc<Mutex<Connection>>,
        id: acp_v2::SessionId,
        thread: DbThread,
        folder_paths: &PathList,
    ) -> Result<()> {
        const COMPRESSION_LEVEL: i32 = 3;

        #[derive(Serialize)]
        struct SerializedThread {
            #[serde(flatten)]
            thread: DbThread,
            version: &'static str,
        }

        let generation = thread.antigravity_generation.clone();
        let title = thread.title.to_string();
        let updated_at = thread.updated_at.to_rfc3339();
        let parent_id = thread
            .subagent_context
            .as_ref()
            .map(|ctx| ctx.parent_thread_id.0.clone());
        let serialized_folder_paths = folder_paths.serialize();
        let (folder_paths_str, folder_paths_order_str): (Option<String>, Option<String>) =
            if folder_paths.is_empty() {
                (None, None)
            } else {
                (
                    Some(serialized_folder_paths.paths),
                    Some(serialized_folder_paths.order),
                )
            };
        let mut encoder = zstd::stream::Encoder::new(Vec::new(), COMPRESSION_LEVEL)?;
        {
            let mut writer = BufWriter::new(&mut encoder);
            serde_json::to_writer(
                &mut writer,
                &SerializedThread {
                    thread,
                    version: DbThread::VERSION,
                },
            )?;
            writer.flush()?;
        }
        let compressed = encoder.finish()?;

        let connection = connection.lock();

        let data_type = DataType::Zstd;
        let data = compressed;

        // Use the thread's updated_at as created_at for new threads.
        // This ensures the creation time reflects when the thread was conceptually
        // created, not when it was saved to the database.
        let created_at = updated_at.clone();

        // A queued save from a previous sender must not overwrite the new owner's history.
        let mut insert = connection.exec_bound::<(Arc<str>, Option<Arc<str>>, Option<String>, Option<String>, String, String, DataType, Vec<u8>, String, Option<String>)>(indoc! {"
            INSERT INTO threads (id, parent_id, folder_paths, folder_paths_order, summary, updated_at, data_type, data, created_at)
            SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9
            WHERE ?10 IS (SELECT generation FROM antigravity_generations WHERE thread_id = ?1)
            ON CONFLICT(id) DO UPDATE SET
                parent_id = excluded.parent_id,
                folder_paths = excluded.folder_paths,
                folder_paths_order = excluded.folder_paths_order,
                summary = excluded.summary,
                updated_at = excluded.updated_at,
                data_type = excluded.data_type,
                data = excluded.data
        "})?;

        insert((
            id.0,
            parent_id,
            folder_paths_str,
            folder_paths_order_str,
            title,
            updated_at,
            data_type,
            data,
            created_at,
            generation,
        ))?;

        Ok(())
    }

    pub fn list_threads(&self) -> Task<Result<Vec<DbThreadMetadata>>> {
        let connection = self.connection.clone();

        self.executor.spawn(async move {
            let connection = connection.lock();

            let mut select = connection.select_bound::<(), (
                Arc<str>,
                Option<Arc<str>>,
                Option<String>,
                Option<String>,
                String,
                String,
                Option<String>,
            )>(LIST_THREADS_QUERY)?;

            let rows = select(())?;
            let mut threads = Vec::new();

            for (
                id,
                parent_id,
                folder_paths,
                folder_paths_order,
                summary,
                updated_at,
                created_at,
            ) in rows
            {
                let folder_paths = folder_paths
                    .map(|paths| {
                        PathList::deserialize(&util::path_list::SerializedPathList {
                            paths,
                            order: folder_paths_order.unwrap_or_default(),
                        })
                    })
                    .unwrap_or_default();
                let created_at = created_at
                    .as_deref()
                    .map(DateTime::parse_from_rfc3339)
                    .transpose()?
                    .map(|dt| dt.with_timezone(&Utc));

                threads.push(DbThreadMetadata {
                    id: acp_v2::SessionId::new(id),
                    parent_session_id: parent_id.map(acp_v2::SessionId::new),
                    title: summary.into(),
                    updated_at: DateTime::parse_from_rfc3339(&updated_at)?.with_timezone(&Utc),
                    created_at,
                    folder_paths,
                });
            }

            Ok(threads)
        })
    }

    pub fn load_thread(&self, id: acp_v2::SessionId) -> Task<Result<Option<DbThread>>> {
        self.load_thread_in_project(id, None)
    }

    pub(crate) fn load_thread_in_project(
        &self,
        id: acp_v2::SessionId,
        project_paths: Option<PathList>,
    ) -> Task<Result<Option<DbThread>>> {
        let connection = self.connection.clone();
        self.executor.spawn(async move {
            let connection = connection.lock();
            let mut select = connection.select_row_bound::<Arc<str>, (DataType, Vec<u8>, Option<String>, Option<String>)>(indoc! {"
                SELECT data_type, data, folder_paths, generation FROM threads
                LEFT JOIN antigravity_generations ON thread_id = threads.id WHERE threads.id = ?
            "})?;
            let Some((data_type, data, paths, generation)) = select(id.0.clone())? else {
                return Ok(None);
            };
            let mut thread = Self::deserialize_thread(data_type, data)?;
            thread.antigravity_recovery = thread.antigravity_recovery.filter(|point| {
                point.thread_id == id.0.as_ref()
                    && Some(&point.generation) == generation.as_ref()
                    && point.synced_up_to <= thread.messages.len()
                    && thread.subagent_context.is_none()
            });
            thread.antigravity_generation = generation;
            // After restoration the thread's Project entity is the caller's, not its original one.
            if thread.subagent_context.is_some() && let Some(project_paths) = project_paths {
                anyhow::ensure!(
                    paths.unwrap_or_default() == project_paths.serialize().paths,
                    "无法恢复其他项目的子代理会话"
                );
            }
            Ok(Some(thread))
        })
    }

    pub(crate) fn claim_antigravity_generation(
        &self,
        id: acp_v2::SessionId,
        previous: Option<String>,
        generation: String,
    ) -> Task<Result<()>> {
        let connection = self.connection.clone();
        self.executor.spawn(async move {
            let connection = connection.lock();
            // Invalidate the last checkpoint before the CLI can advance, even if Weft crashes.
            match previous {
                Some(previous) => connection.exec_bound::<(String, Arc<str>, String)>(
                    "UPDATE antigravity_generations SET generation = ? WHERE thread_id = ? AND generation = ?",
                )?((generation, id.0, previous))?,
                None => connection.exec_bound::<(Arc<str>, String)>(
                    "INSERT INTO antigravity_generations VALUES (?, ?) ON CONFLICT(thread_id) DO NOTHING",
                )?((id.0, generation))?,
            }
            anyhow::ensure!(connection.select_row::<i64>("SELECT changes()")?()? == Some(1),
                "此对话的 Antigravity 会话已被其他窗口更新，请重新打开对话");
            Ok(())
        })
    }

    pub fn save_thread(
        &self,
        id: acp_v2::SessionId,
        thread: DbThread,
        folder_paths: PathList,
    ) -> Task<Result<()>> {
        let connection = self.connection.clone();
        #[cfg(test)]
        let write_gate = self.write_gate.lock().clone();
        #[cfg(test)]
        self.save_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        self.executor.spawn(async move {
            #[cfg(test)]
            if let Some(write_gate) = write_gate {
                write_gate.await.ok();
            }
            Self::save_thread_sync(&connection, id, thread, &folder_paths)
        })
    }

    #[cfg(test)]
    pub fn save_count(&self) -> usize {
        self.save_count.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[cfg(test)]
    pub fn set_write_gate(&self, gate: futures::channel::oneshot::Receiver<()>) {
        *self.write_gate.lock() = Some(gate.shared());
    }

    fn deserialize_thread(data_type: DataType, data: Vec<u8>) -> Result<DbThread> {
        let json = match data_type {
            DataType::Zstd => zstd::decode_all(std::io::Cursor::new(data))?,
            DataType::Json => data,
        };
        let mut thread = DbThread::from_json(&json)?;
        // Rebase structured references only. Historical prompt text must stay unchanged.
        for message in &mut thread.messages {
            match Arc::make_mut(message) {
                DbMessage::User(user) => {
                    for item in Arc::make_mut(&mut user.content) {
                        if let UserMessageContent::Mention {
                            uri: MentionUri::Plan { abs_path, .. },
                            ..
                        } = item
                            && let Some(path) = plan_document::relocated_path(abs_path)
                        {
                            *abs_path = path;
                        }
                    }
                }
                DbMessage::Agent(agent) => {
                    for result in agent.tool_results.values_mut() {
                        if result.tool_name.as_ref() == CreatePlanTool::NAME
                            && let Some(serde_json::Value::String(path)) = result
                                .output
                                .as_mut()
                                .and_then(|output| output.get_mut("path"))
                            && let Some(relocated) = plan_document::relocated_path(Path::new(path))
                        {
                            *path = relocated.to_string_lossy().into_owned();
                        }
                    }
                }
                DbMessage::Resume | DbMessage::Compaction(_) => {}
            }
        }
        Ok(thread)
    }

    pub fn delete_thread(&self, id: acp_v2::SessionId) -> Task<Result<()>> {
        let connection = self.connection.clone();

        self.executor.spawn(async move {
            let connection = connection.lock();

            let mut select_children = connection.select_bound::<Arc<str>, Arc<str>>(indoc! {"
                SELECT id FROM threads WHERE parent_id = ?
            "})?;

            // Collect target thread together with all of its transitive
            // subagent threads.
            let mut ids_to_delete = vec![id.0.clone()];
            let mut frontier = vec![id.0.clone()];
            while let Some(parent) = frontier.pop() {
                for child in select_children(parent)? {
                    ids_to_delete.push(child.clone());
                    frontier.push(child);
                }
            }

            let mut delete = connection.exec_bound::<Arc<str>>(indoc! {"
                DELETE FROM threads WHERE id = ?
            "})?;
            let mut delete_generation = connection.exec_bound::<Arc<str>>(
                "DELETE FROM antigravity_generations WHERE thread_id = ?",
            )?;
            connection.with_savepoint("delete_thread", || {
                for thread_id in ids_to_delete {
                    delete_generation(thread_id.clone())?;
                    delete(thread_id)?;
                }
                Ok(())
            })
        })
    }

    pub fn delete_threads(&self) -> Task<Result<()>> {
        let connection = self.connection.clone();

        self.executor.spawn(async move {
            let connection = connection.lock();
            connection.with_savepoint("delete_threads", || {
                connection.exec("DELETE FROM antigravity_generations")?()?;
                connection.exec("DELETE FROM threads")?()?;
                Ok(())
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema as acp;
    use chrono::{DateTime, TimeZone, Utc};
    use collections::HashMap;
    use gpui::TestAppContext;
    use std::sync::Arc;

    #[test]
    fn test_shared_thread_roundtrip() {
        let original = SharedThread {
            title: "测试对话线程".into(),
            messages: vec![],
            updated_at: Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
            model: None,
            version: SharedThread::VERSION.to_string(),
        };

        let bytes = original.to_bytes().expect("Failed to serialize");
        let restored = SharedThread::from_bytes(&bytes).expect("Failed to deserialize");

        assert_eq!(restored.title, original.title);
        assert_eq!(restored.version, original.version);
        assert_eq!(restored.updated_at, original.updated_at);
    }

    #[test]
    fn codemode_store_compacts_same_turn_writes_and_preserves_earlier_turns() {
        use serde_json::json;

        let mut thread = make_thread("Code Mode", Utc::now());
        let first = ClientUserMessageId::new();
        let second = ClientUserMessageId::new();
        for id in [first.clone(), second.clone()] {
            thread.messages.push(Arc::new(DbMessage::User(UserMessage {
                id,
                content: Arc::from([]),
                authored_text: Vec::new(),
                approved_plan: None,
                delegated: None,
                collaboration_model: None,
                system_reminder: None,
                plan_mode: None,
                plan_build_model: None,
            })));
        }

        let mut saved = serde_json::to_value(thread).unwrap();
        saved["version"] = json!(DbThread::VERSION);
        saved["codemode_store"] = json!([
            [first, {"set": {"cursor": 0, "prior": true, "removed": true}, "delete": []}],
            [first, {"set": {"cursor": 1}, "delete": []}],
            [second, {"set": {"cursor": 2, "temporary": true}, "delete": ["prior", "removed"]}],
        ]);
        let mut restored = DbThread::from_json(&serde_json::to_vec(&saved).unwrap()).unwrap();
        assert_eq!(restored.codemode_store.len(), 2);

        let writes: StoreChanges = serde_json::from_value(json!({
            "set": {"prior": false}, "delete": ["removed", "temporary"]
        })).unwrap();
        writes.record(second.clone(), &mut restored.codemode_store);
        assert_eq!(restored.codemode_store.len(), 2);
        let (owner, writes) = restored.codemode_store.last().expect("current turn's changes");
        assert_eq!(owner, &second);
        assert_eq!(serde_json::to_value(writes).unwrap(), json!({
            "set": {"cursor": 2, "prior": false}, "delete": ["removed", "temporary"]
        }));
        assert!(SharedThread::from_db_thread(&restored).to_db_thread().codemode_store.is_empty());

        let fork = restored.fork(Some(&second)).unwrap();
        let mut store = std::collections::BTreeMap::new();
        for (_, writes) in &fork.codemode_store {
            writes.apply(&mut store);
        }
        assert_eq!(store, std::collections::BTreeMap::from([
            ("cursor".into(), json!(1)),
            ("prior".into(), json!(true)),
            ("removed".into(), json!(true)),
        ]));
    }

    fn session_id(value: &str) -> acp_v2::SessionId {
        acp_v2::SessionId::new(Arc::<str>::from(value))
    }

    #[test]
    fn test_session_metadata_preserves_backing_storage() {
        let storage: Arc<str> = Arc::from("  session/雪:\"quoted\"\\opaque  ");
        let metadata = DbThreadMetadata {
            id: acp_v2::SessionId::new(storage.clone()),
            parent_session_id: None,
            title: "Opaque session".into(),
            updated_at: Utc::now(),
            created_at: None,
            folder_paths: PathList::default(),
        };
        let session_info = acp_thread::AgentSessionInfo::from(&metadata);

        assert_eq!(session_info.session_id.0.as_ref(), storage.as_ref());
        assert!(Arc::ptr_eq(&session_info.session_id.0, &storage));
        assert!(Arc::ptr_eq(&metadata.id.0, &storage));
    }

    #[gpui::test]
    async fn test_session_ids_preserve_legacy_persistence(cx: &mut TestAppContext) {
        let database = ThreadsDatabase::new(cx.executor()).expect("create database");
        let thread_id = session_id("  session/雪:\"quoted\"\\opaque  ");
        let parent_id = session_id("  parent/雪:\"quoted\"\\opaque  ");
        let legacy_json = serde_json::json!({
            "version": "0.3.0",
            "title": "Legacy subagent",
            "messages": [],
            "updated_at": "2024-01-01T00:00:00Z",
            "subagent_context": {
                "parent_thread_id": parent_id.0.as_ref(),
                "depth": 1,
            },
        });
        {
            let connection = database.connection.lock();
            let mut insert = connection
                .exec_bound::<(Arc<str>, Arc<str>, Vec<u8>)>(indoc! {"
                    INSERT INTO threads (id, parent_id, summary, updated_at, data_type, data)
                    VALUES (?1, ?2, 'Legacy subagent', '2024-01-01T00:00:00Z', 'json', ?3)
                "})
                .expect("prepare legacy row");
            insert((
                thread_id.0.clone(),
                parent_id.0.clone(),
                serde_json::to_vec(&legacy_json).expect("encode legacy JSON"),
            ))
            .expect("insert legacy row");
        }

        let restored = database
            .load_thread(thread_id.clone())
            .await
            .expect("load legacy row")
            .expect("legacy row exists");
        assert_eq!(
            serde_json::to_value(&restored.subagent_context).expect("encode restored context"),
            legacy_json["subagent_context"]
        );
        let entries = database.list_threads().await.expect("list legacy row");
        let metadata = entries.first().expect("legacy metadata exists");
        assert_eq!(metadata.id, thread_id);
        assert_eq!(metadata.parent_session_id.as_ref(), Some(&parent_id));

        database
            .save_thread(thread_id.clone(), restored, PathList::default())
            .await
            .expect("save with v2 session IDs");
        {
            let connection = database.connection.lock();
            let mut select = connection
                .select_bound::<Arc<str>, (String, String, DataType, Vec<u8>)>(
                    "SELECT id, parent_id, data_type, data FROM threads WHERE id = ?",
                )
                .expect("prepare saved row query");
            let rows = select(thread_id.0.clone()).expect("query saved row");
            let (stored_id, stored_parent_id, data_type, data) =
                rows.first().expect("saved row exists");
            assert_eq!(stored_id, thread_id.0.as_ref());
            assert_eq!(stored_parent_id, parent_id.0.as_ref());
            assert_eq!(*data_type, DataType::Zstd);
            let json = zstd::decode_all(data.as_slice()).expect("decompress saved JSON");
            let saved_json: serde_json::Value =
                serde_json::from_slice(&json).expect("decode saved JSON");
            assert_eq!(saved_json["version"], legacy_json["version"]);
            assert_eq!(
                saved_json["subagent_context"],
                legacy_json["subagent_context"]
            );
        }

        database
            .delete_thread(thread_id.clone())
            .await
            .expect("delete using v2 ID");
        assert!(
            database
                .load_thread(thread_id)
                .await
                .expect("load deleted row")
                .is_none()
        );
    }

    fn make_thread(title: &str, updated_at: DateTime<Utc>) -> DbThread {
        DbThread {
            title: title.to_string().into(),
            messages: Vec::new(),
            codemode_store: Vec::new(),
            updated_at,
            detailed_summary: None,
            request_token_usage: HashMap::default(),
            turn_token_usage: HashMap::default(),
            turn_cost_usd: HashMap::default(),
            antigravity_usage: None,
            model: None,
            profile: None,
            subagent_context: None,
            speed: None,
            thinking_effort: None,
            context_window: None,
            thread_only: false,
            profile_downgraded_for_restricted_workspace: false,
            draft_prompt: None,
            ui_scroll_position: None,
            checkpoints: Vec::new(),
            checkpoint_blobs: HashMap::default(),
            goal: None,
            antigravity_recovery: None,
            antigravity_generation: None,
        }
    }

    #[gpui::test]
    async fn test_save_thread_stores_versioned_json(cx: &mut TestAppContext) {
        let database = ThreadsDatabase::new(cx.executor()).unwrap();
        let thread_id = session_id("versioned-thread");
        let mut thread = make_thread(
            "Thread \"雪\"",
            Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
        );
        thread.detailed_summary = Some(
            "A long summary with \"quotes\", \\ and 雪\n"
                .repeat(8192)
                .into(),
        );
        let expected = serde_json::to_value(&thread).unwrap();

        database
            .save_thread(thread_id.clone(), thread, PathList::default())
            .await
            .unwrap();

        let (data_type, data) = {
            let connection = database.connection.lock();
            let mut select = connection
                .select_bound::<Arc<str>, (DataType, Vec<u8>)>(
                    "SELECT data_type, data FROM threads WHERE id = ?",
                )
                .unwrap();
            select(thread_id.0).unwrap().into_iter().next().unwrap()
        };
        assert_eq!(data_type, DataType::Zstd);
        let json = zstd::decode_all(data.as_slice()).unwrap();
        let saved_json: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(saved_json["version"], DbThread::VERSION);
        let restored = DbThread::from_json(&json).unwrap();
        assert_eq!(serde_json::to_value(restored).unwrap(), expected);
    }

    #[gpui::test]
    async fn test_list_threads_orders_by_created_at(cx: &mut TestAppContext) {
        let database = ThreadsDatabase::new(cx.executor()).unwrap();

        let older_id = session_id("thread-a");
        let newer_id = session_id("thread-b");

        let older_thread = make_thread(
            "Thread A",
            Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
        );
        let newer_thread = make_thread(
            "对话线程 B",
            Utc.with_ymd_and_hms(2024, 1, 2, 0, 0, 0).unwrap(),
        );

        database
            .save_thread(older_id.clone(), older_thread, PathList::default())
            .await
            .unwrap();
        database
            .save_thread(newer_id.clone(), newer_thread, PathList::default())
            .await
            .unwrap();

        let entries = database.list_threads().await.unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, newer_id);
        assert_eq!(entries[1].id, older_id);
    }

    #[gpui::test]
    async fn test_list_threads_reads_only_the_index(cx: &mut TestAppContext) {
        let database = ThreadsDatabase::new(cx.executor()).unwrap();

        let plan = database
            .connection
            .lock()
            .select::<(i32, i32, i32, String)>(&format!("EXPLAIN QUERY PLAN {LIST_THREADS_QUERY}"))
            .unwrap()()
        .unwrap();
        let details = plan
            .into_iter()
            .map(|(_, _, _, detail)| detail)
            .collect::<Vec<_>>();
        assert_eq!(
            details,
            ["SCAN threads USING COVERING INDEX threads_list_metadata"]
        );
    }

    #[gpui::test]
    async fn test_save_thread_replaces_metadata(cx: &mut TestAppContext) {
        let database = ThreadsDatabase::new(cx.executor()).unwrap();

        let thread_id = session_id("thread-a");
        let original_thread = make_thread(
            "对话线程 A",
            Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
        );
        let updated_thread = make_thread(
            "对话线程 B",
            Utc.with_ymd_and_hms(2024, 1, 2, 0, 0, 0).unwrap(),
        );

        database
            .save_thread(thread_id.clone(), original_thread, PathList::default())
            .await
            .unwrap();
        database
            .save_thread(thread_id.clone(), updated_thread, PathList::default())
            .await
            .unwrap();

        let entries = database.list_threads().await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, thread_id);
        assert_eq!(entries[0].title.as_ref(), "对话线程 B");
        assert_eq!(
            entries[0].updated_at,
            Utc.with_ymd_and_hms(2024, 1, 2, 0, 0, 0).unwrap()
        );
        assert!(entries[0].created_at.is_some(), "created_at 应已被填充");
    }

    #[test]
    fn test_subagent_context_defaults_to_none() {
        let json = r#"{
            "title": "Old Thread",
            "messages": [],
            "updated_at": "2024-01-01T00:00:00Z"
        }"#;

        let db_thread: DbThread = serde_json::from_str(json).expect("Failed to deserialize");

        assert!(
            db_thread.subagent_context.is_none(),
            "旧版对话线程在没有 subagent_context 时应默认为 None"
        );
    }

    #[test]
    fn test_draft_prompt_defaults_to_none() {
        let json = r#"{
            "title": "Old Thread",
            "messages": [],
            "updated_at": "2024-01-01T00:00:00Z"
        }"#;

        let db_thread: DbThread = serde_json::from_str(json).expect("Failed to deserialize");

        assert!(
            db_thread.draft_prompt.is_none(),
            "没有 draft_prompt 字段的旧版对话线程应默认为 None"
        );
    }

    #[gpui::test]
    async fn test_draft_prompt_preserves_legacy_and_v2_content(cx: &mut TestAppContext) {
        let legacy_draft = serde_json::to_value(vec![
            acp::ContentBlock::Text(acp::TextContent::new("legacy draft")),
            acp::ContentBlock::ResourceLink(acp::ResourceLink::new("file", "file:///a.md")),
        ])
        .expect("serialize v1 draft");
        let mut thread: DbThread = serde_json::from_value(serde_json::json!({
            "title": "Draft Thread",
            "messages": [],
            "updated_at": "2024-01-01T00:00:00Z",
            "draft_prompt": legacy_draft,
        }))
        .expect("decode legacy thread with v2 draft blocks");
        assert_eq!(
            serde_json::to_value(&thread.draft_prompt).expect("serialize decoded draft"),
            legacy_draft
        );

        let extension = serde_json::json!({
            "type": "_draft_card",
            "payload": {"items": [1, {"enabled": true}], "optional": null},
            "_meta": {"source": "draft", "nested": {"version": 2}},
        });
        let extension_block: acp_v2::ContentBlock =
            serde_json::from_value(extension.clone()).expect("decode v2-only draft block");
        assert!(matches!(extension_block, acp_v2::ContentBlock::Other(_)));
        thread
            .draft_prompt
            .as_mut()
            .expect("legacy draft exists")
            .push(extension_block);
        let mut expected = legacy_draft.as_array().expect("draft is an array").clone();
        expected.push(extension);

        let database = ThreadsDatabase::new(cx.executor()).expect("create database");
        let thread_id = session_id("draft-thread");
        database
            .save_thread(thread_id.clone(), thread, PathList::default())
            .await
            .expect("save mixed-version draft");
        let restored = database
            .load_thread(thread_id)
            .await
            .expect("load draft")
            .expect("saved thread exists");
        assert_eq!(
            serde_json::to_value(restored.draft_prompt).expect("serialize restored draft"),
            serde_json::Value::Array(expected)
        );
    }

    #[gpui::test]
    async fn test_delete_thread_deletes_subagent_threads(cx: &mut TestAppContext) {
        let database = ThreadsDatabase::new(cx.executor()).unwrap();

        let parent_id = session_id("parent-thread");
        let child_id = session_id("child-thread");
        let grandchild_id = session_id("grandchild-thread");
        let unrelated_id = session_id("unrelated-thread");

        let parent_thread = make_thread(
            "父对话线程",
            Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
        );

        let mut child_thread = make_thread(
            "子子代理对话线程",
            Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
        );
        child_thread.subagent_context = Some(crate::SubagentContext {
            parent_thread_id: parent_id.clone(),
            batch_context: None,
            depth: 1,
            outcomes: Vec::new(),
            allowed_tools: None,
            instructions: None,
        });

        let mut grandchild_thread = make_thread(
            "孙子代理对话线程",
            Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
        );
        grandchild_thread.subagent_context = Some(crate::SubagentContext {
            parent_thread_id: child_id.clone(),
            batch_context: None,
            depth: 2,
            outcomes: Vec::new(),
            allowed_tools: None,
            instructions: None,
        });

        let unrelated_thread = make_thread(
            "无关对话线程",
            Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
        );

        for (id, thread) in [
            (parent_id.clone(), parent_thread),
            (child_id.clone(), child_thread),
            (grandchild_id.clone(), grandchild_thread),
            (unrelated_id.clone(), unrelated_thread),
        ] {
            database
                .save_thread(id, thread, PathList::default())
                .await
                .unwrap();
        }

        database.delete_thread(parent_id.clone()).await.unwrap();

        let remaining = database.list_threads().await.unwrap();
        let remaining_ids: Vec<_> = remaining.iter().map(|thread| thread.id.clone()).collect();
        assert_eq!(remaining_ids, vec![unrelated_id]);
    }

    #[gpui::test]
    async fn test_subagent_context_roundtrips_through_save_load(cx: &mut TestAppContext) {
        let database = ThreadsDatabase::new(cx.executor()).unwrap();

        let parent_id = session_id("parent-thread");
        let child_id = session_id("child-thread");

        let mut child_thread = make_thread(
            "子代理对话线程",
            Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
        );
        child_thread.subagent_context = Some(crate::SubagentContext {
            parent_thread_id: parent_id.clone(),
            batch_context: None,
            depth: 2,
            outcomes: Vec::new(),
            allowed_tools: Some(crate::SubagentTools {
                builtin: vec!["read_file".into(), "grep".into()],
                mcp: false,
                project_only: false,
            }),
            instructions: Some("Only search.".into()),
        });

        database
            .save_thread(child_id.clone(), child_thread, PathList::default())
            .await
            .unwrap();

        let other_project = PathList::new(&[std::path::Path::new("other-project")]);
        assert!(database.load_thread_in_project(child_id.clone(), Some(other_project)).await.is_err());
        let loaded = database
            .load_thread_in_project(child_id, Some(PathList::default()))
            .await
            .unwrap()
            .expect("对话线程应存在");

        let context = loaded.subagent_context.expect("subagent_context 应被恢复");
        assert_eq!(context.parent_thread_id, parent_id);
        assert_eq!(context.depth, 2);
        assert_eq!(
            context.allowed_tools,
            Some(crate::SubagentTools {
                builtin: vec!["read_file".into(), "grep".into()],
                mcp: false,
                project_only: false,
            })
        );
        assert_eq!(context.instructions.as_deref(), Some("Only search."));
    }

    #[gpui::test]
    async fn test_non_subagent_thread_has_no_subagent_context(cx: &mut TestAppContext) {
        let database = ThreadsDatabase::new(cx.executor()).unwrap();

        let thread_id = session_id("regular-thread");
        let thread = make_thread(
            "普通对话线程",
            Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
        );

        database
            .save_thread(thread_id.clone(), thread, PathList::default())
            .await
            .unwrap();

        let loaded = database
            .load_thread(thread_id)
            .await
            .unwrap()
            .expect("对话线程应存在");

        assert!(
            loaded.subagent_context.is_none(),
            "普通对话线程不应包含 subagent_context"
        );
    }

    #[gpui::test]
    async fn test_folder_paths_roundtrip(cx: &mut TestAppContext) {
        let database = ThreadsDatabase::new(cx.executor()).unwrap();

        let thread_id = session_id("folder-thread");
        let thread = make_thread(
            "文件夹对话线程",
            Utc.with_ymd_and_hms(2024, 6, 15, 12, 0, 0).unwrap(),
        );

        let folder_paths = PathList::new(&[
            std::path::PathBuf::from("/home/user/project-a"),
            std::path::PathBuf::from("/home/user/project-b"),
        ]);

        database
            .save_thread(thread_id.clone(), thread, folder_paths.clone())
            .await
            .unwrap();

        let threads = database.list_threads().await.unwrap();
        assert_eq!(threads.len(), 1);
    }

    #[gpui::test]
    async fn test_folder_paths_empty_when_not_set(cx: &mut TestAppContext) {
        let database = ThreadsDatabase::new(cx.executor()).unwrap();

        let thread_id = session_id("no-folder-thread");
        let thread = make_thread(
            "无文件夹对话线程",
            Utc.with_ymd_and_hms(2024, 6, 15, 12, 0, 0).unwrap(),
        );

        database
            .save_thread(thread_id.clone(), thread, PathList::default())
            .await
            .unwrap();

        let threads = database.list_threads().await.unwrap();
        assert_eq!(threads.len(), 1);
    }

    #[test]
    fn test_scroll_position_defaults_to_none() {
        let json = r#"{
            "title": "Old Thread",
            "messages": [],
            "updated_at": "2024-01-01T00:00:00Z"
        }"#;

        let db_thread: DbThread = serde_json::from_str(json).expect("Failed to deserialize");

        assert!(
            db_thread.ui_scroll_position.is_none(),
            "没有 scroll_position 字段的旧版对话线程应默认为 None"
        );
    }

    #[gpui::test]
    async fn test_scroll_position_roundtrips_through_save_load(cx: &mut TestAppContext) {
        let database = ThreadsDatabase::new(cx.executor()).unwrap();

        let thread_id = session_id("thread-with-scroll");

        let mut thread = make_thread(
            "带滚动位置的对话线程",
            Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
        );
        thread.ui_scroll_position = Some(SerializedScrollPosition {
            item_ix: 42,
            offset_in_item: 13.5,
        });

        database
            .save_thread(thread_id.clone(), thread, PathList::default())
            .await
            .unwrap();

        let loaded = database
            .load_thread(thread_id)
            .await
            .unwrap()
            .expect("对话线程应存在");

        let scroll = loaded.ui_scroll_position.expect("scroll_position 应被恢复");
        assert_eq!(scroll.item_ix, 42);
        assert!((scroll.offset_in_item - 13.5).abs() < f32::EPSILON);
    }
}
