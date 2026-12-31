use std::ops::Range;

use acp_thread::{AgentThreadEntry, AssistantMessageChunk, ToolCall, ToolCallStatus};
use agent_client_protocol::v2::schema as acp_v2;
use gpui::App;

use super::ThreadView;

/// A rendered step: `(entry_ix, chunk_ix)`, with chunk 0 for entries that aren't assistant messages.
pub(super) type StepPos = (usize, usize);

/// A run of consecutive thoughts and read-only tool calls shown as one "已收集信息" row.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct StepGroup {
    pub start: StepPos,
    pub end: StepPos,
    pub files: usize,
    pub searches: usize,
    pub others: usize,
    pub first_tool: Option<usize>,
    pub running: bool,
}

/// How one turn (the entries between two user prompts) splits into process steps and final answer.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct TurnLayout {
    pub range: Range<usize>,
    pub is_latest: bool,
    pub is_live: bool,
    /// The step the turn's work header sits above, if the turn has a visible process.
    pub header_at: Option<StepPos>,
    /// First chunk of the final answer, known once the turn has finished.
    pub final_answer: Option<StepPos>,
    pub plan_entries: Vec<usize>,
    pub groups: Vec<StepGroup>,
    pub tool_count: usize,
    last_step: Option<StepPos>,
    // A later read-only tool can turn a trailing run of thoughts into a group.
    trailing_thoughts: Option<StepPos>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolLayout {
    Hidden,
    Standalone,
    CompletedPlan,
    Grouped { kind: GroupKind, running: bool },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum GroupKind {
    File,
    Search,
    Other,
}

impl ToolLayout {
    pub fn new(call: &ToolCall, inline: bool) -> Self {
        if ThreadView::is_completed_plan_tool_call(call) {
            return Self::CompletedPlan;
        }
        if !inline {
            return Self::Standalone;
        }
        let kind = match call.kind() {
            acp_v2::ToolKind::Read => GroupKind::File,
            acp_v2::ToolKind::Search => GroupKind::Search,
            _ => GroupKind::Other,
        };
        let running = matches!(
            call.status(),
            ToolCallStatus::Pending | ToolCallStatus::InProgress
        );
        Self::Grouped { kind, running }
    }
}

#[derive(Clone, Copy)]
enum Step {
    Thought,
    Message,
    Tool(ToolLayout),
    Other,
}

pub(super) fn is_turn_start(entry: &AgentThreadEntry) -> bool {
    matches!(entry, AgentThreadEntry::UserMessage(message) if !message.indented)
}

impl TurnLayout {
    /// Only the group containing the last step can grow on append. Keep the rest out of
    /// the comparison and reuse their allocation when joining the new tail.
    pub fn take_settled_groups(&mut self) -> Vec<StepGroup> {
        let mut settled = std::mem::take(&mut self.groups);
        if settled
            .last()
            .is_some_and(|group| self.is_live_group(group))
        {
            self.groups.extend(settled.pop());
        }
        settled
    }

    pub fn compute(
        entries: &[AgentThreadEntry],
        range: Range<usize>,
        prefix: Option<&Self>,
        is_generating: bool,
        mut classify_tool: impl FnMut(usize, &ToolCall) -> ToolLayout,
        cx: &App,
    ) -> Self {
        // Pending edits flush after an append but before its row joins the cached turn.
        let is_latest = !entries.get(range.end).is_some_and(is_turn_start);
        let is_live = is_latest && is_generating;
        let prefix = prefix.filter(|turn| is_live && turn.is_live);
        let start = prefix.map_or(range.start, |turn| turn.range.end);

        let mut steps = Vec::new();
        let mut plan_entries = Vec::new();
        for (ix, entry) in entries[start..range.end].iter().enumerate() {
            let ix = start + ix;
            match entry {
                AgentThreadEntry::AssistantMessage(message) => {
                    for (chunk_ix, chunk) in message.chunks.iter().enumerate() {
                        let (block, step) = match chunk {
                            AssistantMessageChunk::Thought { block, .. } => (block, Step::Thought),
                            AssistantMessageChunk::Message { block, .. } => (block, Step::Message),
                        };
                        if block.visible_content(cx) {
                            steps.push(((ix, chunk_ix), step));
                        }
                    }
                }
                AgentThreadEntry::ToolCall(tool_call) => {
                    let layout = classify_tool(ix, tool_call);
                    if !is_live && layout == ToolLayout::CompletedPlan {
                        plan_entries.push(ix);
                    }
                    if layout != ToolLayout::Hidden {
                        steps.push(((ix, 0), Step::Tool(layout)));
                    }
                }
                AgentThreadEntry::UserMessage(_)
                | AgentThreadEntry::Elicitation(_)
                | AgentThreadEntry::ContextCompaction(_)
                | AgentThreadEntry::SessionMessage(_) => steps.push(((ix, 0), Step::Other)),
            }
        }

        // The final answer is the trailing run of message chunks in the turn's last entry.
        let mut process_len = steps.len();
        if !is_live && let Some(&((last_entry, _), Step::Message)) = steps.last() {
            while process_len > 0
                && matches!(steps[process_len - 1], ((entry, _), Step::Message) if entry == last_entry)
            {
                process_len -= 1;
            }
        }
        let process = &steps[..process_len];
        let final_answer = steps.get(process_len).map(|(pos, _)| *pos);
        let tool_count = prefix.map_or(0, |turn| turn.tool_count)
            + process
                .iter()
                .filter(|(_, step)| matches!(step, Step::Tool(_)))
                .count();

        let mut groups = Vec::new();
        let mut run = prefix.and_then(|turn| turn.groups.last()).cloned();
        let mut trailing_thoughts = prefix.and_then(|turn| turn.trailing_thoughts);
        for &(pos, step) in process {
            let explores = matches!(step, Step::Thought | Step::Tool(ToolLayout::Grouped { .. }));
            if !explores {
                trailing_thoughts = None;
                if let Some(group) = run.take()
                    && group.first_tool.is_some()
                {
                    groups.push(group);
                }
                continue;
            }
            let group = run.get_or_insert_with(|| StepGroup {
                start: trailing_thoughts.take().unwrap_or(pos),
                end: pos,
                files: 0,
                searches: 0,
                others: 0,
                first_tool: None,
                running: false,
            });
            group.end = pos;
            if let Step::Tool(ToolLayout::Grouped { kind, running }) = step {
                group.first_tool.get_or_insert(pos.0);
                group.running |= running;
                match kind {
                    GroupKind::File => group.files += 1,
                    GroupKind::Search => group.searches += 1,
                    GroupKind::Other => group.others += 1,
                }
            }
        }
        if let Some(group) = run {
            if group.first_tool.is_some() {
                groups.push(group);
            } else {
                trailing_thoughts = Some(group.start);
            }
        }
        debug_assert!(groups.windows(2).all(|pair| pair[0].end < pair[1].start));

        Self {
            range,
            is_latest,
            is_live,
            header_at: prefix.and_then(|turn| turn.header_at).or_else(|| {
                process
                    .first()
                    .filter(|_| is_live || tool_count > 0)
                    .map(|(pos, _)| *pos)
            }),
            final_answer,
            plan_entries,
            groups,
            tool_count,
            last_step: steps
                .last()
                .map(|(pos, _)| *pos)
                .or_else(|| prefix.and_then(|turn| turn.last_step)),
            trailing_thoughts,
        }
    }

    pub fn changed_rows(&self, previous: &Self) -> Vec<Range<usize>> {
        if self == previous {
            return Vec::new();
        }
        if self.range.start != previous.range.start
            || self.is_latest != previous.is_latest
            || self.is_live != previous.is_live
            || self.final_answer != previous.final_answer
            || self.header_at.is_some() != previous.header_at.is_some()
        {
            return vec![
                self.range.start.min(previous.range.start)..self.range.end.max(previous.range.end),
            ];
        }

        let mut rows = Vec::new();
        if self.plan_entries != previous.plan_entries {
            for (entry, _) in self
                .plan_position()
                .into_iter()
                .chain(previous.plan_position())
            {
                rows.push(entry..entry + 1);
            }
        }
        for pos in self
            .header_at
            .into_iter()
            .chain(previous.header_at)
            .chain(self.latest_step())
            .chain(previous.latest_step())
        {
            rows.push(pos.0..pos.0 + 1);
        }
        // Appending an entry also removes the former last entry's bottom spacing.
        if self.range.end != previous.range.end
            && let Some(last) = previous.range.end.checked_sub(1)
            && last >= previous.range.start
        {
            rows.push(last..last + 1);
        }
        for (turn, other) in [(self, previous), (previous, self)] {
            let mut other_groups = other.groups.iter().peekable();
            for group in &turn.groups {
                while other_groups
                    .peek()
                    .is_some_and(|old| old.start < group.start)
                {
                    other_groups.next();
                }
                let Some(old_group) = other_groups.next_if(|old| old.start == group.start) else {
                    rows.push(group.start.0..group.end.0 + 1);
                    continue;
                };
                if group == old_group && turn.is_live_group(group) == other.is_live_group(old_group)
                {
                    continue;
                }
                rows.push(group.start.0..group.start.0 + 1);
                if turn.is_live_group(group) != other.is_live_group(old_group) {
                    rows.push(group.start.0..group.end.0 + 1);
                } else if group.end != old_group.end {
                    rows.push(
                        group.end.0.min(old_group.end.0)..group.end.0.max(old_group.end.0) + 1,
                    );
                }
            }
        }
        rows
    }

    pub fn plan_position(&self) -> Option<StepPos> {
        let last_plan = *self.plan_entries.last()?;
        Some(self.final_answer.unwrap_or((last_plan, 0)))
    }

    pub fn is_process(&self, pos: StepPos) -> bool {
        self.final_answer.is_none_or(|answer| pos < answer)
    }

    pub fn group_at(&self, pos: StepPos) -> Option<&StepGroup> {
        self.groups
            .get(self.groups.partition_point(|group| group.end < pos))
            .filter(|group| group.start <= pos)
    }

    /// The step a folded live turn still previews.
    pub fn latest_step(&self) -> Option<StepPos> {
        self.last_step.filter(|_| self.is_live)
    }

    /// The group still receiving steps while the turn streams.
    pub fn is_live_group(&self, group: &StepGroup) -> bool {
        self.is_live && self.last_step == Some(group.end)
    }
}
