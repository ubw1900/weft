use std::rc::Rc;

use acp_thread::{AcpThread, AcpThreadEvent, AgentConnection, AgentThreadEntry, ThreadTranscript};
use agent_client_protocol::v2::schema as acp;
use collections::HashSet;
use gpui::{App, AppContext as _, Entity, ListOffset, SharedString, WeakEntity, Window};
use project::{AgentId, Project};
use ui::IconName;
use workspace::Workspace;

use super::{MemberSummary, ThreadId, ThreadView};
use crate::{
    conversation_view::{AgentCodeSpanResolver, Conversation, ConversationView, initial_entry_list},
    entry_view_state::{EntryExpansions, EntryViewState},
    message_editor::SharedSessionCapabilities,
};

pub(super) struct TranscriptHost {
    server: WeakEntity<ConversationView>,
    workspace: WeakEntity<Workspace>,
    connection: Rc<dyn AgentConnection>,
    root: ThreadId,
    agent: AgentId,
    icon: IconName,
    name: SharedString,
}

impl TranscriptHost {
    pub(super) fn new(owner: &ThreadView, cx: &App) -> Self {
        Self {
            server: owner.server_view.clone(),
            workspace: owner.workspace.clone(),
            connection: owner.thread.read(cx).connection().clone(),
            root: owner.root_thread_id,
            agent: owner.agent_id.clone(),
            icon: owner.agent_icon,
            name: owner.agent_display_name.clone(),
        }
    }

    fn live_view(&self, worker: &Entity<AcpThread>, cx: &mut App) -> Option<WeakEntity<ThreadView>> {
        let server = self.server.upgrade()?;
        let server = server.read(cx);
        let view = server.thread_view(worker.read(cx).session_id())?;
        if view.read(cx).thread != *worker || server.active_thread() == Some(&view) {
            return None;
        }
        let entries = view.read(cx).entry_view_state.clone();
        entries.update(cx, |entries, _| entries.transcript_only = true);
        Some(view.downgrade())
    }

    fn restore(
        &self,
        snapshot: Snapshot,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<ThreadView> {
        let target = project.downgrade();
        let thread = cx.new(|cx| {
            let mut thread = snapshot.transcript.into_thread(self.connection.clone(), project, cx);
            thread.set_ui_scroll_position(snapshot.scroll);
            thread
        });
        // Playback must never join the server's session map or participate in permission routing.
        let conversation = cx.new(|_| Conversation::default());
        let capabilities = SharedSessionCapabilities::default();
        let entries = cx.new(|_| {
            let mut entries = EntryViewState::new(
                self.workspace.clone(),
                target.clone(),
                None,
                capabilities.clone(),
                self.agent.clone(),
            );
            entries.transcript_only = true;
            entries.restore_expansions(snapshot.expansions);
            entries
        });
        let list = initial_entry_list(&thread, &entries, window, cx);
        let focus = cx.focus_handle();
        let resolver = AgentCodeSpanResolver::new(&target, cx);
        cx.new(|cx| {
            let mut view = ThreadView::new(
                self.root,
                thread,
                conversation,
                self.server.clone(),
                focus,
                self.icon,
                None,
                self.agent.clone(),
                self.name.clone(),
                self.workspace.clone(),
                entries,
                None,
                None,
                None,
                None,
                list,
                capabilities,
                false,
                false,
                target,
                resolver,
                None,
                None,
                None,
                Vec::new(),
                window,
                cx,
            );
            view.expanded_tool_call_raw_inputs = snapshot.expanded_inputs;
            view
        })
    }
}

struct Snapshot {
    transcript: ThreadTranscript,
    scroll: Option<ListOffset>,
    expansions: EntryExpansions,
    expanded_inputs: HashSet<acp::ToolCallId>,
}

enum Source {
    Live(Option<WeakEntity<ThreadView>>),
    Saved(Box<Snapshot>),
    Playback(Entity<ThreadView>),
}

pub(super) struct MemberTranscript {
    pub(super) summary: MemberSummary,
    source: Source,
}

impl MemberTranscript {
    pub(super) fn new(worker: &Entity<AcpThread>, host: &TranscriptHost, cx: &mut App) -> Self {
        Self {
            summary: MemberSummary::from_thread(worker.read(cx), cx),
            source: Source::Live(host.live_view(worker, cx)),
        }
    }

    pub(super) fn is_live(&self) -> bool {
        matches!(self.source, Source::Live(_))
    }

    pub(super) fn can_open(&self) -> bool {
        match &self.source {
            Source::Live(view) => view.as_ref().and_then(WeakEntity::upgrade).is_some(),
            Source::Saved(snapshot) => !snapshot.transcript.is_empty(),
            Source::Playback(_) => true,
        }
    }

    pub(super) fn attach_if_missing(
        &mut self,
        worker: &Entity<AcpThread>,
        host: &TranscriptHost,
        cx: &mut App,
    ) -> bool {
        let Source::Live(view) = &mut self.source else { return false };
        if view.as_ref().and_then(WeakEntity::upgrade).is_some() {
            return false;
        }
        *view = host.live_view(worker, cx);
        view.is_some()
    }

    pub(super) fn on_event(
        &mut self,
        worker: &Entity<AcpThread>,
        event: &AcpThreadEvent,
        cx: &App,
    ) -> bool {
        if !self.is_live() { return false; }
        let thread = worker.read(cx);
        match event {
            AcpThreadEvent::TokenUsageUpdated(_) => {
                let usage = MemberSummary::usage(thread);
                if self.summary.usage == usage { return false; }
                self.summary.usage = usage;
                return true;
            }
            AcpThreadEvent::NewEntry | AcpThreadEvent::EntriesRemoved(_) => {}
            AcpThreadEvent::EntryUpdated(index)
                if matches!(thread.entries().get(*index), Some(AgentThreadEntry::ToolCall(_))) => {}
            _ => return false,
        }
        let summary = MemberSummary::from_thread(thread, cx);
        if self.summary == summary { return false; }
        self.summary = summary;
        true
    }

    pub(super) fn freeze(&mut self, worker: &Entity<AcpThread>, cx: &mut App) {
        let Source::Live(view) = &self.source else { return };
        let view = view.as_ref().and_then(WeakEntity::upgrade);
        let view = view.as_ref().map(|view| view.read(cx));
        let scroll = view
            .filter(|view| !view.list_state.is_following_tail())
            .map(|view| view.list_state.logical_scroll_top());
        let expansions = view
            .map(|view| view.entry_view_state.read(cx).copy_expansions())
            .unwrap_or_default();
        let expanded_inputs = view
            .map(|view| view.expanded_tool_call_raw_inputs.clone())
            .unwrap_or_default();
        self.summary = MemberSummary::from_thread(worker.read(cx), cx);
        let transcript = worker.update(cx, |thread, cx| ThreadTranscript::capture(thread, cx));
        self.source = Source::Saved(Box::new(Snapshot {
            transcript,
            scroll,
            expansions,
            expanded_inputs,
        }));
    }

    pub(super) fn view(
        &mut self,
        host: &TranscriptHost,
        project: &WeakEntity<Project>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Entity<ThreadView>> {
        match &self.source {
            Source::Live(view) => return view.as_ref()?.upgrade(),
            Source::Playback(view) => return Some(view.clone()),
            Source::Saved(snapshot) if snapshot.transcript.is_empty() => return None,
            Source::Saved(_) => {}
        }
        let project = project.upgrade()?;
        let Source::Saved(snapshot) = std::mem::replace(&mut self.source, Source::Live(None)) else {
            return None;
        };
        let view = host.restore(*snapshot, project, window, cx);
        self.source = Source::Playback(view.clone());
        Some(view)
    }
}
