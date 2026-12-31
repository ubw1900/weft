use std::{ops::Range, path::Path, sync::Arc};

use acp_thread::{AcpThread, AgentThreadEntry, AssistantMessageChunk, ToolCall, ToolCallStatus};
use action_log::DiffStats;
use agent::ThreadStore;
use agent_client_protocol::v2::schema as acp_v2;
use agent_settings::AgentSettings;
use collections::{HashMap, HashSet};
use editor::{Editor, EditorEvent, EditorMode, HiddenUnstagedDiffHunkRenderer};
use gpui::{
    AnyEntity, App, AppContext as _, Corners, Entity, EntityId, EventEmitter, FocusHandle,
    Focusable, ScrollHandle, TextStyleRefinement, WeakEntity, Window,
};
use language::language_settings::SoftWrap;
use markdown::Markdown;
use multi_buffer::MultiBuffer;
use project::{AgentId, Project, project_settings::DiagnosticSeverity};
use rope::Point;
use settings::{Settings as _, ThinkingBlockDisplay};
use terminal_view::TerminalView;
use theme_settings::ThemeSettings;
use ui::{Context, TextSize};
use workspace::Workspace;

use crate::conversation_view::grep_output::GrepOutput;
use crate::message_editor::{MessageEditor, MessageEditorEvent, SharedSessionCapabilities};


/// Top padding, in rems, inside agent terminals.
pub(crate) const TERMINAL_CONTENT_TOP_PADDING: f32 = 0.25;
pub(crate) const DIFF_PREVIEW_LINES: usize = 4;
pub(crate) const DIFF_EXPANDED_LINES: usize = 24;
pub(crate) const DIFF_PREVIEW_GROUP: &str = "diff-preview";
pub(crate) const DIFF_SCROLLBAR_WIDTH: gpui::Pixels = gpui::px(6.);

/// Maps an entry index through the removal of `removed` (a contiguous range of
/// entries), returning `None` if the index referred to a removed entry.
pub(crate) fn reindex_after_removal(index: usize, removed: &Range<usize>) -> Option<usize> {
    if index < removed.start {
        Some(index)
    } else if index < removed.end {
        None
    } else {
        Some(index - removed.len())
    }
}

/// Maximum number of restored historical edit cards automatically expanded on thread open.
const MAX_RESTORED_AUTO_EXPANDED_EDIT_CARDS: usize = 2;

/// How much of a tool call's content to materialize while syncing an entry.
#[derive(Clone, Copy)]
enum ToolCallSync {
    /// Live updates: materialize visible content and run terminal lifecycle.
    Live,
    /// Thread restore: skip content that is not visible and defer visible tool-call
    /// views until their row is actually rendered or expanded.
    Restore { auto_expand_edit_card: bool },
    /// First view after expansion: materialize without re-running terminal
    /// lifecycle, which would collapse the card again.
    Materialize,
}

pub struct EntryViewState {
    pub(crate) transcript_only: bool,
    workspace: WeakEntity<Workspace>,
    project: WeakEntity<Project>,
    thread_store: Option<Entity<ThreadStore>>,
    entries: Vec<Entry>,
    session_capabilities: SharedSessionCapabilities,
    agent_id: AgentId,
    expanded_thinking_blocks: HashSet<(usize, usize)>,
    auto_expanded_thinking_block: Option<(usize, usize)>,
    user_toggled_thinking_blocks: HashSet<(usize, usize)>,
    expanded_compactions: HashSet<usize>,
    /// Turns the user opened or closed, keyed by the turn's first entry after its prompt.
    turn_open_overrides: HashMap<usize, bool>,
    /// Step groups the user opened, keyed by their first `(entry_ix, chunk_ix)`.
    expanded_step_groups: HashSet<(usize, usize)>,
    expanded_tool_calls: HashSet<acp_v2::ToolCallId>,
    // Keep loaded previews across scrolls: rebuilding a diff asynchronously can briefly
    // leave its row empty and change the scroll position.
    materialized_diff_entries: HashSet<usize>,
}

#[derive(Default)]
pub(crate) struct EntryExpansions {
    thinking: HashSet<(usize, usize)>,
    toggled_thinking: HashSet<(usize, usize)>,
    compactions: HashSet<usize>,
    turns: HashMap<usize, bool>,
    steps: HashSet<(usize, usize)>,
    tools: HashSet<acp_v2::ToolCallId>,
}

impl EntryViewState {
    pub fn new(
        workspace: WeakEntity<Workspace>,
        project: WeakEntity<Project>,
        thread_store: Option<Entity<ThreadStore>>,
        session_capabilities: SharedSessionCapabilities,
        agent_id: AgentId,
    ) -> Self {
        Self {
            transcript_only: false,
            workspace,
            project,
            thread_store,
            entries: Vec::new(),
            session_capabilities,
            agent_id,
            expanded_thinking_blocks: HashSet::default(),
            auto_expanded_thinking_block: None,
            user_toggled_thinking_blocks: HashSet::default(),
            expanded_compactions: HashSet::default(),
            turn_open_overrides: HashMap::default(),
            expanded_step_groups: HashSet::default(),
            expanded_tool_calls: HashSet::default(),
            materialized_diff_entries: HashSet::default(),
        }
    }

    pub(crate) fn copy_expansions(&self) -> EntryExpansions {
        EntryExpansions {
            thinking: self.expanded_thinking_blocks.clone(),
            toggled_thinking: self.user_toggled_thinking_blocks.clone(),
            compactions: self.expanded_compactions.clone(),
            turns: self.turn_open_overrides.clone(),
            steps: self.expanded_step_groups.clone(),
            tools: self.expanded_tool_calls.clone(),
        }
    }

    pub(crate) fn restore_expansions(&mut self, state: EntryExpansions) {
        self.expanded_thinking_blocks = state.thinking;
        self.user_toggled_thinking_blocks = state.toggled_thinking;
        self.expanded_compactions = state.compactions;
        self.turn_open_overrides = state.turns;
        self.expanded_step_groups = state.steps;
        self.expanded_tool_calls = state.tools;
    }

    pub(crate) fn is_tool_call_expanded(&self, tool_call_id: &acp_v2::ToolCallId) -> bool {
        self.expanded_tool_calls.contains(tool_call_id)
    }

    pub(crate) fn is_tool_call_expandable(&self, tool_call: &ToolCall) -> bool {
        !(matches!(tool_call.kind(), acp_v2::ToolKind::Read)
            && matches!(
                tool_call.status(),
                ToolCallStatus::Pending | ToolCallStatus::InProgress | ToolCallStatus::Completed
            )
            && !tool_call
                .content()
                .iter()
                .any(|content| content.image().is_some()))
    }

    pub(crate) fn is_tool_call_content_visible(&self, tool_call: &ToolCall) -> bool {
        self.is_tool_call_expandable(tool_call)
            && (self.is_tool_call_expanded(&tool_call.id) || tool_call.authorization_id().is_some())
    }

    pub(crate) fn expand_tool_call(&mut self, tool_call_id: acp_v2::ToolCallId) {
        self.expanded_tool_calls.insert(tool_call_id);
    }

    pub(crate) fn collapse_tool_call(&mut self, tool_call_id: &acp_v2::ToolCallId) {
        self.expanded_tool_calls.remove(tool_call_id);
    }

    pub(crate) fn toggle_tool_call_expansion(&mut self, tool_call_id: &acp_v2::ToolCallId) {
        if !self.expanded_tool_calls.remove(tool_call_id) {
            self.expanded_tool_calls.insert(tool_call_id.clone());
        }
    }

    pub(crate) fn is_compaction_expanded(&self, entry_ix: usize) -> bool {
        self.expanded_compactions.contains(&entry_ix)
    }

    pub(crate) fn collapse_compaction(&mut self, entry_ix: usize) {
        self.expanded_compactions.remove(&entry_ix);
    }

    pub(crate) fn toggle_compaction_expansion(&mut self, entry_ix: usize) {
        if !self.expanded_compactions.remove(&entry_ix) {
            self.expanded_compactions.insert(entry_ix);
        }
    }

    pub(crate) fn turn_open_override(&self, turn_start: usize) -> Option<bool> {
        self.turn_open_overrides.get(&turn_start).copied()
    }

    pub(crate) fn set_turn_open(&mut self, turn_start: usize, is_open: bool) {
        self.turn_open_overrides.insert(turn_start, is_open);
    }

    pub(crate) fn is_step_group_expanded(&self, start: (usize, usize)) -> bool {
        self.expanded_step_groups.contains(&start)
    }

    pub(crate) fn toggle_step_group_expansion(&mut self, start: (usize, usize)) {
        if !self.expanded_step_groups.remove(&start) {
            self.expanded_step_groups.insert(start);
        }
    }

    pub(crate) fn clear_auto_expand_tracking(&mut self) {
        self.auto_expanded_thinking_block = None;
    }

    pub(crate) fn is_auto_expanded_thinking_block(&self, key: (usize, usize)) -> bool {
        self.auto_expanded_thinking_block == Some(key)
    }

    /// Returns the entries whose thinking block changed, for the caller to remeasure.
    pub(crate) fn auto_expand_streaming_thought(
        &mut self,
        thread: &AcpThread,
        cx: &App,
    ) -> Vec<usize> {
        let thinking_display = AgentSettings::get_global(cx).thinking_display;

        if !matches!(
            thinking_display,
            ThinkingBlockDisplay::Auto | ThinkingBlockDisplay::Preview
        ) {
            return Vec::new();
        }

        let last_ix = thread.entries().len().saturating_sub(1);
        let key = match thread.entries().get(last_ix) {
            Some(AgentThreadEntry::AssistantMessage(message)) => match message.chunks.last() {
                Some(AssistantMessageChunk::Thought { .. }) => {
                    Some((last_ix, message.chunks.len() - 1))
                }
                _ => None,
            },
            _ => None,
        };

        let previous = self.auto_expanded_thinking_block;
        if let Some(key) = key {
            if previous != Some(key) {
                self.auto_expanded_thinking_block = Some(key);
                self.expanded_thinking_blocks.insert(key);
                return previous
                    .map(|(ix, _)| ix)
                    .into_iter()
                    .chain([key.0])
                    .collect();
            }
        } else if let Some(previous) = previous {
            if thinking_display == ThinkingBlockDisplay::Auto
                && !self.user_toggled_thinking_blocks.contains(&previous)
            {
                self.expanded_thinking_blocks.remove(&previous);
            }
            self.auto_expanded_thinking_block = None;
            return vec![previous.0];
        }

        Vec::new()
    }

    pub(crate) fn toggle_thinking_block_expansion(&mut self, key: (usize, usize), cx: &App) {
        match AgentSettings::get_global(cx).thinking_display {
            ThinkingBlockDisplay::Auto => {
                let is_open = self.expanded_thinking_blocks.contains(&key)
                    || self.user_toggled_thinking_blocks.contains(&key);

                if is_open {
                    self.expanded_thinking_blocks.remove(&key);
                    self.user_toggled_thinking_blocks.remove(&key);
                } else {
                    self.expanded_thinking_blocks.insert(key);
                    self.user_toggled_thinking_blocks.insert(key);
                }
            }
            ThinkingBlockDisplay::Preview => {
                let is_user_expanded = self.user_toggled_thinking_blocks.contains(&key);
                let is_in_expanded_set = self.expanded_thinking_blocks.contains(&key);

                if is_user_expanded {
                    self.user_toggled_thinking_blocks.remove(&key);
                    self.expanded_thinking_blocks.remove(&key);
                } else if is_in_expanded_set {
                    self.user_toggled_thinking_blocks.insert(key);
                } else {
                    self.expanded_thinking_blocks.insert(key);
                    self.user_toggled_thinking_blocks.insert(key);
                }
            }
            ThinkingBlockDisplay::AlwaysExpanded => {
                if self.user_toggled_thinking_blocks.contains(&key) {
                    self.user_toggled_thinking_blocks.remove(&key);
                } else {
                    self.user_toggled_thinking_blocks.insert(key);
                }
            }
            ThinkingBlockDisplay::AlwaysCollapsed => {
                if self.user_toggled_thinking_blocks.contains(&key) {
                    self.user_toggled_thinking_blocks.remove(&key);
                    self.expanded_thinking_blocks.remove(&key);
                } else {
                    self.expanded_thinking_blocks.insert(key);
                    self.user_toggled_thinking_blocks.insert(key);
                }
            }
        }
    }

    pub(crate) fn thinking_block_state(&self, key: (usize, usize), cx: &App) -> (bool, bool) {
        let is_user_toggled = self.user_toggled_thinking_blocks.contains(&key);
        let is_in_expanded_set = self.expanded_thinking_blocks.contains(&key);

        match AgentSettings::get_global(cx).thinking_display {
            ThinkingBlockDisplay::Auto => {
                let is_open = is_user_toggled || is_in_expanded_set;
                (is_open, false)
            }
            ThinkingBlockDisplay::Preview => {
                let is_open = is_user_toggled || is_in_expanded_set;
                let is_constrained = is_in_expanded_set && !is_user_toggled;
                (is_open, is_constrained)
            }
            ThinkingBlockDisplay::AlwaysExpanded => (!is_user_toggled, false),
            ThinkingBlockDisplay::AlwaysCollapsed => (is_user_toggled, false),
        }
    }

    pub fn entry(&self, index: usize) -> Option<&Entry> {
        self.entries.get(index)
    }

    /// Whether a restored tool call still waits to build its visible views.
    pub(crate) fn has_deferred_views(&self, index: usize) -> bool {
        matches!(self.entries.get(index), Some(Entry::ToolCall(entry)) if entry.views_deferred)
    }

    pub fn sync_entry(
        &mut self,
        index: usize,
        thread: &Entity<AcpThread>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_entry_inner(index, thread, window, ToolCallSync::Live, cx);
    }

    /// Restores every entry in `thread`, auto-expanding at most the last few
    /// historical edit cards (within the last turn, when `expand_edit_card` is enabled)
    /// and deferring view materialization until rendered or opened.
    pub fn sync_entries_initial(
        &mut self,
        thread: &Entity<AcpThread>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = thread.read(cx).entries().len();
        let auto_expand_indices = if AgentSettings::get_global(cx).expand_edit_card {
            let entries = thread.read(cx).entries();
            let last_turn_start = entries
                .iter()
                .rposition(|entry| matches!(entry, AgentThreadEntry::UserMessage(_)))
                .unwrap_or(0);
            let mut indices = HashSet::default();
            for (ix, entry) in entries
                .iter()
                .enumerate()
                .skip(last_turn_start)
                .rev()
            {
                if let AgentThreadEntry::ToolCall(tool_call) = entry
                    && tool_call_has_diff_content(tool_call)
                {
                    indices.insert(ix);
                    if indices.len() >= MAX_RESTORED_AUTO_EXPANDED_EDIT_CARDS {
                        break;
                    }
                }
            }
            indices
        } else {
            HashSet::default()
        };

        for index in 0..count {
            self.sync_entry_inner(
                index,
                thread,
                window,
                ToolCallSync::Restore {
                    auto_expand_edit_card: auto_expand_indices.contains(&index),
                },
                cx,
            );
        }
    }

    /// Like [`Self::sync_entry`], but skips the views of tool calls that are not
    /// visible and defers the visible ones to [`Self::has_deferred_views`].
    /// Used when restoring a thread's history.
    pub fn sync_entry_initial(
        &mut self,
        index: usize,
        thread: &Entity<AcpThread>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_entry_inner(
            index,
            thread,
            window,
            ToolCallSync::Restore {
                auto_expand_edit_card: false,
            },
            cx,
        );
    }

    /// Materializes a tool call's diff and terminal views without running the
    /// terminal lifecycle, which would collapse an expanded card again.
    pub fn materialize_entry(
        &mut self,
        index: usize,
        thread: &Entity<AcpThread>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_entry_inner(index, thread, window, ToolCallSync::Materialize, cx);
    }

    fn sync_entry_inner(
        &mut self,
        index: usize,
        thread: &Entity<AcpThread>,
        window: &mut Window,
        tool_call_sync: ToolCallSync,
        cx: &mut Context<Self>,
    ) {
        let materialize_tool_calls = matches!(
            tool_call_sync,
            ToolCallSync::Live | ToolCallSync::Materialize
        );
        let run_terminal_lifecycle = matches!(
            tool_call_sync,
            ToolCallSync::Live | ToolCallSync::Restore { .. }
        );
        let Some(thread_entry) = thread.read(cx).entries().get(index) else {
            return;
        };

        match thread_entry {
            AgentThreadEntry::UserMessage(message) => {
                let can_edit = thread.read(cx).can_edit_user_message(message, cx);
                let source_version = message.content.source_version();
                let source_blocks = message.content.source_blocks().to_vec();
                let source_is_representable = source_blocks
                    .iter()
                    .all(acp_thread::content::can_convert_to_v1);
                let is_editable = can_edit && source_is_representable;
                let eager_materialize = matches!(tool_call_sync, ToolCallSync::Live);
                enum UserMessageAction {
                    UpdateExisting {
                        editor: Entity<MessageEditor>,
                        synced_source_version: acp_thread::MessageContentVersion,
                    },
                    MaterializeIntoExisting,
                    SyncVersionOnly,
                    CreateNew,
                }
                let action = match self.entries.get(index) {
                    Some(Entry::UserMessage {
                        editor: Some(editor),
                        synced_source_version,
                        ..
                    }) => UserMessageAction::UpdateExisting {
                        editor: editor.clone(),
                        synced_source_version: *synced_source_version,
                    },
                    Some(Entry::UserMessage { editor: None, .. }) => {
                        if eager_materialize {
                            UserMessageAction::MaterializeIntoExisting
                        } else {
                            UserMessageAction::SyncVersionOnly
                        }
                    }
                    _ => UserMessageAction::CreateNew,
                };
                match action {
                    UserMessageAction::UpdateExisting {
                        editor,
                        synced_source_version,
                    } => {
                        // Read-only messages cannot hold drafts, so focus must not
                        // block new content, nor should unchanged content reset their selection.
                        let was_read_only = editor.read(cx).editor().read(cx).read_only(cx);
                        let should_refresh = (!was_read_only
                            || synced_source_version != source_version)
                            && (!is_editable || !editor.focus_handle(cx).is_focused(window));
                        editor.update(cx, |editor, cx| editor.set_read_only(!is_editable, cx));
                        if should_refresh {
                            editor.update(cx, |editor, cx| {
                                editor.set_source_message(source_blocks, window, cx);
                            });
                            if let Some(Entry::UserMessage {
                                synced_source_version,
                                ..
                            }) = self.entries.get_mut(index)
                            {
                                *synced_source_version = source_version;
                            }
                        }
                    }
                    UserMessageAction::MaterializeIntoExisting => {
                        let message_editor = self.build_user_message_editor(
                            index,
                            source_blocks,
                            is_editable,
                            window,
                            cx,
                        );
                        if let Some(Entry::UserMessage {
                            editor,
                            synced_source_version,
                            ..
                        }) = self.entries.get_mut(index)
                        {
                            *editor = Some(message_editor);
                            *synced_source_version = source_version;
                        }
                    }
                    UserMessageAction::SyncVersionOnly => {
                        if let Some(Entry::UserMessage {
                            synced_source_version,
                            ..
                        }) = self.entries.get_mut(index)
                        {
                            *synced_source_version = source_version;
                        }
                    }
                    UserMessageAction::CreateNew => {
                        let focus_handle = cx.focus_handle();
                        let editor = if eager_materialize {
                            Some(self.build_user_message_editor(
                                index,
                                source_blocks,
                                is_editable,
                                window,
                                cx,
                            ))
                        } else {
                            None
                        };
                        self.set_entry(
                            index,
                            Entry::UserMessage {
                                editor,
                                focus_handle,
                                synced_source_version: source_version,
                            },
                        );
                    }
                }
            }
            AgentThreadEntry::ToolCall(tool_call) => {
                let id = tool_call.id.clone();
                // Restored edits never emit `NewDiff`, so only auto-expand the capped
                // set of recent edits selected during initial history restore.
                if matches!(
                    tool_call_sync,
                    ToolCallSync::Restore {
                        auto_expand_edit_card: true
                    }
                ) && AgentSettings::get_global(cx).expand_edit_card
                    && tool_call_has_diff_content(tool_call)
                {
                    self.expand_tool_call(id.clone());
                }
                let content_visible = self.is_tool_call_content_visible(tool_call);
                // Defer visible restored tool calls (both root and subagent threads)
                // until their row or subagent card actually renders.
                let defer_views = matches!(tool_call_sync, ToolCallSync::Restore { .. })
                    && content_visible;
                let materialize_content =
                    materialize_tool_calls || (content_visible && !defer_views);
                let terminals = tool_call.terminals().cloned().collect::<Vec<_>>();
                let diffs = tool_call.diffs().cloned().collect::<Vec<_>>();
                let patch_hunk_buffers = tool_call
                    .content()
                    .iter()
                    .filter_map(|content| match content {
                        acp_thread::ToolCallContent::DiffPatch { render, .. } => {
                            Some(&render.files)
                        }
                        _ => None,
                    })
                    .flat_map(|files| files.iter().flat_map(|file| &file.hunks))
                    .map(|hunk| (hunk.buffer.clone(), hunk.path.clone()))
                    .collect::<Vec<_>>();
                let patch_hunk_ids: HashSet<_> = patch_hunk_buffers
                    .iter()
                    .map(|(buffer, _)| buffer.entity_id())
                    .collect();
                // Live updates also drive hidden terminal and diff lifecycles. Text previews
                // only need to be built when shown; opening the card materializes them.
                let show_details = materialize_content
                    && (content_visible
                        || matches!(tool_call_sync, ToolCallSync::Materialize)
                        || thread.read(cx).pending_permission_requests().any(|request| {
                            matches!(
                                request.generic_request().and_then(|request| request.subject.as_ref()),
                                Some(acp_v2::RequestPermissionSubject::ToolCall(subject))
                                    if subject.tool_call.tool_call_id == id
                            )
                        }));
                let (grep_output, grep_output_is_new) = if GrepOutput::is_grep(tool_call) {
                    match self.entries.get(index) {
                        Some(Entry::ToolCall(entry))
                            if entry
                                .grep_output
                                .as_ref()
                                .is_some_and(|grep| grep.is_parsed_from(tool_call)) =>
                        {
                            (entry.grep_output.clone(), false)
                        }
                        _ => (GrepOutput::parse(tool_call, show_details).map(Arc::new), true),
                    }
                } else {
                    (None, false)
                };
                let grep_output_to_highlight = grep_output
                    .clone()
                    .filter(|_| show_details && grep_output_is_new);
                let combined_output_parts = (show_details && grep_output.is_none())
                    .then(|| combined_tool_output_parts(tool_call, cx))
                    .flatten();
                let raw_input_source = (show_details && tool_call_shows_raw_input(tool_call))
                    .then(|| tool_call.raw_input.as_ref().and_then(acp_thread::raw_output_text))
                    .flatten();
                let is_tool_call_completed =
                    matches!(tool_call.status(), acp_thread::ToolCallStatus::Completed);
                let language_registry = (combined_output_parts.is_some()
                    || raw_input_source.is_some())
                .then(|| {
                    self.project
                        .upgrade()
                        .map(|project| project.read(cx).languages().clone())
                })
                .flatten();

                // Populate deferred ACP v2 patch hunks before creating their editors so
                // the initial layout already contains the hunk excerpts.
                if materialize_content && !patch_hunk_ids.is_empty() {
                    thread.update(cx, |thread, cx| {
                        thread.ensure_entry_patch_hunks_populated(index, cx);
                    });
                }

                let tool_call_entry =
                    if let Some(Entry::ToolCall(tool_call)) = self.entries.get_mut(index) {
                        tool_call
                    } else {
                        self.set_entry(
                            index,
                            Entry::ToolCall(ToolCallEntry {
                                content: HashMap::default(),
                                patch_hunk_ids: HashSet::default(),
                                restored_view_ids: HashSet::default(),
                                views_deferred: false,
                                focus_handle: cx.focus_handle(),
                                output_scroll_handle: ScrollHandle::new(),
                                combined_output: None,
                                combined_output_parts: Vec::new(),
                                raw_input: None,

                                grep_output: None,
                            }),
                        );
                        let Some(Entry::ToolCall(tool_call)) = self.entries.get_mut(index) else {
                            unreachable!()
                        };
                        tool_call
                    };
                let ToolCallEntry {
                    content: views,
                    restored_view_ids,
                    ..
                } = tool_call_entry;

                let emit_new_view_events = matches!(tool_call_sync, ToolCallSync::Live);

                let mut has_releasable_diff = false;
                if materialize_content {
                    for terminal in terminals {
                        let terminal_id = terminal.entity_id();
                        match views.entry(terminal_id) {
                            collections::hash_map::Entry::Vacant(entry) => {
                                let element = create_terminal(
                                    self.workspace.clone(),
                                    self.project.clone(),
                                    terminal,
                                    self.transcript_only,
                                    window,
                                    cx,
                                )
                                .into_any();
                                let was_restored = restored_view_ids.remove(&terminal_id);
                                if emit_new_view_events && !was_restored {
                                    cx.emit(EntryViewEvent {
                                        entry_index: index,
                                        view_event: ViewEvent::NewTerminal(id.clone()),
                                    });
                                }
                                entry.insert(element);
                            }
                            collections::hash_map::Entry::Occupied(_entry) => {
                                let terminal = terminal.read(cx);
                                if run_terminal_lifecycle
                                    && is_tool_call_completed
                                    && terminal.is_process_backed()
                                    && terminal.output().is_none()
                                {
                                    cx.emit(EntryViewEvent {
                                        entry_index: index,
                                        view_event: ViewEvent::TerminalMovedToBackground(
                                            id.clone(),
                                        ),
                                    });
                                }
                            }
                        }
                    }

                    for diff in diffs {
                        let diff_id = diff.entity_id();
                        if let collections::hash_map::Entry::Vacant(entry) = views.entry(diff_id) {
                            let multibuffer = diff.update(cx, |diff, cx| diff.multibuffer(cx));
                            cx.observe(&multibuffer, move |_, _, cx| {
                                cx.emit(EntryViewEvent {
                                    entry_index: index,
                                    view_event: ViewEvent::DiffChanged,
                                });
                            })
                            .detach();
                            let path = diff.read(cx).file_path(cx);
                            let editor = create_multibuffer_diff_editor(multibuffer, path, index, window, cx);
                            let was_restored = restored_view_ids.remove(&diff_id);
                            if emit_new_view_events && !was_restored {
                                cx.emit(EntryViewEvent {
                                    entry_index: index,
                                    view_event: ViewEvent::NewDiff(id.clone()),
                                });
                            }
                            entry.insert(editor.into_any());
                        }
                        if diff.read(cx).can_release_resolved() {
                            has_releasable_diff = true;
                        }
                    }
                    for (buffer, path) in patch_hunk_buffers {
                        let buffer_id = buffer.entity_id();
                        if let collections::hash_map::Entry::Vacant(entry) = views.entry(buffer_id)
                        {
                            cx.observe(&buffer, move |_, _, cx| {
                                cx.emit(EntryViewEvent {
                                    entry_index: index,
                                    view_event: ViewEvent::DiffChanged,
                                });
                            })
                            .detach();
                            let editor = create_multibuffer_diff_editor(buffer, Some(path), index, window, cx);
                            let was_restored = restored_view_ids.remove(&buffer_id);
                            if emit_new_view_events && !was_restored {
                                cx.emit(EntryViewEvent {
                                    entry_index: index,
                                    view_event: ViewEvent::NewDiff(id.clone()),
                                });
                            }
                            entry.insert(editor.into_any());
                        }
                        has_releasable_diff = true;
                    }
                } else {
                    restored_view_ids.extend(terminals.iter().map(|terminal| terminal.entity_id()));
                    restored_view_ids.extend(diffs.iter().map(|diff| diff.entity_id()));
                    restored_view_ids.extend(patch_hunk_ids.iter().copied());
                }
                if let Some(Entry::ToolCall(entry)) = self.entries.get_mut(index) {
                    for stale_id in entry.patch_hunk_ids.difference(&patch_hunk_ids) {
                        entry.content.remove(stale_id);
                        entry.restored_view_ids.remove(stale_id);
                    }
                    entry.patch_hunk_ids = patch_hunk_ids;
                    entry.views_deferred = defer_views;
                    entry.grep_output = grep_output;

                    if materialize_content {
                        match raw_input_source {
                            Some(source) => {
                                if let Some(markdown) = &entry.raw_input {
                                    if markdown.read(cx).source().as_ref() != source.as_str() {
                                        markdown.update(cx, |markdown, cx| {
                                            markdown.replace(source, cx)
                                        });
                                    }
                                } else {
                                    let language_registry = language_registry.clone();
                                    entry.raw_input = Some(cx.new(|cx| {
                                        Markdown::new_deferred(source, language_registry, cx)
                                    }));
                                }
                            }
                            None => entry.raw_input = None,
                        }
                        match combined_output_parts {
                            Some(parts) => {
                                if let Some(markdown) = &entry.combined_output {
                                    // Streamed output only grows its last part, so only that
                                    // growth is appended instead of rebuilding the whole source.
                                    if entry.combined_output_parts != parts {
                                        if let Some(appended) = combined_tool_output_appended(
                                            &entry.combined_output_parts,
                                            &parts,
                                            cx,
                                        ) {
                                            markdown.update(cx, |markdown, cx| {
                                                markdown.append(&appended, cx)
                                            });
                                        } else {
                                            let source = combined_tool_output_source(&parts, cx);
                                            if !markdown.read(cx).source_eq(&source) {
                                                markdown.update(cx, |markdown, cx| {
                                                    markdown.replace(source, cx)
                                                });
                                            }
                                        }
                                    }
                                } else {
                                    let source = combined_tool_output_source(&parts, cx);
                                    entry.combined_output = Some(cx.new(|cx| {
                                        Markdown::new_deferred(source, language_registry, cx)
                                    }));
                                }
                                entry.combined_output_parts = parts;
                            }
                            None => {
                                entry.combined_output = None;
                                entry.combined_output_parts = Vec::new();
                            }
                        }
                    }
                }
                if has_releasable_diff {
                    self.materialized_diff_entries.insert(index);
                }
                if let Some(grep_output) = grep_output_to_highlight {
                    self.highlight_grep_output(index, grep_output, cx);
                }
            }
            AgentThreadEntry::Elicitation(_) => {
                if !matches!(self.entries.get(index), Some(Entry::Elicitation { .. })) {
                    self.set_entry(
                        index,
                        Entry::Elicitation {
                            focus_handle: cx.focus_handle(),
                        },
                    );
                }
            }
            AgentThreadEntry::SessionMessage(_) => {
                if !matches!(self.entries.get(index), Some(Entry::SessionMessage { .. })) {
                    self.set_entry(
                        index,
                        Entry::SessionMessage {
                            focus_handle: cx.focus_handle(),
                        },
                    );
                }
            }
            AgentThreadEntry::AssistantMessage(message) => {
                let entry = if let Some(Entry::AssistantMessage(entry)) =
                    self.entries.get_mut(index)
                {
                    entry
                } else {
                    self.set_entry(
                        index,
                        Entry::AssistantMessage(AssistantMessageEntry {
                            scroll_handles_by_chunk_index: HashMap::default(),
                            last_thought_source_version: None,
                            focus_handle: cx.focus_handle(),
                        }),
                    );
                    let Some(Entry::AssistantMessage(entry)) = self.entries.get_mut(index) else {
                        unreachable!()
                    };
                    entry
                };
                entry.sync(message);
            }
            AgentThreadEntry::ContextCompaction(_) => {
                if !matches!(self.entries.get(index), Some(Entry::ContextCompaction)) {
                    self.set_entry(index, Entry::ContextCompaction);
                }
            }
        };
    }

    /// Colors grep result lines by their files' languages once those load, then has the row
    /// drawn again. Files whose language isn't known stay plain.
    fn highlight_grep_output(
        &self,
        index: usize,
        grep_output: Arc<GrepOutput>,
        cx: &mut Context<Self>,
    ) {
        let Some(project) = self.project.upgrade() else {
            return;
        };
        let registry = project.read(cx).languages().clone();
        let loads = grep_output
            .files_with_lines()
            .filter_map(|(file_ix, path)| {
                let language_id = registry.language_for_file_path(Path::new(path))?;
                Some((file_ix, registry.load_language(language_id)))
            })
            .collect::<Vec<_>>();
        if loads.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let mut languages = Vec::with_capacity(loads.len());
            for (file_ix, load) in loads {
                if let Ok(Ok(language)) = load.await {
                    languages.push((file_ix, language));
                }
            }
            cx.background_spawn(async move {
                for (file_ix, language) in languages {
                    grep_output.highlight_file(file_ix, &language);
                }
            })
            .await;
            this.update(cx, |_, cx| {
                cx.emit(EntryViewEvent {
                    entry_index: index,
                    view_event: ViewEvent::OutputHighlighted,
                });
            })
            .ok();
        })
        .detach();
    }

    fn set_entry(&mut self, index: usize, entry: Entry) {
        if index == self.entries.len() {
            self.entries.push(entry);
        } else {
            self.entries[index] = entry;
        }
    }

    pub fn remove(&mut self, range: Range<usize>) {
        self.entries.drain(range.clone());

        self.expanded_compactions = self
            .expanded_compactions
            .iter()
            .filter_map(|&entry_ix| reindex_after_removal(entry_ix, &range))
            .collect();
        self.turn_open_overrides = self
            .turn_open_overrides
            .iter()
            .filter_map(|(&entry_ix, &is_open)| {
                reindex_after_removal(entry_ix, &range).map(|entry_ix| (entry_ix, is_open))
            })
            .collect();
        self.expanded_step_groups = self
            .expanded_step_groups
            .iter()
            .filter_map(|&(entry_ix, chunk_ix)| {
                reindex_after_removal(entry_ix, &range).map(|entry_ix| (entry_ix, chunk_ix))
            })
            .collect();
        self.expanded_thinking_blocks = self
            .expanded_thinking_blocks
            .iter()
            .filter_map(|&(entry_ix, chunk_ix)| {
                reindex_after_removal(entry_ix, &range).map(|entry_ix| (entry_ix, chunk_ix))
            })
            .collect();
        self.user_toggled_thinking_blocks = self
            .user_toggled_thinking_blocks
            .iter()
            .filter_map(|&(entry_ix, chunk_ix)| {
                reindex_after_removal(entry_ix, &range).map(|entry_ix| (entry_ix, chunk_ix))
            })
            .collect();
        self.auto_expanded_thinking_block =
            self.auto_expanded_thinking_block
                .and_then(|(entry_ix, chunk_ix)| {
                    reindex_after_removal(entry_ix, &range).map(|entry_ix| (entry_ix, chunk_ix))
                });
        self.materialized_diff_entries = self
            .materialized_diff_entries
            .iter()
            .filter_map(|&entry_ix| reindex_after_removal(entry_ix, &range))
            .collect();
    }

    /// Unloads materialized finalized diff editors and releases their backing `Buffer`/Tree-sitter
    /// state for a single entry, marking it deferred so it re-materializes transparently if shown
    /// again later. Returns `true` if at least one diff view was released.
    pub(crate) fn release_finalized_diff_views(
        &mut self,
        index: usize,
        thread: &Entity<AcpThread>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(AgentThreadEntry::ToolCall(tool_call)) = thread.read(cx).entries().get(index)
        else {
            return false;
        };
        if !matches!(
            tool_call.status(),
            ToolCallStatus::Completed | ToolCallStatus::Failed
        ) {
            return false;
        }
        let diffs: Vec<_> = tool_call.diffs().cloned().collect();
        let has_patch_hunks = tool_call.content().iter().any(|content| {
            matches!(
                content,
                acp_thread::ToolCallContent::DiffPatch { render, .. }
                    if render.files.iter().any(|file| !file.hunks.is_empty())
            )
        });
        if diffs.is_empty() && !has_patch_hunks {
            return false;
        }

        let Some(Entry::ToolCall(tool_call_entry)) = self.entries.get_mut(index) else {
            return false;
        };

        let mut released_any = false;
        for diff in diffs {
            let diff_id = diff.entity_id();
            let can_release = diff.read(cx).can_release_resolved();
            if can_release {
                if tool_call_entry.content.remove(&diff_id).is_some() {
                    tool_call_entry.restored_view_ids.insert(diff_id);
                    released_any = true;
                }
                if diff.update(cx, |diff, _| diff.release_resolved()) {
                    released_any = true;
                }
            }
        }
        if has_patch_hunks {
            let patch_hunk_ids: Vec<_> = tool_call_entry.patch_hunk_ids.iter().copied().collect();
            for hunk_id in patch_hunk_ids {
                if tool_call_entry.content.remove(&hunk_id).is_some() {
                    tool_call_entry.restored_view_ids.insert(hunk_id);
                    released_any = true;
                }
            }
            if thread.update(cx, |thread, cx| thread.release_entry_patch_hunks(index, cx)) {
                released_any = true;
            }
        }

        if released_any {
            tool_call_entry.views_deferred = true;
            self.materialized_diff_entries.remove(&index);
        }
        released_any
    }

    fn build_user_message_editor(
        &self,
        index: usize,
        source_blocks: Vec<acp_v2::ContentBlock>,
        is_editable: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<MessageEditor> {
        let message_editor = cx.new(|cx| {
            let mut editor = MessageEditor::new(
                self.workspace.clone(),
                self.project.clone(),
                self.thread_store.clone(),
                self.session_capabilities.clone(),
                self.agent_id.clone(),
                "编辑消息 - @ 添加上下文",
                editor::EditorMode::AutoHeight {
                    min_lines: 1,
                    max_lines: None,
                },
                window,
                cx,
            );
            if !is_editable {
                editor.set_read_only(true, cx);
            }
            editor.set_source_message(source_blocks, window, cx);
            editor
        });
        cx.subscribe(&message_editor, move |_, editor, event, cx| {
            cx.emit(EntryViewEvent {
                entry_index: index,
                view_event: ViewEvent::MessageEditorEvent(editor, event.clone()),
            })
        })
        .detach();
        message_editor
    }

    /// Ensures a historical `UserMessage` entry has a materialized `MessageEditor`
    /// when the user clicks to edit it.
    pub(crate) fn ensure_user_message_editor(
        &mut self,
        index: usize,
        thread: &Entity<AcpThread>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<MessageEditor>> {
        let Some(AgentThreadEntry::UserMessage(message)) = thread.read(cx).entries().get(index)
        else {
            return None;
        };
        let can_edit = thread.read(cx).can_edit_user_message(message, cx);
        let source_blocks = message.content.source_blocks().to_vec();
        let source_version = message.content.source_version();
        let source_is_representable = source_blocks
            .iter()
            .all(acp_thread::content::can_convert_to_v1);
        let is_editable = can_edit && source_is_representable;

        if let Some(Entry::UserMessage {
            editor: Some(existing),
            ..
        }) = self.entries.get(index)
        {
            return Some(existing.clone());
        }

        let message_editor =
            self.build_user_message_editor(index, source_blocks, is_editable, window, cx);
        if let Some(Entry::UserMessage {
            editor,
            synced_source_version,
            ..
        }) = self.entries.get_mut(index)
        {
            *editor = Some(message_editor.clone());
            *synced_source_version = source_version;
        } else {
            self.set_entry(
                index,
                Entry::UserMessage {
                    editor: Some(message_editor.clone()),
                    focus_handle: cx.focus_handle(),
                    synced_source_version: source_version,
                },
            );
        }
        Some(message_editor)
    }

    /// Drops idle historical `UserMessage` editors back to their lightweight read-only state
    /// to release their backing `Editor`/`MultiBuffer`/`Buffer` and Markdown Tree-sitter trees.
    pub(crate) fn release_idle_user_message_editors(
        &mut self,
        keep_index: Option<usize>,
    ) -> usize {
        let mut released = 0;
        for (ix, entry) in self.entries.iter_mut().enumerate() {
            if keep_index == Some(ix) {
                continue;
            }
            if let Entry::UserMessage { editor, .. } = entry
                && editor.take().is_some()
            {
                released += 1;
            }
        }
        released
    }

    /// Releases all materialized finalized diff and patch-hunk views for this thread,
    /// used when the thread moves to the background or the panel is hidden.
    pub(crate) fn release_all_finalized_diff_views(
        &mut self,
        thread: &Entity<AcpThread>,
        cx: &mut Context<Self>,
    ) -> usize {
        let mut released = 0;
        for entry_ix in std::mem::take(&mut self.materialized_diff_entries) {
            if self.release_finalized_diff_views(entry_ix, thread, cx) {
                released += 1;
            }
        }
        released
    }

    pub fn agent_ui_font_size_changed(&mut self, cx: &mut App) {
        for entry in self.entries.iter() {
            match entry {
                Entry::UserMessage { .. }
                | Entry::AssistantMessage { .. }
                | Entry::SessionMessage { .. }
                | Entry::Elicitation { .. }
                | Entry::ContextCompaction => {}
                Entry::ToolCall(ToolCallEntry { content, .. }) => {
                    for view in content.values() {
                        if let Ok(diff_editor) = view.clone().downcast::<Editor>() {
                            diff_editor.update(cx, |diff_editor, cx| {
                                diff_editor.set_text_style_refinement(
                                    diff_editor_text_style_refinement(cx),
                                );
                                cx.notify();
                            })
                        }
                    }
                }
            }
        }
    }
}

impl EventEmitter<EntryViewEvent> for EntryViewState {}

pub struct EntryViewEvent {
    pub entry_index: usize,
    pub view_event: ViewEvent,
}

pub enum ViewEvent {
    NewDiff(acp_v2::ToolCallId),
    DiffChanged,
    /// A tool call's output gained syntax highlighting and needs drawing again.
    OutputHighlighted,
    NewTerminal(acp_v2::ToolCallId),
    TerminalMovedToBackground(acp_v2::ToolCallId),
    MessageEditorEvent(Entity<MessageEditor>, MessageEditorEvent),
    OpenDiffLocation {
        path: String,
        position: Point,
        split: bool,
    },
}

#[derive(Debug)]
pub struct AssistantMessageEntry {
    scroll_handles_by_chunk_index: HashMap<usize, ScrollHandle>,
    last_thought_source_version: Option<acp_thread::MessageContentVersion>,
    focus_handle: FocusHandle,
}

impl AssistantMessageEntry {
    pub fn scroll_handle_for_chunk(&self, ix: usize) -> Option<ScrollHandle> {
        self.scroll_handles_by_chunk_index.get(&ix).cloned()
    }

    pub fn sync(&mut self, message: &acp_thread::AssistantMessage) {
        if let Some(acp_thread::AssistantMessageChunk::Thought { block, .. }) =
            message.chunks.last()
            && self.last_thought_source_version != Some(block.source_version())
        {
            let ix = message.chunks.len() - 1;
            let handle = self.scroll_handles_by_chunk_index.entry(ix).or_default();
            handle.scroll_to_bottom();
            self.last_thought_source_version = Some(block.source_version());
        }
    }
}

#[derive(Debug)]
pub struct ToolCallEntry {
    content: HashMap<EntityId, AnyEntity>,
    patch_hunk_ids: HashSet<EntityId>,
    restored_view_ids: HashSet<EntityId>,
    /// Restored with visible content whose views wait for the row to render.
    views_deferred: bool,
    focus_handle: FocusHandle,
    output_scroll_handle: ScrollHandle,
    /// Output made of file links and code blocks, such as grep results, as one Markdown, so
    /// its blocks are virtualized and only the matches scrolled into view are built.
    combined_output: Option<Entity<Markdown>>,
    /// The parts `combined_output` was built from.
    combined_output_parts: Vec<CombinedOutputPart>,
    raw_input: Option<Entity<Markdown>>,

    /// A native grep call's parsed parameters and results, shown in place of its output.
    grep_output: Option<Arc<GrepOutput>>,
}

pub(crate) fn tool_call_shows_raw_input(tool_call: &ToolCall) -> bool {
    let is_edit = matches!(tool_call.kind(), acp_v2::ToolKind::Edit)
        || tool_call.diffs().next().is_some()
        || tool_call
            .content()
            .iter()
            .any(|content| matches!(content, acp_thread::ToolCallContent::DiffPatch { .. }));
    !matches!(tool_call.kind(), acp_v2::ToolKind::Execute)
        && !is_edit
        && !tool_call
            .content()
            .iter()
            .any(|content| content.image().is_some())
}

/// A part of a tool call's combined output: a file link's Markdown, or a Markdown block with
/// the key of the source it had (see `Markdown::source_key`).
#[derive(Clone, Debug, PartialEq)]
enum CombinedOutputPart {
    Link(String),
    Markdown {
        markdown: Entity<Markdown>,
        source_key: (usize, usize),
    },
}

/// The parts of a tool call's output shown as one Markdown, when it consists of file links
/// and Markdown blocks only.
fn combined_tool_output_parts(tool_call: &ToolCall, cx: &App) -> Option<Vec<CombinedOutputPart>> {
    let content = tool_call.content();
    if content.len() <= 2 {
        return None;
    }
    let mut has_link = false;
    let mut parts = Vec::with_capacity(content.len());
    for content in content {
        let acp_thread::ToolCallContent::ContentBlock { block, .. } = content else {
            return None;
        };
        let view = block.as_view();
        if let Some(link) = view.resource_link() {
            has_link = true;
            // Labeled like the link buttons: file links by name, others by URI.
            let label = if link.uri.starts_with("file://") {
                link.name.as_str()
            } else {
                link.uri.as_str()
            };
            let mut source = String::from("[");
            for character in label.chars() {
                if matches!(character, '\\' | '[' | ']' | '*' | '_' | '`' | '<' | '>') {
                    source.push('\\');
                }
                source.push(character);
            }
            source.push_str("](<");
            source.push_str(&link.uri);
            source.push_str(">)");
            parts.push(CombinedOutputPart::Link(source));
        } else if let Some(markdown) = view.markdown() {
            parts.push(CombinedOutputPart::Markdown {
                markdown: markdown.clone(),
                source_key: markdown.read(cx).source_key(),
            });
        } else {
            return None;
        }
    }
    has_link.then_some(parts)
}

fn combined_tool_output_source(parts: &[CombinedOutputPart], cx: &App) -> String {
    let mut source = String::new();
    for part in parts {
        if !source.is_empty() {
            source.push_str("\n\n");
        }
        match part {
            CombinedOutputPart::Link(link) => source.push_str(link),
            CombinedOutputPart::Markdown { markdown, .. } => {
                for chunk in markdown.read(cx).source_chunks() {
                    source.push_str(chunk);
                }
            }
        }
    }
    source
}

/// The text appended to the combined output since it was built from `previous`, when output
/// streamed in only at its end: its last part, a Markdown block, grew, and parts were added
/// after it. The combined output is never empty, since it has a link.
fn combined_tool_output_appended(
    previous: &[CombinedOutputPart],
    parts: &[CombinedOutputPart],
    cx: &App,
) -> Option<String> {
    let (previous_last, previous_rest) = previous.split_last()?;
    let (last, rest) = parts.get(previous_rest.len()..)?.split_first()?;
    if parts.get(..previous_rest.len())? != previous_rest {
        return None;
    }
    let mut appended = String::new();
    if previous_last != last {
        let (
            CombinedOutputPart::Markdown {
                markdown: previous_markdown,
                source_key: (previous_generation, previous_len),
            },
            CombinedOutputPart::Markdown {
                markdown,
                source_key: (generation, len),
            },
        ) = (previous_last, last)
        else {
            return None;
        };
        if previous_markdown != markdown || previous_generation != generation || previous_len > len
        {
            return None;
        }
        appended.push_str(&markdown.read(cx).source_since(*previous_len)?);
    }
    for part in rest {
        appended.push_str("\n\n");
        match part {
            CombinedOutputPart::Link(link) => appended.push_str(link),
            CombinedOutputPart::Markdown { markdown, .. } => {
                for chunk in markdown.read(cx).source_chunks() {
                    appended.push_str(chunk);
                }
            }
        }
    }
    Some(appended)
}

#[derive(Debug)]
pub enum Entry {
    UserMessage {
        editor: Option<Entity<MessageEditor>>,
        focus_handle: FocusHandle,
        synced_source_version: acp_thread::MessageContentVersion,
    },
    AssistantMessage(AssistantMessageEntry),
    SessionMessage {
        focus_handle: FocusHandle,
    },
    ToolCall(ToolCallEntry),
    Elicitation {
        focus_handle: FocusHandle,
    },
    ContextCompaction,
}

impl Entry {
    pub fn focus_handle(&self, cx: &App) -> Option<FocusHandle> {
        match self {
            Self::UserMessage {
                editor: Some(editor),
                ..
            } => Some(editor.read(cx).focus_handle(cx)),
            Self::UserMessage {
                editor: None,
                focus_handle,
                ..
            } => Some(focus_handle.clone()),
            Self::AssistantMessage(message) => Some(message.focus_handle.clone()),
            Self::SessionMessage { focus_handle } => Some(focus_handle.clone()),
            Self::ToolCall(tool_call) => Some(tool_call.focus_handle.clone()),
            Self::Elicitation { focus_handle } => Some(focus_handle.clone()),
            Self::ContextCompaction => None,
        }
    }

    pub fn message_editor(&self) -> Option<&Entity<MessageEditor>> {
        match self {
            Self::UserMessage { editor, .. } => editor.as_ref(),
            Self::AssistantMessage(_)
            | Self::SessionMessage { .. }
            | Self::ToolCall(_)
            | Self::Elicitation { .. }
            | Self::ContextCompaction => None,
        }
    }

    pub(crate) fn diff_stats_for_tool_call(&self, tool_call: &ToolCall, cx: &App) -> DiffStats {
        let mut total = DiffStats::default();
        let mut covered_ids = HashSet::default();

        for diff in tool_call.diffs() {
            covered_ids.insert(diff.entity_id());
            if let Some(editor) = self.editor_for_diff(diff)
                && !diff.read(cx).uses_snippet_mode()
            {
                let multibuffer = editor.read(cx).buffer().read(cx);
                let stats = DiffStats::all_files(
                    multibuffer.all_buffers_iter().filter_map(|buffer| {
                        let diff = multibuffer.diff_for(buffer.read(cx).remote_id())?;
                        Some((buffer, diff))
                    }),
                    cx,
                );
                total.lines_added += stats.lines_added;
                total.lines_removed += stats.lines_removed;
            } else {
                let (added, removed) = diff.read(cx).line_diff_stats(cx);
                total.lines_added += added;
                total.lines_removed += removed;
            }
        }

        for (id, view) in self
            .content_map()
            .into_iter()
            .flat_map(|content| content.iter())
        {
            if covered_ids.contains(id) {
                continue;
            }
            if let Ok(editor) = view.clone().downcast::<Editor>() {
                let multibuffer = editor.read(cx).buffer().read(cx);
                let stats = DiffStats::all_files(
                    multibuffer.all_buffers_iter().filter_map(|buffer| {
                        let diff = multibuffer.diff_for(buffer.read(cx).remote_id())?;
                        Some((buffer, diff))
                    }),
                    cx,
                );
                total.lines_added += stats.lines_added;
                total.lines_removed += stats.lines_removed;
            }
        }

        total
    }

    #[cfg(test)]
    pub(crate) fn diff_stats(&self, cx: &App) -> DiffStats {
        let mut total = DiffStats::default();
        for view in self
            .content_map()
            .into_iter()
            .flat_map(|content| content.values())
        {
            if let Ok(editor) = view.clone().downcast::<Editor>() {
                let multibuffer = editor.read(cx).buffer().read(cx);
                let stats = DiffStats::all_files(
                    multibuffer.all_buffers_iter().filter_map(|buffer| {
                        let diff = multibuffer.diff_for(buffer.read(cx).remote_id())?;
                        Some((buffer, diff))
                    }),
                    cx,
                );
                total.lines_added += stats.lines_added;
                total.lines_removed += stats.lines_removed;
            }
        }
        total
    }

    pub fn editor_for_diff(&self, diff: &Entity<acp_thread::Diff>) -> Option<Entity<Editor>> {
        self.content_map()?
            .get(&diff.entity_id())
            .cloned()
            .and_then(|entity| entity.downcast::<Editor>().ok())
    }

    pub fn editor_for_patch_hunk(&self, buffer: &Entity<MultiBuffer>) -> Option<Entity<Editor>> {
        self.content_map()?
            .get(&buffer.entity_id())
            .cloned()
            .and_then(|entity| entity.downcast::<Editor>().ok())
    }

    pub fn terminal(
        &self,
        terminal: &Entity<acp_thread::Terminal>,
    ) -> Option<Entity<TerminalView>> {
        self.content_map()?
            .get(&terminal.entity_id())
            .cloned()
            .and_then(|entity| entity.downcast::<TerminalView>().ok())
    }

    pub fn scroll_handle_for_assistant_message_chunk(
        &self,
        chunk_ix: usize,
    ) -> Option<ScrollHandle> {
        match self {
            Self::AssistantMessage(message) => message.scroll_handle_for_chunk(chunk_ix),
            Self::UserMessage { .. }
            | Self::SessionMessage { .. }
            | Self::ToolCall(_)
            | Self::Elicitation { .. }
            | Self::ContextCompaction => None,
        }
    }

    pub fn tool_call_output_scroll_handle(&self) -> Option<ScrollHandle> {
        match self {
            Self::ToolCall(tool_call) => Some(tool_call.output_scroll_handle.clone()),
            _ => None,
        }
    }

    pub fn combined_tool_output(&self) -> Option<Entity<Markdown>> {
        match self {
            Self::ToolCall(tool_call) => tool_call.combined_output.clone(),
            _ => None,
        }
    }

    pub fn raw_input_markdown(&self) -> Option<Entity<Markdown>> {
        match self {
            Self::ToolCall(tool_call) => tool_call.raw_input.clone(),
            _ => None,
        }
    }


    pub fn grep_output(&self) -> Option<Arc<GrepOutput>> {
        match self {
            Self::ToolCall(tool_call) => tool_call.grep_output.clone(),
            _ => None,
        }
    }

    fn content_map(&self) -> Option<&HashMap<EntityId, AnyEntity>> {
        match self {
            Self::ToolCall(ToolCallEntry { content, .. }) => Some(content),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn has_content(&self) -> bool {
        match self {
            Self::ToolCall(ToolCallEntry { content, .. }) => !content.is_empty(),
            Self::UserMessage { .. }
            | Self::AssistantMessage(_)
            | Self::SessionMessage { .. }
            | Self::Elicitation { .. }
            | Self::ContextCompaction => false,
        }
    }
}

impl Focusable for ToolCallEntry {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Focusable for Entry {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self {
            Self::UserMessage {
                editor: Some(editor),
                ..
            } => editor.read(cx).focus_handle(cx),
            Self::UserMessage { focus_handle, .. } => focus_handle.clone(),
            Self::AssistantMessage(message) => message.focus_handle.clone(),
            Self::SessionMessage { focus_handle } => focus_handle.clone(),
            Self::ToolCall(tool_call) => tool_call.focus_handle.clone(),
            Self::Elicitation { focus_handle } => focus_handle.clone(),
            Self::ContextCompaction => cx.focus_handle(),
        }
    }
}

fn create_terminal(
    workspace: WeakEntity<Workspace>,
    project: WeakEntity<Project>,
    terminal: Entity<acp_thread::Terminal>,
    transcript_only: bool,
    window: &mut Window,
    cx: &mut App,
) -> Entity<TerminalView> {
    cx.new(|cx| {
        let read_only = transcript_only || !terminal.read(cx).is_process_backed();
        let mut view = TerminalView::new(
            terminal.read(cx).inner().clone(),
            workspace,
            None,
            project,
            window,
            cx,
        )
        .with_read_only(read_only);

        // GPUI can't clip children to rounded corners, so the terminal has to
        // round its own background to avoid painting over the corners of the
        // tool card it sits in.
        // This matches the `rounded_md`/`rounded_b_md` on that card, which GPUI
        // doesn't expose as a value, so if the card's corner radii ever change,
        // this also needs to be updated.
        view.set_background_corner_radii(
            Some(Corners {
                bottom_left: gpui::rems(0.375),
                bottom_right: gpui::rems(0.375),
                ..Default::default()
            }),
            cx,
        );

        view.set_content_top_padding(gpui::rems(TERMINAL_CONTENT_TOP_PADDING), cx);
        view.set_muted_colors(true, cx);
        view.set_embedded_mode(Some(1000), cx);
        view
    })
}

fn tool_call_has_diff_content(tool_call: &ToolCall) -> bool {
    tool_call.content().iter().any(|content| {
        matches!(
            content,
            acp_thread::ToolCallContent::Diff(_)
                | acp_thread::ToolCallContent::LegacyDiff { .. }
                | acp_thread::ToolCallContent::DiffPatch { .. }
        )
    })
}

fn create_multibuffer_diff_editor(
    multibuffer: Entity<MultiBuffer>,
    path: Option<String>,
    entry_index: usize,
    window: &mut Window,
    cx: &mut Context<EntryViewState>,
) -> Entity<Editor> {
    let editor = cx.new(|cx| {
        let mut editor = Editor::new(
            EditorMode::AutoHeight {
                min_lines: 1,
                max_lines: Some(DIFF_PREVIEW_LINES),
            },
            multibuffer,
            None,
            window,
            cx,
        );
        editor.set_show_gutter(true, cx);
        editor.set_show_line_numbers(true, cx);
        editor.set_number_deleted_lines(true, cx);
        editor.set_show_diff_line_signs(true, cx);
        editor.set_relative_line_number(Some(false), cx);
        editor.disable_diagnostics(cx);
        editor.set_max_diagnostics_severity(DiagnosticSeverity::Off, cx);
        editor.disable_expand_excerpt_buttons(cx);
        editor.set_show_vertical_scrollbar(false, cx);
        editor.set_vertical_wheel_scroll(editor::scroll::VerticalWheelScroll::Never, cx);
        editor.set_show_horizontal_scrollbar(false, cx);
        editor.set_horizontal_scrollbar_hover_group(DIFF_PREVIEW_GROUP, cx);
        editor.set_scrollbar_width(DIFF_SCROLLBAR_WIDTH, cx);
        editor.set_show_wrap_guides(false, cx);
        editor.set_soft_wrap_mode(SoftWrap::None, cx);
        editor.set_show_runnables(false, cx);
        editor.set_show_indent_guides(false, cx);
        editor.set_read_only(true);
        editor.set_delegate_open_excerpts(true);
        editor.set_open_excerpts_on_single_click(path.is_some());
        editor.set_show_code_actions(false, cx);
        // The diff gutter draws the thin added/deleted stripe at the left edge, as Cursor does.
        editor.set_show_git_diff_gutter(true, cx);
        editor.set_expand_all_diff_hunks(cx);
        editor.set_diff_hunk_renderer(Some(Arc::new(HiddenUnstagedDiffHunkRenderer)), cx);
        editor.set_text_style_refinement(diff_editor_text_style_refinement(cx));
        editor
    });
    if let Some(path) = path {
        cx.subscribe(&editor, move |_, editor, event: &EditorEvent, cx| {
            if let EditorEvent::OpenExcerptsRequested { selections_by_buffer, split } = event
                && let Some((id, (ranges, _))) = selections_by_buffer.iter().next()
                && let Some(range) = ranges.first()
            {
                let snapshot = editor.read(cx).buffer().read(cx).snapshot(cx);
                if let Some(buffer) = snapshot.buffer_for_id(*id) {
                    let point = buffer.offset_to_point(range.start.0);
                    cx.emit(EntryViewEvent {
                        entry_index,
                        view_event: ViewEvent::OpenDiffLocation {
                            path: path.clone(),
                            position: Point::new(snapshot.source_row(*id, point.row), point.column),
                            split: *split,
                        },
                    });
                }
            }
        }).detach();
    }
    editor
}

fn diff_editor_text_style_refinement(cx: &mut App) -> TextStyleRefinement {
    let settings = ThemeSettings::get_global(cx);
    TextStyleRefinement {
        font_family: Some(settings.buffer_font.family.clone()),
        font_features: Some(settings.buffer_font.features.clone()),
        font_fallbacks: settings.buffer_font.fallbacks.clone(),
        font_weight: Some(settings.buffer_font.weight),
        font_size: Some(
            TextSize::Default
                .rems(cx)
                .to_pixels(settings.agent_ui_font_size(cx))
                .into(),
        ),
        line_height: Some(gpui::relative(1.6)),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::path::Path;
    use std::rc::Rc;
    use std::sync::Arc;

    use acp_thread::{AgentConnection, AgentThreadEntry, StubAgentConnection};
    use agent_client_protocol::{v1::schema as acp_v1, v2::schema as acp_v2};
    use buffer_diff::{DiffHunkStatus, DiffHunkStatusKind};
    use editor::RowInfo;
    use fs::FakeFs;
    use gpui::{AppContext as _, TestAppContext};
    use parking_lot::RwLock;

    use crate::entry_view_state::{
        Entry, EntryViewEvent, EntryViewState, MAX_RESTORED_AUTO_EXPANDED_EDIT_CARDS,
        ToolCallSync, ViewEvent,
    };
    use crate::message_editor::SessionCapabilities;
    use multi_buffer::MultiBufferRow;
    use pretty_assertions::assert_matches;
    use project::Project;
    use serde_json::json;
    use settings::{Settings as _, SettingsStore};
    use util::path;
    use workspace::{MultiWorkspace, PathList};

    #[test]
    fn test_reindex_after_removal() {
        use super::reindex_after_removal;

        // Entries before the removed range keep their index.
        assert_eq!(reindex_after_removal(0, &(2..4)), Some(0));
        assert_eq!(reindex_after_removal(1, &(2..4)), Some(1));
        // Entries inside the removed range are dropped.
        assert_eq!(reindex_after_removal(2, &(2..4)), None);
        assert_eq!(reindex_after_removal(3, &(2..4)), None);
        // Entries after the removed range slide down by its length.
        assert_eq!(reindex_after_removal(4, &(2..4)), Some(2));
        assert_eq!(reindex_after_removal(5, &(2..4)), Some(3));
        // An empty removal range leaves indices untouched.
        assert_eq!(reindex_after_removal(3, &(2..2)), Some(3));
    }

    #[gpui::test]
    async fn test_legacy_diff_sync(cx: &mut TestAppContext) {
        init_test(cx);
        // Restore auto-expands edit cards when `expand_edit_card` is on; this test covers the collapsed case.
        cx.update(|cx| {
            agent_settings::AgentSettings::override_global(
                agent_settings::AgentSettings {
                    expand_edit_card: false,
                    ..agent_settings::AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({
                "hello.txt": "hi world"
            }),
        )
        .await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        for sync_mode in [ToolCallSync::Live, ToolCallSync::Materialize] {
            let tool_call = acp_v1::ToolCall::new("tool", "工具调用")
                .status(acp_v1::ToolCallStatus::InProgress)
                .content(vec![acp_v1::ToolCallContent::Diff(
                    acp_v1::Diff::new("/project/hello.txt", "hello world").old_text("hi world"),
                )]);
            let connection = Rc::new(StubAgentConnection::new());
            let thread = cx
                .update(|_, cx| {
                    connection.clone().new_session(
                        project.clone(),
                        PathList::new(&[Path::new(path!("/project"))]),
                        cx,
                    )
                })
                .await
                .unwrap();
            let session_id = thread.update(cx, |thread, _| thread.session_id().clone());

            cx.update(|_, cx| {
                connection.send_update(session_id, acp_v1::SessionUpdate::ToolCall(tool_call), cx)
            });

            let view_state = cx.new(|_cx| {
                EntryViewState::new(
                    workspace.downgrade(),
                    project.downgrade(),
                    None,
                    Arc::new(RwLock::new(SessionCapabilities::default())),
                    "Test Agent".into(),
                )
            });

            view_state.update_in(cx, |view_state, window, cx| {
                view_state.sync_entry_initial(0, &thread, window, cx)
            });

            let diff = thread.read_with(cx, |thread, _| {
                thread
                    .entries()
                    .get(0)
                    .unwrap()
                    .diffs()
                    .next()
                    .unwrap()
                    .clone()
            });

            view_state.read_with(cx, |view_state, _cx| {
                assert!(
                    view_state
                        .entry(0)
                        .unwrap()
                        .editor_for_diff(&diff)
                        .is_none(),
                    "restoring history should not build a diff editor for a collapsed tool call"
                );
            });

            let saw_new_diff = Rc::new(Cell::new(false));
            let _subscription = cx.update(|_, cx| {
                let saw_new_diff = saw_new_diff.clone();
                cx.subscribe(&view_state, move |_, event: &EntryViewEvent, _| {
                    if matches!(event.view_event, ViewEvent::NewDiff(_)) {
                        saw_new_diff.set(true);
                    }
                })
            });

            view_state.update_in(cx, |view_state, window, cx| {
                view_state.sync_entry_inner(0, &thread, window, sync_mode, cx)
            });

            cx.run_until_parked();

            assert!(
                !saw_new_diff.get(),
                "materializing a restored diff must not emit NewDiff"
            );

            let diff_editor = view_state.read_with(cx, |view_state, _cx| {
                let entry = view_state.entry(0).unwrap();
                let Entry::ToolCall(tool_call) = entry else {
                    panic!("expected tool call");
                };
                assert!(tool_call.restored_view_ids.is_empty());
                entry.editor_for_diff(&diff).unwrap()
            });
            assert_eq!(
                diff_editor.read_with(cx, |editor, cx| editor.text(cx)),
                "hi world\nhello world"
            );
            assert_eq!(
                diff_editor.read_with(cx, |editor, _| editor.mode().clone()),
                editor::EditorMode::AutoHeight {
                    min_lines: 1,
                    max_lines: Some(super::DIFF_PREVIEW_LINES),
                }
            );
            view_state.read_with(cx, |view_state, cx| {
                let stats = view_state.entry(0).unwrap().diff_stats(cx);
                assert_eq!((stats.lines_added, stats.lines_removed), (1, 1));
            });
            let row_infos = diff_editor.read_with(cx, |editor, cx| {
                let multibuffer = editor.buffer().read(cx);
                multibuffer
                    .snapshot(cx)
                    .row_infos(MultiBufferRow(0))
                    .collect::<Vec<_>>()
            });
            assert_matches!(
                row_infos.as_slice(),
                [
                    RowInfo {
                        multibuffer_row: Some(MultiBufferRow(0)),
                        diff_status: Some(DiffHunkStatus {
                            kind: DiffHunkStatusKind::Deleted,
                            ..
                        }),
                        ..
                    },
                    RowInfo {
                        multibuffer_row: Some(MultiBufferRow(1)),
                        diff_status: Some(DiffHunkStatus {
                            kind: DiffHunkStatusKind::Added,
                            ..
                        }),
                        ..
                    }
                ]
            );
        }
    }

    #[gpui::test]
    async fn test_elicitation_preserves_entry_index(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({})).await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let connection = Rc::new(StubAgentConnection::new());
        let thread = cx
            .update(|_, cx| {
                connection.clone().new_session(
                    project.clone(),
                    PathList::new(&[Path::new(path!("/project"))]),
                    cx,
                )
            })
            .await
            .unwrap();
        let session_id = thread.update(cx, |thread, _| thread.session_id().clone());

        let _response_task = thread.update(cx, |thread, cx| {
            thread
                .request_elicitation(
                    acp_v2::CreateElicitationRequest::new(
                        acp_v2::ElicitationFormMode::new(
                            acp_v2::ElicitationSessionScope::new(session_id.clone()),
                            acp_v2::ElicitationSchema::new().string("name", true),
                        ),
                        "提供名称",
                    ),
                    cx,
                )
                .unwrap()
        });
        thread.update(cx, |thread, cx| {
            thread
                .append_message_chunk(
                    acp_thread::MessageKind::Assistant,
                    acp_v2::ContentChunk::new("hello".into(), "after-elicitation"),
                    cx,
                )
                .expect("append current message after elicitation");
        });

        let view_state = cx.new(|_cx| {
            EntryViewState::new(
                workspace.downgrade(),
                project.downgrade(),
                None,
                Arc::new(RwLock::new(SessionCapabilities::default())),
                "Test Agent".into(),
            )
        });

        view_state.update_in(cx, |view_state, window, cx| {
            view_state.sync_entry(0, &thread, window, cx);
            view_state.sync_entry(1, &thread, window, cx);
        });

        view_state.read_with(cx, |view_state, _cx| {
            assert!(matches!(
                view_state.entry(0),
                Some(Entry::Elicitation { .. })
            ));
            assert!(matches!(
                view_state.entry(1),
                Some(Entry::AssistantMessage(_))
            ));
        });
    }

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let mut settings_store = SettingsStore::test(cx);
            settings_store.register_setting::<feature_flags::FeatureFlagsSettings>();
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
    }
}
