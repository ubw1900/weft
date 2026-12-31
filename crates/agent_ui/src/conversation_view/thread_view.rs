use crate::{
    CycleResponseSpeed, DEFAULT_THREAD_TITLE, SelectPermissionGranularity,
    collaboration_view::{self, TeamInput, TeamPanel, TeamProjectTarget, team_input},
    conversation_view::thread_search_bar::{ThreadSearchBar, ThreadSearchBarEvent},
    entry_view_state::{
        DIFF_EXPANDED_LINES, DIFF_PREVIEW_GROUP, DIFF_PREVIEW_LINES, DIFF_SCROLLBAR_WIDTH,
        tool_call_shows_raw_input,
    },
    open_abs_path_at_point, open_resolved_file_link, project_path_for_file_link,
    thread_metadata_store::{ThreadId, ThreadMetadataStore},
};
use agent_client_protocol::v2::schema as acp_v2;
use agent_servers::{ANTIGRAVITY_ID, AntigravityModelCatalog, parse_antigravity_model_id};
use language_model::quota::QuotaRefresh;
use language_models::provider::openai_subscribed::PROVIDER_ID as CHATGPT_PROVIDER_ID;
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use acp_thread::{
    Elicitation, ElicitationEntryId, ElicitationStatus, ForegroundActivity, MentionUri,
    OutputTokensUpdate, RewindMode, SessionMessageSide, SubmissionId, SubmissionResponse,
    SubmissionState, ToolCallLocation, decode_path_escapes,
};
use agent::{
    AgentTool as _, AskUserAnswer, AskUserTool, SkillLoadingIssue, SkillLoadingIssueKind,
    SkillLoadingIssuesUpdated,
};
use agent_skills::MAX_SKILL_DESCRIPTION_LEN;

use crate::mcp_servers_panel::McpServersPanel;
use crate::message_editor::{
    PromptPreviewPart, SharedSessionCapabilities, preview_image_in_workspace,
};
use crate::model_draft::{DraftModelSelector, ModelChoice, ModelDraft};
use crate::ui::{
    MentionCrease, ModelSelectorHeader, TerminalToolHeader, shell_command_highlights,
    shell_command_name,
};

use db::kvp::KeyValueStore;
use gpui::List;
use gpui::ListRowInvalidator;
use gpui::Stateful;
use gpui::TaskExt;
use gpui::{AnimationStart, TranslationAnimation};
use heapless::Vec as ArrayVec;
use itertools::Itertools;
use language_model::{
    FastModeConfirmation, LanguageModel, LanguageModelEffortLevel, LanguageModelId,
    LanguageModelProvider, LanguageModelProviderId, LanguageModelRegistry, Speed,
};
use language_model_selector::{context_window_options, effort_slider, format_context_tokens};
use project::ResolvedPath;
use settings::update_settings_file;
use terminal_view::TerminalOutputColors;
use ui::{
    ButtonLike, CalloutBorderPosition, Checkbox, Indicator, SpinnerLabel, SpinnerVariant, Tab, ToggleState,
};
use url::Url;
use util::markdown::source_position_from_fragment;
use workspace::{OpenOptions, SERIALIZATION_THROTTLE_TIME, notifications::NotifyTaskExt as _};

use super::quota_panel::{QuotaPanel, QuotaSource};
use super::elicitation::{
    ElicitationCard, ElicitationCardHandlers, ElicitationFormState, elicitation_tray,
    is_docked_elicitation, should_render_elicitation,
};
use super::entry_list::{EntryListState, EntryPart, RowStart, WHOLE_BLOCK};
use super::grep_output::{GrepBody, GrepOutput};
use super::restore_checkpoint_modal::RestoreCheckpointModal;
use super::subagent_card::{
    AcpSubagentCard, SubagentCardId, SubagentCardState, SubagentStatus, acp_subagent_card,
};
use super::turn_layout::{StepGroup, StepPos, ToolLayout, TurnLayout, is_turn_start};
use super::*;

/// Builds single-line preview parts directly from a user message's source blocks when no
/// `MessageEditor` has been materialized yet.
fn prompt_preview_from_source_blocks(
    source_blocks: &[acp_v2::ContentBlock],
    max_chars: usize,
    path_style: util::paths::PathStyle,
    cx: &App,
) -> Vec<PromptPreviewPart> {
    let mut parts = Vec::new();
    let mut text = String::new();
    let mut pending_space = false;
    let mut remaining = max_chars;

    let push_text_chars = |segment: &str,
                           text: &mut String,
                           parts: &Vec<PromptPreviewPart>,
                           pending_space: &mut bool,
                           remaining: &mut usize| {
        for character in segment.chars().take(*remaining) {
            *remaining -= 1;
            if character.is_whitespace() {
                *pending_space = !text.is_empty() || !parts.is_empty();
            } else {
                if std::mem::take(pending_space) {
                    text.push(' ');
                }
                text.push(character);
            }
        }
    };

    let push_mention = |mention_uri: MentionUri,
                        text: &mut String,
                        parts: &mut Vec<PromptPreviewPart>,
                        pending_space: &mut bool,
                        remaining: &mut usize,
                        cx: &App| {
        if std::mem::take(pending_space) {
            text.push(' ');
        }
        if !text.is_empty() {
            parts.push(PromptPreviewPart::Text(std::mem::take(text)));
        }
        parts.push(PromptPreviewPart::Mention(
            editor::display_map::CreaseMetadata {
                icon_path: mention_uri.icon_path(cx),
                label: mention_uri.name().into(),
            },
        ));
        *remaining = remaining.saturating_sub(1);
    };

    for block in source_blocks {
        if remaining == 0 {
            break;
        }
        match block {
            acp_v2::ContentBlock::Text(content) => {
                push_text_chars(
                    &content.text,
                    &mut text,
                    &parts,
                    &mut pending_space,
                    &mut remaining,
                );
            }
            acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource {
                resource: acp_v2::EmbeddedResourceResource::TextResourceContents(resource),
                ..
            }) => {
                if let Ok(mention_uri) = MentionUri::parse(&resource.uri, path_style) {
                    push_mention(
                        mention_uri,
                        &mut text,
                        &mut parts,
                        &mut pending_space,
                        &mut remaining,
                        cx,
                    );
                }
            }
            acp_v2::ContentBlock::ResourceLink(resource) => {
                if let Ok(mention_uri) = MentionUri::parse(&resource.uri, path_style) {
                    push_mention(
                        mention_uri,
                        &mut text,
                        &mut parts,
                        &mut pending_space,
                        &mut remaining,
                        cx,
                    );
                }
            }
            acp_v2::ContentBlock::Image(image) => {
                let mention_uri = image
                    .uri
                    .as_deref()
                    .and_then(|uri| MentionUri::parse(uri, path_style).ok())
                    .unwrap_or_else(|| MentionUri::PastedImage {
                        name: "图片".to_string(),
                    });
                push_mention(
                    mention_uri,
                    &mut text,
                    &mut parts,
                    &mut pending_space,
                    &mut remaining,
                    cx,
                );
            }
            _ => {}
        }
    }

    if !text.is_empty() {
        parts.push(PromptPreviewPart::Text(text));
    }
    parts
}

/// The color of a file name shown next to its icon, readable on `background`.
pub(super) fn file_name_color(file_name: &str, background: Hsla) -> Option<Hsla> {
    let extension = file_name.rsplit_once('.')?.1.to_ascii_lowercase();
    // Representative colors from Material Icon Theme 5.40.0 icons (MIT).
    // shortcut: only common language extensions are mapped, extend when more icon colors are verified.
    let color = match extension.as_str() {
        "rs" => 0xff7043,
        "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hxx" | "cs" | "ts" | "tsx" => 0x0288d1,
        "java" | "rb" | "scala" => 0xf44336,
        "zig" => 0xf9a825,
        "lua" => 0x42a5f5,
        "ex" | "exs" => 0x9575cd,
        "hs" | "lhs" => 0xffa726,
        "r" => 0x1976d2,
        "py" | "pyi" | "pyw" => 0x0288d1,
        "js" | "mjs" | "cjs" => 0xffca28,
        "jsx" => 0x00bcd4,
        "go" => 0x00acc1,
        "kt" | "kts" => 0x7c4dff,
        "swift" => 0xff6e40,
        "php" => 0x1e88e5,
        "html" | "htm" => 0xe65100,
        "css" => 0x7e57c2,
        "scss" | "sass" | "graphql" | "gql" => 0xec407a,
        "json" | "jsonc" => 0xf9a825,
        "yaml" | "yml" => 0xff5252,
        "md" | "markdown" => 0x42a5f5,
        "vue" => 0x41b883,
        "svelte" => 0xff5722,
        "dart" => 0x4fc3f7,
        "xml" => 0x8bc34a,
        "ps1" | "psm1" | "psd1" => 0x03a9f4,
        "sql" => 0xffca28,
        _ => return None,
    };
    Some(ui::utils::ensure_minimum_contrast(
        gpui::rgb(color).into(),
        background,
        60.0,
    ))
}

/// How a parent's view names a subagent. An ACP parent's own title for the subagent
/// describes it in that view, so it wins over the subagent's title for itself.
pub(super) fn subagent_label(thread: &AcpThread) -> SharedString {
    thread
        .subagent_association()
        .and_then(|association| association.title.clone())
        .or_else(|| thread.title())
        .unwrap_or_else(|| "子代理".into())
}

/// Most agents echo an accepted prompt almost immediately, so the in-flight status row
/// only appears for submissions that stay unsettled long enough to be worth reporting.
pub(crate) const UNSETTLED_SUBMISSION_REVEAL_DELAY: Duration = Duration::from_secs(1);
pub(super) const CANCEL_CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) struct ThreadRecovery {
    pub session_id: acp_v2::SessionId,
    pub work_dirs: Option<PathList>,
    pub title: Option<SharedString>,
    pub submissions: Vec<SavedSubmission>,
    pub draft: Vec<acp_v2::ContentBlock>,
    queued: Vec<QueuedMessageRecovery>,
}

struct QueuedMessageRecovery {
    content: Vec<acp_v2::ContentBlock>,
    tracked_buffers: Vec<Entity<Buffer>>,
}

pub(super) struct SavedSubmission {
    pub content: Arc<[acp_v2::ContentBlock]>,
    pub state: SubmissionState,
}

impl ThreadRecovery {
    pub(super) fn to_json(
        session_id: Option<&acp_v2::SessionId>,
        recovery: Option<&Self>,
        saved_submissions: &[SavedSubmission],
    ) -> Result<String> {
        #[derive(serde::Serialize)]
        struct SavedInput<'a> {
            session_id: Option<&'a acp_v2::SessionId>,
            draft: &'a [acp_v2::ContentBlock],
            queued: Vec<&'a [acp_v2::ContentBlock]>,
            submissions: Vec<(&'a [acp_v2::ContentBlock], &'a SubmissionState)>,
        }

        Ok(serde_json::to_string_pretty(&SavedInput {
            session_id,
            draft: recovery.map_or(&[], |recovery| recovery.draft.as_slice()),
            queued: recovery
                .into_iter()
                .flat_map(|recovery| &recovery.queued)
                .map(|queued| queued.content.as_slice())
                .collect(),
            submissions: saved_submissions
                .iter()
                .chain(
                    recovery
                        .into_iter()
                        .flat_map(|recovery| &recovery.submissions),
                )
                .map(|submission| (submission.content.as_ref(), &submission.state))
                .collect(),
        })?)
    }
}

const TERMINAL_PREVIEW_LINES: usize = 5;
const TERMINAL_PREVIEW_CHARS: usize = 2000;
const TERMINAL_PREVIEW_MAX_HEIGHT: Pixels = px(96.);

/// Returns the tail of the output and whether any earlier output is hidden.
fn terminal_output_preview(output: &str) -> Option<(Vec<SharedString>, bool)> {
    let output = output.trim_end();
    if output.is_empty() {
        return None;
    }

    let tail_start = output
        .char_indices()
        .rev()
        .nth(TERMINAL_PREVIEW_CHARS - 1)
        .map_or(0, |(ix, _)| ix);
    let tail = &output[tail_start..];
    let line_count = tail.lines().count();
    let lines = tail
        .lines()
        .skip(line_count.saturating_sub(TERMINAL_PREVIEW_LINES))
        .map(|line| SharedString::from(line.to_string()))
        .collect();
    Some((lines, tail_start > 0 || line_count > TERMINAL_PREVIEW_LINES))
}

/// Saved terminal results wrap the output in a code fence between status messages.
fn terminal_output_text(source: &str) -> &str {
    source
        .split_once("```\n")
        .and_then(|(_, rest)| rest.rsplit_once("\n```"))
        .map_or(source, |(output, _)| output)
}

const TERMINAL_OUTPUT_OPENING_FENCE: &str = "```\n";
const TERMINAL_OUTPUT_CLOSING_FENCE: &str = "\n```";

/// The fences [`terminal_output_text`] finds in a terminal result streamed into Markdown, the
/// output between them, and its preview. Kept per result, so that each update of it is
/// searched only where text was appended instead of over the whole output.
#[derive(Default)]
struct TerminalOutputPreview {
    source_key: Option<(usize, usize)>,
    opening_fence: Option<usize>,
    closing_fence: Option<usize>,
    /// What [`terminal_output_text`] returns, as a range of the source.
    output: std::ops::Range<usize>,
    /// The end of `output` without its trailing whitespace.
    output_text_end: usize,
    preview: Option<(Vec<SharedString>, bool)>,
}

impl TerminalOutputPreview {
    /// Brings the preview up to date with `chunks`, the source that `source_key` identifies
    /// (see `Markdown::source_key`).
    fn update(&mut self, chunks: [&str; 2], source_key: (usize, usize)) {
        if self.source_key == Some(source_key) {
            return;
        }
        let previous_len = self
            .source_key
            .filter(|(generation, len)| *generation == source_key.0 && *len <= source_key.1)
            .map(|(_, len)| len);
        match previous_len {
            Some(previous_len) => {
                // A fence ending in the appended text can start just before it.
                let appended_start = floor_char_boundary_in_chunks(
                    chunks,
                    previous_len.saturating_sub(TERMINAL_OUTPUT_OPENING_FENCE.len() - 1),
                );
                match self.opening_fence {
                    // The last closing fence is the previous one unless the appended text has one.
                    Some(opening_fence) => {
                        let from =
                            appended_start.max(opening_fence + TERMINAL_OUTPUT_OPENING_FENCE.len());
                        if let Some(closing_fence) =
                            rfind_in_chunks(chunks, TERMINAL_OUTPUT_CLOSING_FENCE, from)
                        {
                            self.closing_fence = Some(closing_fence);
                        }
                    }
                    None => self.find_fences(chunks, appended_start),
                }
            }
            None => self.find_fences(chunks, 0),
        }

        let output = match (self.opening_fence, self.closing_fence) {
            (Some(opening_fence), Some(closing_fence)) => {
                opening_fence + TERMINAL_OUTPUT_OPENING_FENCE.len()..closing_fence
            }
            _ => 0..source_key.1,
        };
        // Text before the previous output's end is unchanged within a generation, so when the
        // output only extends, only the extension can move the end of its text.
        self.output_text_end = if previous_len.is_some()
            && output.start == self.output.start
            && output.end >= self.output.end
        {
            let extension_text_end = trim_end_in_chunks(chunks, self.output.end..output.end);
            if extension_text_end > self.output.end {
                extension_text_end
            } else {
                self.output_text_end
            }
        } else {
            trim_end_in_chunks(chunks, output.clone())
        };
        self.output = output;
        self.source_key = Some(source_key);
        self.preview =
            terminal_output_preview_in_range(chunks, self.output.start..self.output_text_end);
    }

    fn find_fences(&mut self, chunks: [&str; 2], from: usize) {
        self.opening_fence = find_in_chunks(chunks, TERMINAL_OUTPUT_OPENING_FENCE, from);
        self.closing_fence = self.opening_fence.and_then(|opening_fence| {
            rfind_in_chunks(
                chunks,
                TERMINAL_OUTPUT_CLOSING_FENCE,
                opening_fence + TERMINAL_OUTPUT_OPENING_FENCE.len(),
            )
        });
    }
}

/// [`terminal_output_preview`] of `output`, a range of the text that `chunks` join into that
/// ends with non-whitespace, copying only the tail the preview shows.
fn terminal_output_preview_in_range(
    chunks: [&str; 2],
    output: std::ops::Range<usize>,
) -> Option<(Vec<SharedString>, bool)> {
    // Enough bytes for the characters the preview shows, however wide they are.
    const WINDOW_BYTES: usize = TERMINAL_PREVIEW_CHARS * 4 + 4;
    let window_start = ceil_char_boundary_in_chunks(
        chunks,
        output.start.max(output.end.saturating_sub(WINDOW_BYTES)),
    );
    let window = slice_in_chunks(chunks, window_start..output.end)?;
    let (lines, hidden) = terminal_output_preview(&window)?;
    Some((lines, hidden || window_start > output.start))
}

/// The end of `range` of the text that `chunks` join into, without its trailing whitespace.
fn trim_end_in_chunks([head, tail]: [&str; 2], range: std::ops::Range<usize>) -> usize {
    let tail_start = range.start.saturating_sub(head.len());
    let tail_text = tail
        .get(tail_start..range.end.saturating_sub(head.len()))
        .unwrap_or_default()
        .trim_end();
    if !tail_text.is_empty() {
        return head.len() + tail_start + tail_text.len();
    }
    let head_start = range.start.min(head.len());
    let head_text = head
        .get(head_start..range.end.min(head.len()))
        .unwrap_or_default()
        .trim_end();
    (head_start + head_text.len()).max(range.start)
}

fn slice_in_chunks([head, tail]: [&str; 2], range: std::ops::Range<usize>) -> Option<String> {
    let mut text = String::new();
    text.push_str(head.get(range.start.min(head.len())..range.end.min(head.len()))?);
    text.push_str(
        tail.get(range.start.saturating_sub(head.len())..range.end.saturating_sub(head.len()))?,
    );
    Some(text)
}

fn ceil_char_boundary_in_chunks([head, tail]: [&str; 2], index: usize) -> usize {
    if index <= head.len() {
        head.ceil_char_boundary(index)
    } else {
        head.len() + tail.ceil_char_boundary(index - head.len())
    }
}

fn floor_char_boundary_in_chunks([head, tail]: [&str; 2], index: usize) -> usize {
    if index <= head.len() {
        head.floor_char_boundary(index)
    } else {
        head.len() + tail.floor_char_boundary(index - head.len())
    }
}

/// The first occurrence of `pattern` that starts at or after `from` in the text that `chunks`
/// join into. `from` must be a character boundary of that text.
fn find_in_chunks([head, tail]: [&str; 2], pattern: &str, from: usize) -> Option<usize> {
    if from < head.len() {
        if let Some(index) = head.get(from..)?.find(pattern) {
            return Some(from + index);
        }
        let straddle_start = head.len().saturating_sub(pattern.len() - 1).max(from);
        let mut boundary = head.as_bytes()[straddle_start..].to_vec();
        boundary.extend_from_slice(&tail.as_bytes()[..tail.len().min(pattern.len() - 1)]);
        if let Some(index) = boundary
            .windows(pattern.len())
            .position(|window| window == pattern.as_bytes())
        {
            return Some(straddle_start + index);
        }
    }
    let tail_from = from.saturating_sub(head.len());
    tail.get(tail_from..)?
        .find(pattern)
        .map(|index| head.len() + tail_from + index)
}

/// The last occurrence of `pattern` that starts at or after `from` in the text that `chunks`
/// join into. `from` must be a character boundary of that text.
fn rfind_in_chunks([head, tail]: [&str; 2], pattern: &str, from: usize) -> Option<usize> {
    let tail_from = from.saturating_sub(head.len());
    if let Some(index) = tail.get(tail_from..)?.rfind(pattern) {
        return Some(head.len() + tail_from + index);
    }
    if from >= head.len() {
        return None;
    }
    let straddle_start = head.len().saturating_sub(pattern.len() - 1).max(from);
    let mut boundary = head.as_bytes()[straddle_start..].to_vec();
    boundary.extend_from_slice(&tail.as_bytes()[..tail.len().min(pattern.len() - 1)]);
    if let Some(index) = boundary
        .windows(pattern.len())
        .rposition(|window| window == pattern.as_bytes())
    {
        return Some(straddle_start + index);
    }
    head.get(from..)?
        .rfind(pattern)
        .map(|index| from + index)
}

#[derive(Clone, Copy)]
struct CollapseState {
    is_open: bool,
    animating: bool,
    height: Pixels,
    /// The fold's moving edge before device-pixel rounding.
    edge: Pixels,
    /// How open the fold was on the last frame, from 0 to 1.
    progress: f32,
    /// Where the current animation set out from, so a reversal continues from the fold's position.
    from: f32,
    /// The frame the current animation started on.
    started_at: Option<Instant>,
}

impl CollapseState {
    /// Eases toward the open or closed end, starting the clock on the animation's first frame.
    fn advance(&mut self, now: Instant, duration: Duration) -> f32 {
        let started_at = *self.started_at.get_or_insert(now);
        let t = now.saturating_duration_since(started_at).as_secs_f32() / duration.as_secs_f32();
        let eased = fold_easing(t);
        let target = if self.is_open { 1. } else { 0. };
        self.from + (target - self.from) * eased
    }

    fn edge_at(&self, progress: f32, total_height: Pixels) -> Pixels {
        let target = if self.is_open { 1. } else { 0. };
        if self.animating && self.started_at.is_some() && self.progress != target {
            // Late measurements must not shift the edge at an unchanged animation progress.
            let fraction = (progress - self.progress) / (target - self.progress);
            self.edge + (total_height * target - self.edge) * fraction
        } else {
            total_height * progress
        }
    }

    /// Moves the collapse to the frame at `now`, where it spans `total_height`. Advancing again
    /// to the same frame changes nothing, so a fold's steps can advance before they are built.
    fn advance_frame(
        &mut self,
        snap_open: bool,
        total_height: Pixels,
        now: Instant,
        reduce_motion: bool,
        finish: Option<FinishFrame>,
    ) {
        if let Some(frame) = finish
            && self.animating
            && !self.is_open
            && !reduce_motion
        {
            self.progress = self.from * frame.progress;
            self.edge = frame.edge * self.from;
            self.animating = self.progress > 0.001;
            return;
        }
        let previous = *self;
        let duration = collapse_duration(total_height);
        let progress = if self.animating && !(self.is_open && snap_open) && !reduce_motion {
            self.advance(now, duration)
        } else if self.is_open {
            1.
        } else {
            0.
        };
        self.edge = previous.edge_at(progress, total_height);
        self.progress = progress;
        if (self.is_open && progress >= 0.999) || (!self.is_open && progress <= 0.001) {
            self.animating = false;
        }
    }

    /// Rounding the shared edge, not each row, keeps it moving a pixel at a time.
    fn rounded_edge(&self, scale_factor: f32) -> Pixels {
        px((f32::from(self.edge) * scale_factor).round() / scale_factor)
    }

    /// What the collapse shows at `placement` with its edge at `edge`.
    fn shape(&self, placement: FoldPlacement, edge: Pixels) -> FoldShape {
        if !self.is_open && self.progress <= 0.001 {
            return FoldShape {
                height: px(0.),
                builds_content: false,
                opacity: 0.,
            };
        }
        let height = if self.is_open && self.progress >= 0.999 {
            self.height
        } else {
            (edge - placement.height_above).max(px(0.)).min(self.height)
        };
        let opacity = if self.is_open && self.progress >= 0.999 {
            1.
        } else {
            let fade_span = f32::from(self.height).min(FOLD_EDGE_FADE_PX).max(1.);
            let edge_fade = (f32::from(height) / fade_span).clamp(0., 1.);
            // Gently soften the final tail of a close so rows dissolve cleanly into the header.
            let tail_fade = if !self.is_open {
                (self.progress / 0.28).clamp(0., 1.)
            } else {
                1.
            };
            edge_fade * tail_fade
        };
        FoldShape {
            height,
            builds_content: placement.builds_content,
            opacity,
        }
    }
}

/// Steps worth showing as their own rows: canceled calls that never produced output render nothing.
fn tool_call_has_visible_content(tool_call: &ToolCall, cx: &App) -> bool {
    // An unanswered ask_user call is shown by the form docked above the message editor.
    if tool_call
        .tool_name
        .as_ref()
        .is_some_and(|name| name.as_ref() == AskUserTool::NAME)
        && matches!(
            tool_call.status(),
            ToolCallStatus::Pending | ToolCallStatus::InProgress
        )
    {
        return false;
    }
    !matches!(tool_call.status(), ToolCallStatus::Canceled)
        || tool_call.content().iter().any(|content| match content {
            ToolCallContent::ContentBlock { block, .. } => block.visible_content(cx),
            ToolCallContent::Diff(_)
            | ToolCallContent::LegacyDiff { .. }
            | ToolCallContent::Terminal { .. }
            | ToolCallContent::SessionReference(_) => true,
            ToolCallContent::DiffPatch { render, .. } => {
                !render.files.is_empty()
                    || render
                        .fallback
                        .as_ref()
                        .is_some_and(|markdown| !markdown.read(cx).source_is_empty())
            }
            ToolCallContent::Text { markdown, .. } | ToolCallContent::Other { markdown, .. } => {
                !markdown.read(cx).source_is_empty()
            }
        })
}

/// Muted text with a soft brighter band sweeping across it, like Cursor's streaming "Thinking" label.
///
/// Coloring whole glyphs makes a short CJK label step from character to character, and painting
/// a highlight pass over base text double-blends antialiased/ClearType edges into muddy, thickened
/// strokes. Instead, the text is painted once in the peak highlight color across exact,
/// non-overlapping device-pixel strips whose alpha glides smoothly between the muted base and peak.
#[derive(Clone, IntoElement)]
struct ShimmerLabel {
    id: ElementId,
    text: SharedString,
    font_size: Rems,
}

// The clock survives row rebuilds so a stream update doesn't restart the sweep.
struct ShimmerLabelView(ShimmerLabel, Instant);

impl RenderOnce for ShimmerLabel {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let view = window.with_id(self.id.clone(), |window| {
            window.use_state(cx, |_, _| ShimmerLabelView(self.clone(), Instant::now()))
        });
        if view.read(cx).0.text != self.text || view.read(cx).0.font_size != self.font_size {
            view.update(cx, |view, cx| {
                view.0 = self;
                cx.notify();
            });
        }
        view
    }
}

impl Render for ShimmerLabelView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let text = self.0.text.clone();
        let colors = cx.theme().colors();
        if cx.reduce_motion() {
            return div()
                .relative()
                .flex_none()
                .whitespace_nowrap()
                .text_size(self.0.font_size)
                .text_color(colors.text_muted)
                .child(text)
                .into_any_element();
        }
        let mut highlight = colors.text;
        highlight.a = 1.;
        let base_alpha = if cx.theme().appearance().is_light() {
            highlight.l = (highlight.l * 0.4).min(0.10);
            highlight.s *= 0.5;
            0.44
        } else {
            highlight.l = (highlight.l + (1. - highlight.l) * 0.85).max(0.96);
            highlight.s *= 0.25;
            0.45
        };
        if !window.has_compositor() {
            window.request_animation_frame_for_presentation();
        }
        let start = self.1;
        div()
            .relative()
            .flex_none()
            .whitespace_nowrap()
            .text_size(self.0.font_size)
            .child(div().invisible().child(text.clone()))
            .child(
                gpui::canvas(
                    |_, _, _| {},
                    move |bounds, _, window, cx| {
                        paint_shimmer_band(&text, start, highlight, base_alpha, bounds, window, cx)
                    },
                )
                .absolute()
                .inset_0(),
            )
            .into_any_element()
    }
}

/// Cursor TextRoll's roll length (`--cursor-duration-slower`).
const TAIL_TRANSITION_DURATION: Duration = Duration::from_millis(300);
/// How long rolled-in text rests before the next roll, so quick successive changes coalesce into
/// readable rolls to the latest activity instead of interrupting each other.
const TAIL_HOLD_DURATION: Duration = Duration::from_millis(300);
/// How far TextRoll's stage reaches past the row on each side; rolling text fades out over it.
const TAIL_FADE: Pixels = px(6.);

/// CSS `cubic-bezier(.215, .61, .355, 1)`, TextRoll's timing function.
fn text_roll_easing(t: f32) -> f32 {
    let curve = |a: f32, b: f32, u: f32| {
        3. * (1. - u) * (1. - u) * u * a + 3. * (1. - u) * u * u * b + u * u * u
    };
    // x(u) is monotonic, so bisection finds the curve parameter at progress `t`.
    let (mut lo, mut hi) = (0f32, 1f32);
    for _ in 0..24 {
        let mid = (lo + hi) / 2.;
        if curve(0.215, 0.355, mid) < t {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    curve(0.61, 1., (lo + hi) / 2.)
}

fn message_content_has_output(block: &acp_thread::MessageContent, cx: &App) -> bool {
    block.visible_content(cx)
        || block.source_blocks().iter().any(|source| {
            matches!(source, acp_v2::ContentBlock::Text(text) if !text.text.trim().is_empty())
        })
}

#[derive(Clone, PartialEq, Eq)]
struct TailActivity {
    text: SharedString,
    shimmer: bool,
}

impl TailActivity {
    fn waiting_for_confirmation() -> Self {
        Self {
            text: "等待确认".into(),
            shimmer: false,
        }
    }

    fn responding() -> Self {
        Self {
            text: "正在响应".into(),
            shimmer: true,
        }
    }

    fn planning() -> Self {
        Self {
            text: "正在规划".into(),
            shimmer: true,
        }
    }

    fn replying() -> Self {
        Self {
            text: "正在回复".into(),
            shimmer: true,
        }
    }

    fn thinking() -> Self {
        Self {
            text: "正在思考".into(),
            shimmer: true,
        }
    }

    fn tool(tool: &ToolCall, cx: &App) -> Self {
        let verb = match tool.status() {
            ToolCallStatus::Pending => "准备执行",
            _ => match tool.kind() {
                acp_v2::ToolKind::Read => "正在读取",
                acp_v2::ToolKind::Search => "正在搜索",
                acp_v2::ToolKind::Execute => "正在执行",
                _ => "正在调用",
            },
        };
        let source = tool.label.read(cx).source();
        let detail = source.split_whitespace().join(" ");
        let detail = util::truncate_and_trailoff(&detail, 100);
        let name = tool
            .tool_name
            .as_ref()
            .filter(|name| !name.is_empty() && !detail.contains(name.as_ref()));
        Self {
            text: match name {
                Some(name) => format!("{verb} {name}：{detail}").into(),
                None => format!("{verb} {detail}").into(),
            },
            shimmer: true,
        }
    }
}

struct TailActivityView {
    thread: Entity<AcpThread>,
    _request_elicitations_subscription: Option<Subscription>,
    turn: Option<(u64, usize)>,
    active_tools: BTreeSet<usize>,
    activity: TailActivity,
    current: TailActivity,
    previous: Option<TailActivity>,
    /// Fixed by the first frame presented with the roll, like TextRoll's composited animation.
    transition_start: AnimationStart,
    transition_task: Option<Task<()>>,
    hold_task: Option<Task<()>>,
    /// Bumped by each roll and part of both layer ids, so both restart their shimmer like
    /// TextRoll's remounted items.
    sequence: u64,
    sync_scheduled: bool,
}

impl TailActivityView {
    fn new(thread: Entity<AcpThread>, cx: &mut Context<Self>) -> Self {
        let request_elicitations_subscription = thread
            .read(cx)
            .connection()
            .request_elicitations()
            .map(|store| {
                cx.observe(&store, |this, _store, cx| {
                    this.sync(None, cx);
                })
            });
        let mut this = Self {
            thread,
            _request_elicitations_subscription: request_elicitations_subscription,
            turn: None,
            active_tools: BTreeSet::new(),
            activity: TailActivity::responding(),
            current: TailActivity::responding(),
            previous: None,
            transition_start: AnimationStart::default(),
            transition_task: None,
            hold_task: None,
            sequence: 0,
            sync_scheduled: false,
        };
        this.sync(None, cx);
        this
    }

    fn reset(&mut self, cx: &mut Context<Self>) {
        // A reset discards what updates queued before it would show, as when they synced at once.
        self.sync_scheduled = false;
        self.turn = None;
        self.active_tools.clear();
        self.activity = TailActivity::responding();
        self.settle(cx);
    }

    fn settle(&mut self, cx: &mut Context<Self>) {
        self.current = self.activity.clone();
        self.previous = None;
        self.transition_start = AnimationStart::default();
        self.transition_task = None;
        self.hold_task = None;
        cx.notify();
    }

    fn update_tool(&mut self, index: usize, cx: &App) {
        if let Some(AgentThreadEntry::ToolCall(tool)) = self.thread.read(cx).entries().get(index)
            && matches!(
                tool.status(),
                ToolCallStatus::Pending | ToolCallStatus::InProgress
            )
        {
            self.active_tools.insert(index);
        } else {
            self.active_tools.remove(&index);
        }
    }

    fn schedule_sync(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.turn.is_some_and(|(_, start)| index >= start) {
            self.update_tool(index, cx);
        }
        if self.sync_scheduled {
            return;
        }
        self.sync_scheduled = true;
        cx.on_next_frame(window, |this, _window, cx| {
            if this.sync_scheduled {
                this.sync_scheduled = false;
                this.sync(None, cx);
            }
        });
    }

    fn sync(&mut self, event: Option<&AcpThreadEvent>, cx: &mut Context<Self>) {
        let thread = self.thread.read(cx);
        if thread.status() != ThreadStatus::Generating
            || thread.is_compacting()
            || matches!(
                event,
                Some(AcpThreadEvent::ConnectionLost | AcpThreadEvent::LoadError(_))
            )
        {
            self.reset(cx);
            return;
        }
        let generation = thread.activity_generation();
        let entries = thread.entries();
        let appended = matches!(event, Some(AcpThreadEvent::NewEntry));
        if self.turn.is_none_or(|(previous, _)| previous != generation)
            || matches!(event, Some(AcpThreadEvent::EntriesRemoved(_)))
            || (appended && entries.last().is_some_and(is_turn_start))
        {
            let start = entries
                .iter()
                .rposition(is_turn_start)
                .map_or(0, |ix| ix + 1);
            self.reset(cx);
            self.turn = Some((generation, start));
            for index in start..self.thread.read(cx).entries().len() {
                self.update_tool(index, cx);
            }
        } else if appended && let Some(index) = entries.len().checked_sub(1) {
            self.update_tool(index, cx);
        }
        let thread = self.thread.read(cx);
        let entries = thread.entries();
        let waiting_for_confirmation = thread.is_waiting_for_confirmation()
            || thread
                .connection()
                .request_elicitations()
                .is_some_and(|store| {
                    store.read(cx).elicitations().iter().any(|elicitation| {
                        matches!(elicitation.status, ElicitationStatus::Pending { .. })
                    })
                });
        let active = self.active_tools.last().and_then(|&index| {
            let AgentThreadEntry::ToolCall(tool) = entries.get(index)? else {
                return None;
            };
            Some(TailActivity::tool(tool, cx))
        });
        let active_count = self.active_tools.len();
        let turn_start = self.turn.map_or(entries.len(), |(_, start)| start);
        let turn_entries = entries.get(turn_start..).unwrap_or(&[]);
        let has_turn_output_or_tool = turn_entries.iter().any(|entry| match entry {
            AgentThreadEntry::ToolCall(_) | AgentThreadEntry::Elicitation(_) => true,
            AgentThreadEntry::AssistantMessage(message) => {
                message.chunks.iter().any(|chunk| match chunk {
                    AssistantMessageChunk::Message { block, .. }
                    | AssistantMessageChunk::Thought { block, .. } => {
                        message_content_has_output(block, cx)
                    }
                })
            }
            AgentThreadEntry::UserMessage(_)
            | AgentThreadEntry::SessionMessage(_)
            | AgentThreadEntry::ContextCompaction(_) => false,
        });
        let (thinking, replying) = match turn_entries.last() {
            Some(AgentThreadEntry::AssistantMessage(message)) => match message.chunks.last() {
                Some(AssistantMessageChunk::Thought { .. }) => (true, false),
                Some(AssistantMessageChunk::Message { block, .. }) => {
                    (false, message_content_has_output(block, cx))
                }
                None => (false, false),
            },
            _ => (false, false),
        };
        let activity = if waiting_for_confirmation {
            TailActivity::waiting_for_confirmation()
        } else if let Some(mut tool_activity) = active {
            if active_count > 1 {
                tool_activity.text =
                    format!("{}（另有 {} 个工具）", tool_activity.text, active_count - 1).into();
            }
            tool_activity
        } else if thinking {
            TailActivity::thinking()
        } else if replying {
            TailActivity::replying()
        } else if !has_turn_output_or_tool {
            TailActivity::responding()
        } else {
            TailActivity::planning()
        };
        self.activity = activity;
        if matches!(event, Some(AcpThreadEvent::Error | AcpThreadEvent::Refusal)) {
            self.settle(cx);
            return;
        }
        self.roll_to_activity(cx);
    }

    fn roll_to_activity(&mut self, cx: &mut Context<Self>) {
        if self.current == self.activity {
            return;
        }
        if cx.reduce_motion() || self.turn.is_none() {
            self.current = self.activity.clone();
            self.previous = None;
            self.hold_task = None;
        } else if self.previous.is_some() && self.transition_start.get().is_none() {
            // No frame has shown the queued roll, so `previous` is still the text on screen.
            self.current = self.activity.clone();
            if self.previous.as_ref() == Some(&self.current) {
                self.previous = None;
            }
        } else {
            if self.hold_task.is_some() {
                return;
            }
            let now = cx.background_executor().now();
            let hold_end = self
                .transition_start
                .get()
                .map(|start| start + TAIL_TRANSITION_DURATION + TAIL_HOLD_DURATION)
                .filter(|hold_end| *hold_end > now);
            if let Some(hold_end) = hold_end {
                self.hold_task = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(hold_end - now).await;
                    this.update(cx, |this, cx| {
                        this.hold_task = None;
                        this.roll_to_activity(cx);
                    })
                    .log_err();
                }));
                return;
            }
            self.previous = Some(std::mem::replace(
                &mut self.current,
                self.activity.clone(),
            ));
            self.sequence += 1;
            self.transition_start = AnimationStart::default();
        }
        self.transition_task = None;
        cx.notify();
    }
}

impl Render for TailActivityView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if cx.reduce_motion() {
            self.previous = None;
            self.transition_task = None;
        }
        if self.previous.is_some() {
            let ended = self
                .transition_start
                .get()
                .is_some_and(|start| window.frame_time() >= start + TAIL_TRANSITION_DURATION);
            if ended {
                self.previous = None;
                self.transition_task = None;
            } else if self.transition_task.is_none() {
                let start = self.transition_start.clone();
                self.transition_task = Some(cx.spawn(async move |this, cx| {
                    // The roll starts once a frame shows it, normally a vsync or two from now.
                    cx.background_executor()
                        .timer(TAIL_TRANSITION_DURATION)
                        .await;
                    // Still unstarted means no frame showed it, e.g. in a minimized window.
                    if let Some(start) = start.get() {
                        let remaining = (start + TAIL_TRANSITION_DURATION)
                            .saturating_duration_since(cx.background_executor().now());
                        cx.background_executor().timer(remaining).await;
                    }
                    this.update(cx, |this, cx| {
                        this.previous = None;
                        this.transition_task = None;
                        cx.notify();
                    })
                    .log_err();
                }));
            }
        }
        let rolling = self.previous.is_some();
        let font_size = rems(
            theme_settings::ThemeSettings::get_global(cx).agent_ui_font_size(cx)
                / window.rem_size(),
        );
        let height = (font_size * 1.5).to_pixels(window.rem_size());
        // Each text travels past the stage margin as well as the row: the fade only partly hides
        // text next to the row, so a leaving descender strip would stay visible above the row
        // and vanish abruptly when the leaving layer is removed.
        let travel = height + TAIL_FADE;
        let layer = |activity: &TailActivity, id: ElementId, from: Pixels, to: Pixels| {
            let layer = div()
                .absolute()
                .left_0()
                .top(TAIL_FADE)
                .w_full()
                .h(height)
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .map(|layer| {
                    if activity.shimmer {
                        layer.child(ShimmerLabel {
                            id,
                            text: activity.text.clone(),
                            font_size,
                        })
                    } else {
                        layer.child(activity.text.clone())
                    }
                });
            if rolling {
                layer
                    .with_compositor_translation(TranslationAnimation {
                        start: self.transition_start.clone(),
                        duration: TAIL_TRANSITION_DURATION,
                        from: gpui::point(px(0.), from),
                        to: gpui::point(px(0.), to),
                        easing: text_roll_easing,
                    })
                    .into_any_element()
            } else {
                layer.into_any_element()
            }
        };
        // Stands in for TextRoll's mask-image, which gpui can't apply to text: the panel background
        // ramps over the stage margins, hiding the rolling text exactly as the mask would.
        let background = cx.theme().colors().editor_background;
        let fade = |angle: f32| {
            div()
                .absolute()
                .left_0()
                .w_full()
                .h(TAIL_FADE)
                .bg(linear_gradient(
                    angle,
                    linear_color_stop(background, 0.),
                    linear_color_stop(background.opacity(0.), 1.),
                ))
        };
        div()
            .relative()
            .w_full()
            .min_w_0()
            .h(height)
            .text_size(font_size)
            .line_height(height)
            .text_color(cx.theme().colors().text_muted)
            .child(
                // TextRoll's stage: clipped TAIL_FADE beyond the row, inside the row's own padding.
                div()
                    .absolute()
                    .top(-TAIL_FADE)
                    .left_0()
                    .w_full()
                    .h(height + TAIL_FADE * 2.)
                    .overflow_hidden()
                    .when_some(self.previous.as_ref(), |stage, previous| {
                        stage.child(layer(
                            previous,
                            ("tail-previous", self.sequence).into(),
                            px(0.),
                            -travel,
                        ))
                    })
                    .child(layer(
                        &self.current,
                        ("tail-current", self.sequence).into(),
                        travel,
                        px(0.),
                    ))
                    .when(rolling, |stage| {
                        stage.child(fade(180.).top_0()).child(fade(0.).bottom_0())
                    }),
            )
    }
}

const SHIMMER_MIN_HALF_WIDTH_PX: f32 = 30.;
const SHIMMER_MAX_HALF_WIDTH_PX: f32 = 120.;
const SHIMMER_WIDTH_FRACTION: f32 = 0.28;
const SHIMMER_ACTIVE_FRACTION: f32 = 0.80;
// Each strip repaints the whole shaped line under a clip and adds a compositor animation.
const SHIMMER_MAX_COLUMNS: i32 = 24;

/// Paints fixed, non-overlapping device-pixel strips once in the highlight color. Each strip's
/// alpha sweeps between `base_alpha` and `1.0` on the compositor clock, avoiding double-blended
/// glyph edges and sizing the highlight band to the actual shaped text width.
fn paint_shimmer_band(
    text: &SharedString,
    start: Instant,
    highlight: Hsla,
    base_alpha: f32,
    bounds: gpui::Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    if f32::from(bounds.size.width) <= 0. || f32::from(bounds.size.height) <= 0. {
        return;
    }
    let style = window.text_style();
    let font_size = style.font_size.to_pixels(window.rem_size());
    let runs = [TextRun {
        color: highlight,
        ..style.to_run(text.len())
    }];
    let mut line = window
        .text_system()
        .shape_line(text.clone(), font_size, &runs, None);
    if line.width > bounds.size.width + px(1.) {
        let mut line_wrapper = cx.text_system().line_wrapper(style.font(), font_size);
        let (truncated_text, truncated_runs) = line_wrapper.truncate_line(
            text.clone(),
            bounds.size.width,
            "…",
            &runs,
            gpui::TruncateFrom::End,
        );
        line = window
            .text_system()
            .shape_line(truncated_text, font_size, &truncated_runs, None);
    }

    let text_width = f32::from(line.width).min(f32::from(bounds.size.width));
    if text_width <= 0. {
        return;
    }
    let mask_bounds = window.content_mask().bounds;
    let paint_left = f32::from(bounds.left()).max(f32::from(mask_bounds.left()));
    let paint_right = (f32::from(bounds.left()) + f32::from(line.width))
        .min(f32::from(bounds.right()))
        .min(f32::from(mask_bounds.right()));
    if paint_right <= paint_left {
        return;
    }

    let line_height = window.line_height();
    let scale_factor = window.scale_factor();
    let start_pixel = (paint_left * scale_factor).floor() as i32 - 1;
    let end_pixel = (paint_right * scale_factor).ceil() as i32 + 1;
    let total_pixels = end_pixel - start_pixel;
    if total_pixels <= 0 {
        return;
    }
    let step_pixels = ((total_pixels + SHIMMER_MAX_COLUMNS - 1) / SHIMMER_MAX_COLUMNS).max(1);

    let left = f32::from(bounds.left());
    let half_width = (text_width * SHIMMER_WIDTH_FRACTION)
        .clamp(SHIMMER_MIN_HALF_WIDTH_PX, SHIMMER_MAX_HALF_WIDTH_PX);
    let travel = text_width + half_width * 2.;
    let duration = Duration::from_secs_f32((1.5 + text_width / 900.).clamp(1.5, 2.3));

    let mut pixel_x = start_pixel;
    while pixel_x < end_pixel {
        let next_pixel_x = (pixel_x + step_pixels).min(end_pixel);
        let x_in_label = ((pixel_x + next_pixel_x) as f32 * 0.5) / scale_factor - left;
        let animation = gpui::LoopAnimation {
            start,
            duration,
            easing: Arc::new(move |phase| {
                if phase >= SHIMMER_ACTIVE_FRACTION {
                    return base_alpha;
                }
                let sweep = phase / SHIMMER_ACTIVE_FRACTION;
                let center = -half_width + sweep * travel;
                let distance = (x_in_label - center) / half_width;
                if distance.abs() >= 1. {
                    base_alpha
                } else {
                    let cosine = 0.5 * (1. + (distance * std::f32::consts::PI).cos());
                    let intensity = cosine * cosine;
                    base_alpha + (1. - base_alpha) * intensity
                }
            }),
        };
        // Inset by 0.25 device pixels on each side so `cover_bounds` (floor/ceil) always snaps to
        // the exact `[pixel_x, next_pixel_x]` device-pixel strip without overlapping neighbors.
        let column_bounds = gpui::Bounds::from_corners(
            gpui::point(px((pixel_x as f32 + 0.25) / scale_factor), bounds.top()),
            gpui::point(
                px((next_pixel_x as f32 - 0.25) / scale_factor),
                bounds.bottom(),
            ),
        );
        window.with_content_mask(
            Some(gpui::ContentMask {
                bounds: column_bounds,
            }),
            |window| {
                window.with_compositor_loop_opacity(animation, |window| {
                    line.paint(
                        bounds.origin,
                        line_height,
                        gpui::TextAlign::Left,
                        None,
                        window,
                        cx,
                    )
                    .log_err();
                })
            },
        );
        pixel_x = next_pixel_x;
    }
}

/// Critically damped, so hover reveals and opacity crossfades never overshoot.
const HOVER_SPRING: gpui::SpringConfig = gpui::SpringConfig::new(420., 41., 1.);
/// Critically damped to look finished within [`COLLAPSE_DURATION`]. Rotation isn't snapped to whole
/// pixels, so a spring's slow tail doesn't show here the way it does on a height.
const CHEVRON_SPRING: gpui::SpringConfig = gpui::SpringConfig::new(1090., 66., 1.);
/// Base collapse length; taller folds stretch slightly up to [`MAX_COLLAPSE_DURATION`] so
/// collapsing many tool calls glides smoothly instead of snapping abruptly.
const COLLAPSE_DURATION: Duration = Duration::from_millis(240);
const MAX_COLLAPSE_DURATION: Duration = Duration::from_millis(360);
/// Distance over which a folding row softly fades as the moving edge crosses it.
const FOLD_EDGE_FADE_PX: f32 = 36.;

fn fold_easing(t: f32) -> f32 {
    let t = t.clamp(0., 1.);
    // Smooth cubic-bezier(0.25, 0.9, 0.3, 1.0) solved via bisection for monotonic x(u).
    let curve = |a: f32, b: f32, u: f32| {
        3. * (1. - u) * (1. - u) * u * a + 3. * (1. - u) * u * u * b + u * u * u
    };
    let (mut lo, mut hi) = (0f32, 1f32);
    for _ in 0..20 {
        let mid = (lo + hi) * 0.5;
        if curve(0.25, 0.3, mid) < t {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    curve(0.9, 1.0, (lo + hi) * 0.5)
}

fn collapse_duration(total_height: Pixels) -> Duration {
    let height = f32::from(total_height).max(0.);
    // Scale duration gently between 240ms (short/single row) and 360ms (full viewport fold).
    let extra_ms = ((height - 120.).max(0.) / 560.).min(1.)
        * (MAX_COLLAPSE_DURATION.as_secs_f32() - COLLAPSE_DURATION.as_secs_f32())
        * 1000.;
    COLLAPSE_DURATION + Duration::from_millis(extra_ms.round() as u64)
}

fn spring_to(config: gpui::SpringConfig, target: f32) -> gpui::SpringAnimation<f32> {
    gpui::SpringAnimation::new(config)
        .to(target)
        .with_epsilon(0.002)
}

pub(crate) fn tool_status_icon(
    running: bool,
    size: IconSize,
    settled: Option<Icon>,
) -> impl IntoElement {
    h_flex().relative().flex_none().justify_center().with_spring(
        "tool-progress",
        spring_to(HOVER_SPRING, if running { 1. } else { 0. }),
        move |slot, progress| {
            let progress = progress.clamp(0., 1.);
            let has_icon = settled.is_some();
            slot.when_some(settled, |slot, icon| {
                slot.child(div().opacity(1. - progress).child(icon.size(size)))
            })
            .when(progress > 0., |slot| {
                slot.when(!has_icon, |slot| slot.w(rems(size.rems().0 * progress)))
                    .child(
                        div()
                            .flex_none()
                            .when(has_icon, |layer| layer.absolute().inset_0())
                            .opacity(progress)
                            .child(
                                Icon::new(IconName::LoadCircle)
                                    .size(size)
                                    .color(Color::Muted)
                                    .with_rotate_animation(2),
                            ),
                    )
            })
        },
    )
}

/// A step label that crossfades from its "working" text to its settled text.
/// A newly mounted spring starts at its target, so finished history renders settled immediately.
fn status_label(
    id: impl Into<ElementId>,
    live_text: SharedString,
    done_text: SharedString,
    is_live: bool,
    font_size: Rems,
    cx: &App,
) -> impl IntoElement {
    let id = id.into();
    let done_color = cx.theme().colors().text_muted;
    let live_label = div()
        .text_color(done_color)
        .child(live_text.clone())
        .into_any_element();
    let reserved_text = if done_text.chars().count() > live_text.chars().count() {
        done_text.clone()
    } else {
        live_text
    };
    div()
        .relative()
        .flex_none()
        .whitespace_nowrap()
        .text_size(font_size)
        // Keep the longer label's width so the summary and chevron do not jump.
        .child(div().invisible().child(reserved_text))
        .with_spring(
            id,
            spring_to(HOVER_SPRING, if is_live { 0. } else { 1. }),
            move |label, progress| {
                let progress = progress.clamp(0., 1.);
                label
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .text_color(done_color)
                            .opacity(progress)
                            .child(done_text),
                    )
                    .when(progress < 0.999, |label| {
                        label.child(
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .opacity(1. - progress)
                                .child(live_label),
                        )
                    })
            },
        )
}

/// Fades `child` in and out instead of toggling its visibility; hidden children ignore the mouse.
fn fade_in_when(
    id: impl Into<ElementId>,
    visible: bool,
    child: impl IntoElement,
) -> impl IntoElement {
    let child = child.into_any_element();
    div().flex_none().with_spring(
        id,
        spring_to(HOVER_SPRING, if visible { 1. } else { 0. }),
        move |container, opacity| {
            let opacity = opacity.clamp(0., 1.);
            container
                .opacity(opacity)
                .when(opacity <= 0.001, |container| container.invisible())
                .child(child)
        },
    )
}

/// Turns the chevron over in about the time the content it reveals takes to fold.
fn rotating_disclosure(
    id: impl Into<ElementId>,
    is_open: bool,
    disclosure: Disclosure,
) -> impl IntoElement {
    // Each state settles on its own icon at zero rotation: rotated sprites can't be replayed,
    // so a resting rotation would rebuild the whole list row on every scroll frame.
    let settled_progress = if is_open { 1. } else { 0. };
    disclosure
        .opened_icon(IconName::ChevronUp)
        .closed_icon(IconName::ChevronDown)
        .with_spring(
            id,
            spring_to(CHEVRON_SPRING, settled_progress),
            move |disclosure, progress| {
                disclosure.icon_transformation(gpui::Transformation::rotate(gpui::radians(
                    (progress.clamp(0., 1.) - settled_progress) * std::f32::consts::PI,
                )))
            },
        )
}

/// A piece of an assistant row, spaced from the piece above it.
fn spaced_piece(piece: AnyElement, has_leading_piece: bool) -> AnyElement {
    div()
        .w_full()
        .when(has_leading_piece, |this| this.pt_3())
        .child(piece)
        .into_any_element()
}

/// How long rows entering the conversation take to fade in, and how far they rise meanwhile.
const ENTRANCE_DURATION: Duration = Duration::from_millis(220);
const ENTRANCE_RISE: Pixels = px(12.);

/// The entrance easing: ease-out-quint covers most of the way in the first two frames, which
/// reads as a pop rather than a rise.
fn ease_out_cubic(delta: f32) -> f32 {
    1. - (1. - delta).powi(3)
}

fn fade_on_mount(id: impl Into<ElementId>, child: impl IntoElement) -> impl IntoElement {
    div().child(child).with_animation(
        id,
        Animation::new(ENTRANCE_DURATION).with_easing(ease_out_cubic),
        |container, delta| container.opacity(delta),
    )
}

fn turn_enter_id(kind: &str, (entry_ix, chunk_ix): StepPos) -> SharedString {
    format!("turn-enter-{kind}-{entry_ix}-{chunk_ix}").into()
}

/// Where a recently added entry's enter animation stands.
#[derive(Clone, Copy)]
enum EntryEnter {
    /// Not drawn with its content ready yet.
    Pending,
    /// First drawn ready in the frame with this draw count.
    Drawn(u64),
    /// Playing from this vsync.
    Started(Instant),
    Settled,
}

/// How a step shows under its turn and group.
#[derive(Clone, Copy, PartialEq)]
enum StepView {
    Shown,
    /// The latest step of a live turn, entering as it streams in.
    Entering,
    /// A step of a step group, kept mounted while folded so it can animate with its group.
    Grouped(GroupedStep),
}

impl StepView {
    fn is_entering(self) -> bool {
        matches!(
            self,
            Self::Entering | Self::Grouped(GroupedStep { entering: true, .. })
        )
    }

    fn builds_content(self) -> bool {
        match self {
            Self::Shown | Self::Entering => true,
            Self::Grouped(step) => step.fold.builds_content,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct GroupedStep {
    /// The first step of the group, which keys its fold.
    group: StepPos,
    is_open: bool,
    /// Opens at once, for steps that search or the user is waiting on.
    snap_open: bool,
    entering: bool,
    fold: FoldPlacement,
}

/// What a step shows under its turn and group: see [`ThreadView::step_headers`].
struct StepHeaders {
    /// The turn's work header, kept apart from `headers` as it stays in place while the steps
    /// under it fold.
    turn_header: Option<AnyElement>,
    headers: Vec<AnyElement>,
    view: StepView,
}

/// A list row showing some of a turn's process: its entry, and which part of the entry it shows.
type TurnRow = (usize, usize);

/// A row of a turn's process, kept mounted while folded so it can animate with its turn.
#[derive(Clone, Copy)]
struct TurnFoldRow {
    /// The turn's first entry, which keys its fold.
    turn: usize,
    row: TurnRow,
    is_open: bool,
    /// Opens at once, while thread search shows every step.
    snap_open: bool,
    fold: FoldPlacement,
}

/// Rows folding under one moving edge, in display order: the steps of a step group, or the
/// [`TurnRow`]s of a turn's process.
#[derive(Default)]
struct Fold {
    rows: std::collections::BTreeMap<StepPos, FoldStep>,
    /// How far the moving edge travels: rows past the viewport have nothing to show animating.
    height_limit: Option<Pixels>,
    /// The fold's last row, as of the last placement.
    end: StepPos,
    /// Whether [`ThreadView::advance_fold`] or [`ThreadView::advance_turn_fold`] runs before
    /// each frame.
    advancing: bool,
}

/// A turn's process folding under its work header.
#[derive(Default)]
struct TurnFold {
    fold: Fold,
    /// The open state the fold is explicitly animating toward (from clicking the work header or
    /// when a live turn finishes). Other state changes, such as thread restore, settle at once.
    target: Option<bool>,
    finish: Option<TurnFinish>,
}

#[derive(Default)]
struct TurnFinish {
    first_draw: Option<u64>,
    start: Option<(Instant, Pixels)>,
}

#[derive(Clone, Copy, PartialEq)]
struct FinishFrame {
    progress: f32,
    edge: Pixels,
}

impl TurnFinish {
    fn layout_frame(&mut self, window: &Window, height: Pixels) -> FinishFrame {
        // The first layout separates the final answer from the process. Its cost and the old
        // combined height must not count toward the motion of the remaining rows.
        if self.start.is_none()
            && *self.first_draw.get_or_insert(window.draw_count()) == window.draw_count()
        {
            return FinishFrame {
                progress: 1.,
                edge: height,
            };
        }
        self.frame(window.frame_time(), height)
    }

    fn frame(&mut self, now: Instant, height: Pixels) -> FinishFrame {
        let (start, height) = *self.start.get_or_insert((now, height));
        let duration = collapse_duration(height).as_secs_f32() * 1.25;
        let elapsed = now.saturating_duration_since(start).as_secs_f32();
        let t = (elapsed / duration).min(1.);
        let progress = 1. - t * t * (3. - 2. * t);
        FinishFrame {
            progress,
            edge: height * progress,
        }
    }
}

struct FoldStep {
    state: Rc<Cell<CollapseState>>,
    snap_open: bool,
    /// The height the step takes until it is built and measured.
    estimated_height: Pixels,
    /// The retained list row showing the step, and what it showed when built.
    shown: Option<(ListRowInvalidator, FoldShape)>,
}

impl FoldStep {
    fn height(&self) -> Pixels {
        let height = self.state.get().height;
        if height > px(0.) {
            height
        } else {
            self.estimated_height
        }
    }
}

impl Fold {
    /// The height of the open rows above `pos` and of the whole fold, as last measured with rows
    /// not built yet estimated, and the furthest any row's edge has moved.
    fn extent(
        &self,
        start: StepPos,
        pos: StepPos,
        viewport_height: Pixels,
    ) -> (Pixels, Pixels, Pixels) {
        let mut height_above = px(0.);
        let mut total_height = px(0.);
        let mut edge = px(0.);
        for (row_pos, step) in self.rows.range(start..=self.end) {
            let row = step.state.get();
            // Rows that finished folding, such as ones scrolled out of view, take up no height.
            if row.is_open || row.animating {
                let height = step.height();
                total_height += height;
                edge = edge.max(row.edge);
                if *row_pos < pos {
                    height_above += height;
                }
            }
        }
        let total_height = total_height.min(self.height_limit.unwrap_or(viewport_height));
        (height_above, total_height, edge)
    }

    /// Where the step at `pos`, in the state `row`, sits among the fold's rows.
    fn placement(
        &self,
        start: StepPos,
        pos: StepPos,
        row: CollapseState,
        snap_open: bool,
        viewport_height: Pixels,
    ) -> FoldPlacement {
        // Only a moving edge clips rows. Settled open rows use their natural height.
        if !row.animating {
            return FoldPlacement {
                height_above: px(0.),
                total_height: px(0.),
                finish: None,
                builds_content: row.is_open,
            };
        }
        let (height_above, total_height, edge) = self.extent(start, pos, viewport_height);
        Self::moving_placement(
            row,
            snap_open,
            height_above,
            total_height,
            edge,
            viewport_height,
        )
    }

    fn moving_placement(
        row: CollapseState,
        snap_open: bool,
        height_above: Pixels,
        total_height: Pixels,
        edge: Pixels,
        viewport_height: Pixels,
    ) -> FoldPlacement {
        // Covers the edge's largest step between frames, so a row is built before it is reached.
        const LOOK_AHEAD: f32 = 0.3;
        let look_ahead = (total_height * LOOK_AHEAD).min(viewport_height);
        FoldPlacement {
            height_above,
            total_height,
            finish: None,
            builds_content: if row.animating {
                !row.is_open || snap_open || edge + look_ahead >= height_above
            } else {
                row.is_open
            },
        }
    }

    /// Records what the row of step `pos` drew of the fold this frame. Returns whether the fold
    /// has to start advancing before each frame, as a retained row isn't built every frame.
    fn record_frame(&mut self, pos: StepPos, frame: &CollapseFrame, window: &Window) -> bool {
        let row = window.list_row_invalidator();
        if let Some((row, step)) = row.clone().zip(self.rows.get_mut(&pos)) {
            step.shown = Some((row, frame.shape));
        }
        if !frame.animating {
            return false;
        }
        if row.is_none() {
            // Only a retained row can be rebuilt alone, so others are built every frame.
            window.request_animation_frame_for_presentation();
            return false;
        }
        !std::mem::replace(&mut self.advancing, true)
    }

    /// Advances every step from `start` to the frame about to be drawn, and returns the retained
    /// rows whose part of the fold changes, with what each showed before.
    fn advance(
        &mut self,
        start: StepPos,
        window: &Window,
        reduce_motion: bool,
        finish: Option<&mut TurnFinish>,
    ) -> Vec<(StepPos, ListRowInvalidator, FoldShape)> {
        let now = window.frame_time();
        let scale_factor = window.scale_factor();
        let viewport_height = window.viewport_size().height;
        // Steps advance in the fold's extent before the frame, as each does when it is built.
        let (_, total_height, _) = self.extent(start, start, viewport_height);
        let finish = finish.map(|finish| finish.frame(now, total_height));
        let mut updated_height = px(0.);
        let mut edge = px(0.);
        let mut moving = Vec::new();
        for (pos, step) in self.rows.range(start..=self.end) {
            let mut state = step.state.get();
            let waits_for_content = state.is_open
                && step
                    .shown
                    .as_ref()
                    .is_some_and(|(_, shown)| !shown.builds_content);
            if state.animating || waits_for_content {
                if state.animating {
                    state.advance_frame(step.snap_open, total_height, now, reduce_motion, finish);
                    step.state.set(state);
                }
                moving.push((*pos, state, step.snap_open, updated_height));
            }
            if state.animating || (finish.is_none() && state.is_open) {
                updated_height += step.height();
                edge = edge.max(state.edge);
            }
        }
        let updated_height = updated_height.min(self.height_limit.unwrap_or(viewport_height));
        let mut advancing = false;
        let mut rebuilds = Vec::new();
        for (pos, state, snap_open, height_above) in moving {
            let placement = if finish.is_some() {
                FoldPlacement {
                    height_above,
                    total_height,
                    finish,
                    builds_content: state.animating,
                }
            } else {
                Self::moving_placement(
                    state,
                    snap_open,
                    height_above,
                    updated_height,
                    edge,
                    viewport_height,
                )
            };
            let shape = state.shape(placement, state.rounded_edge(scale_factor));
            advancing |= state.animating || (state.is_open && !shape.builds_content);
            if let Some((row, shown)) = self.rows.get_mut(&pos).and_then(|step| step.shown.as_mut())
                && shown.needs_rebuild(shape)
            {
                // A row that is no longer drawn won't record what it shows; assume it does.
                rebuilds.push((pos, row.clone(), *shown));
                *shown = shape;
            }
        }
        self.advancing = advancing;
        rebuilds
    }
}

/// What a collapse shows of its content: the height it takes, whether the content is built,
/// and its opacity.
#[derive(Clone, Copy, PartialEq)]
struct FoldShape {
    height: Pixels,
    builds_content: bool,
    opacity: f32,
}

impl FoldShape {
    /// Whether a row built showing `self` must be built again to show `next`: its height or
    /// visible opacity changes, or its content must be built to be measured before the edge
    /// reaches it. Content no longer needed shows nothing at the same height, so it can stay.
    fn needs_rebuild(self, next: Self) -> bool {
        self.height != next.height
            || (next.builds_content && !self.builds_content)
            || (self.height > px(0.) && (self.opacity - next.opacity).abs() > 0.01)
    }
}

/// How a collapse was built for a frame.
struct CollapseFrame {
    shape: FoldShape,
    /// Whether later frames change it: it is moving, or the edge has yet to reach its content.
    animating: bool,
}

/// Where a folding step sits among the rows its group reveals together, as of the last paint.
#[derive(Clone, Copy, PartialEq)]
struct FoldPlacement {
    height_above: Pixels,
    total_height: Pixels,
    finish: Option<FinishFrame>,
    /// False for rows the moving edge won't reach yet, which keep their height but skip building.
    builds_content: bool,
}

struct GeneratingSpinner {
    variant: SpinnerVariant,
}

impl GeneratingSpinner {
    fn new(variant: SpinnerVariant) -> Self {
        Self { variant }
    }
}

impl Render for GeneratingSpinner {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        SpinnerLabel::with_variant(self.variant).size(LabelSize::Small)
    }
}

#[derive(IntoElement)]
struct GeneratingSpinnerElement {
    variant: SpinnerVariant,
}

impl GeneratingSpinnerElement {
    fn new(variant: SpinnerVariant) -> Self {
        Self { variant }
    }
}

impl RenderOnce for GeneratingSpinnerElement {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let id = match self.variant {
            SpinnerVariant::Dots => "generating-spinner-view",
            SpinnerVariant::Sand => "confirmation-spinner-view",
            _ => "spinner-view",
        };
        window.with_id(id, |window| {
            window.use_state(cx, |_, _| GeneratingSpinner::new(self.variant))
        })
    }
}

pub enum AcpThreadViewEvent {
    Interacted,
}

impl EventEmitter<AcpThreadViewEvent> for ThreadView {}

/// `cat -n`-style numbered code block, already stripped of its line-number
/// prefixes and ready to render. Line numbers are guaranteed to be contiguous
/// starting at `first_number`, so we only store the first number and the line
/// count rather than allocating a per-line `Vec`.
struct ParsedCatNumberedCode {
    code: String,
    first_number: u32,
    line_count: usize,
}

fn parse_cat_numbered_markdown_code_block(markdown: &str) -> Option<ParsedCatNumberedCode> {
    let (_tag, code) = parse_single_fenced_code_block(markdown)?;
    parse_cat_numbered_code(code)
}

fn parse_single_fenced_code_block(markdown: &str) -> Option<(&str, &str)> {
    let first_non_backtick = markdown.find(|character| character != '`')?;
    if first_non_backtick < 3 {
        return None;
    }

    let fence = &markdown[..first_non_backtick];
    let after_opening_fence = &markdown[first_non_backtick..];
    let tag_end = after_opening_fence.find('\n')?;
    let tag = &after_opening_fence[..tag_end];
    let after_tag = &after_opening_fence[tag_end + 1..];
    let closing_fence = format!("\n{fence}\n");
    let code = after_tag.strip_suffix(&closing_fence)?;
    Some((tag, code))
}

/// Walks `code` exactly once: for each line it validates and strips the
/// `NNN\t` prefix, then pushes the line's content into the accumulating
/// code buffer (with `\n` between lines, no trailing newline). Verifies that
/// the line numbers form a contiguous, increasing sequence.
fn parse_cat_numbered_code(code: &str) -> Option<ParsedCatNumberedCode> {
    if code.is_empty() {
        return None;
    }

    let mut output = String::with_capacity(code.len());
    let mut first_number = None;
    let mut expected_number = None;
    let mut line_count: usize = 0;
    for raw_line in code.split_inclusive('\n') {
        let line = strip_line_ending(raw_line);
        let (number, text) = parse_cat_numbered_line(line)?;
        if let Some(expected) = expected_number {
            if number != expected {
                return None;
            }
        } else {
            first_number = Some(number);
        }
        expected_number = number.checked_add(1);
        if line_count > 0 {
            output.push('\n');
        }
        output.push_str(text);
        line_count += 1;
    }

    Some(ParsedCatNumberedCode {
        code: output,
        first_number: first_number?,
        line_count,
    })
}

fn strip_line_ending(line: &str) -> &str {
    let without_lf = line.strip_suffix('\n').unwrap_or(line);
    without_lf.strip_suffix('\r').unwrap_or(without_lf)
}

fn parse_cat_numbered_line(line: &str) -> Option<(u32, &str)> {
    let (prefix, text) = line.split_once('\t')?;
    let number = prefix.trim();
    if number.is_empty()
        || !prefix
            .chars()
            .all(|character| character == ' ' || character.is_ascii_digit())
    {
        return None;
    }

    Some((number.parse().ok()?, text))
}

/// Colors what's worth scanning in plain tool output: paths stand out and `[tag]`s recede.
/// Only unambiguous tokens get a color, since a wrong signal is worse than none.
fn tool_output_highlights(
    text: &str,
    path_color: Hsla,
    tag_color: Hsla,
) -> Vec<(std::ops::Range<usize>, gpui::HighlightStyle)> {
    let mut start = 0;
    text.split_inclusive(char::is_whitespace)
        .filter_map(|piece| {
            let token = piece.trim_end();
            let range = start..start + token.len();
            start += piece.len();
            let is_tag = token.starts_with('[') && token.ends_with(']');
            let is_path = token.chars().any(char::is_alphabetic)
                && (token.contains('\\') || (token.contains('/') && token.contains('.')));
            let color = if is_tag {
                tag_color
            } else if is_path {
                path_color
            } else {
                return None;
            };
            Some((
                range,
                gpui::HighlightStyle {
                    color: Some(color),
                    ..Default::default()
                },
            ))
        })
        .collect()
}

/// A tool card section's title: a quiet label, led by a status dot when the section has a state.
fn tool_io_section_header(label: impl Into<SharedString>, dot: Option<Hsla>) -> Div {
    h_flex()
        .gap_1p5()
        .when_some(dot, |this, color| {
            this.child(div().flex_none().size_1p5().rounded_full().bg(color))
        })
        .child(
            Label::new(label)
                .size(LabelSize::Small)
                .weight(gpui::FontWeight::MEDIUM)
                .color(Color::Muted),
        )
}

/// Caps tool output at the embedded terminal's height. A `RenderOnce` because the scrollbar needs
/// the `&mut Window` that the tool call renderers don't have.
#[derive(IntoElement)]
struct ToolOutputScroll {
    id: ElementId,
    scroll_handle: ScrollHandle,
    output: AnyElement,
}

impl RenderOnce for ToolOutputScroll {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let scroll_handle = self.scroll_handle;
        div()
            .w_full()
            // With a compositor the inner container is a composited scroller, which leaves the
            // list the wheel it can't take by itself; a listener here would keep the wheel on
            // the main thread.
            .when(!window.has_compositor(), |this| {
                let last_offset = Rc::new(Cell::new(scroll_handle.offset()));
                let scroll_handle = scroll_handle.clone();
                this.on_scroll(move |_, _, cx| {
                    // The inner container has already applied this event. If it didn't
                    // move, it sits at its edge and the wheel belongs to the thread list.
                    let offset = scroll_handle.offset();
                    if last_offset.replace(offset) != offset {
                        cx.stop_propagation();
                    }
                })
            })
            .child(
                div()
                    .id(self.id)
                    .w_full()
                    .max_h(terminal_view::TerminalView::max_embedded_height(window))
                    .overflow_y_scroll()
                    .track_scroll(&scroll_handle)
                    .child(self.output),
            )
            .vertical_scrollbar_for(&scroll_handle, window, cx)
    }
}

#[derive(IntoElement)]
struct CatNumberedCodeBlock {
    markdown: Entity<Markdown>,
    parsed: ParsedCatNumberedCode,
    markdown_style: MarkdownStyle,
    copy_button_id: String,
}

impl RenderOnce for CatNumberedCodeBlock {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        self.markdown
            .update(cx, |markdown, cx| markdown.ensure_parsed(cx));
        let language = self.markdown.read(cx).first_code_block_language();
        render_cat_numbered_code_block(
            self.parsed,
            language,
            self.markdown_style,
            self.copy_button_id,
            cx,
        )
    }
}

fn render_cat_numbered_code_block(
    parsed: ParsedCatNumberedCode,
    language: Option<Arc<Language>>,
    markdown_style: MarkdownStyle,
    copy_button_id: String,
    cx: &App,
) -> AnyElement {
    use std::fmt::Write as _;

    let ParsedCatNumberedCode {
        code,
        first_number,
        line_count,
    } = parsed;

    // Line numbers are contiguous (verified during parsing), so the largest
    // line number is `first_number + line_count - 1`. Sizing the gutter to
    // that number's digit count means every rendered line contributes exactly
    // `gutter_width` bytes to the gutter, plus a newline between adjacent
    // lines.
    let last_number = first_number
        .saturating_add(u32::try_from(line_count.saturating_sub(1)).unwrap_or(u32::MAX));
    let gutter_width = last_number.to_string().len().max(1);
    let gutter_capacity = line_count * gutter_width + line_count.saturating_sub(1);

    let mut gutter = String::with_capacity(gutter_capacity);
    for i in 0..line_count {
        if i > 0 {
            gutter.push('\n');
        }
        let line_number = first_number.saturating_add(u32::try_from(i).unwrap_or(u32::MAX));
        // Writes to a `String` are infallible, so the `Result` can be ignored.
        let _ = write!(&mut gutter, "{line_number:>gutter_width$}");
    }

    let mut code_text_style = markdown_style.base_text_style.clone();
    code_text_style.refine(&markdown_style.code_block.text);

    let mut gutter_text_style = code_text_style.clone();
    gutter_text_style.color = cx.theme().colors().text_muted;

    let gutter_len = gutter.len();
    let gutter = StyledText::new(gutter).with_runs(vec![gutter_text_style.to_run(gutter_len)]);

    // Share `code` between syntax highlighting, the rendered `StyledText`, and
    // the copy button via a single `SharedString` (cheap `Arc` clones) instead
    // of cloning the underlying `String`.
    let code: SharedString = code.into();
    let code_runs = highlight_code_runs(&code, language.as_ref(), code_text_style, &markdown_style);
    let code_text = StyledText::new(code.clone()).with_runs(code_runs);

    let code_block_id = format!("read-file-code-block-{copy_button_id}");
    let code_scroll_id = format!("read-file-code-scroll-{copy_button_id}");
    let mut container = div()
        .id(code_block_id)
        .group("read-file-code-block")
        .relative()
        .w_full()
        .whitespace_nowrap();
    container.style().refine(&markdown_style.code_block);

    // `overflow_x_scroll` only actually scrolls when the container is laid out
    // as a flex container: in GPUI the default `Display` is `Block`, and a
    // block-level child fills its parent's content width instead of overflowing
    // it, so there is nothing for the scroll viewport to scroll. Using `flex()`
    // on the scroll wrapper plus `flex_none()` on the inner item lets the inner
    // item take its natural width (the unwrapped code), which is what overflows.
    // `restrict_scroll_to_axis` then keeps vertical wheel events flowing through
    // to the outer thread scroller. This mirrors the standard markdown
    // code-block path in `crates/markdown/src/markdown.rs`.
    let code_scroll = div()
        .id(code_scroll_id)
        .flex()
        .flex_1()
        .min_w_0()
        .overflow_x_scroll()
        .restrict_scroll_to_axis()
        .child(div().flex_none().child(code_text));

    container
        .child(
            h_flex()
                .items_start()
                .min_w_0()
                .w_full()
                .child(div().flex_none().pr_3().child(gutter))
                .child(code_scroll),
        )
        .child(
            h_flex()
                .w_4()
                .absolute()
                .top_0()
                .right_0()
                .justify_end()
                .visible_on_hover("read-file-code-block")
                .child(CopyButton::new(copy_button_id, code).tooltip_label("复制代码")),
        )
        .into_any_element()
}

fn highlight_code_runs(
    code: &str,
    language: Option<&Arc<Language>>,
    code_text_style: TextStyle,
    markdown_style: &MarkdownStyle,
) -> Vec<TextRun> {
    if code.is_empty() {
        return Vec::new();
    }

    let Some(language) = language else {
        return vec![code_text_style.to_run(code.len())];
    };

    let mut runs = Vec::new();
    let mut offset = 0;
    for (range, highlight_id) in language.highlight_text(code, 0..code.len()) {
        if range.start > offset {
            runs.push(code_text_style.to_run(range.start - offset));
        }

        let mut run_style = code_text_style.clone();
        if let Some(highlight) = markdown_style.syntax.get(highlight_id).cloned() {
            run_style = run_style.highlight(highlight);
        }
        runs.push(run_style.to_run(range.len()));
        offset = range.end;
    }

    if offset < code.len() {
        runs.push(code_text_style.to_run(code.len() - offset));
    }

    runs
}

#[cfg(test)]
mod numbered_code_block_tests {
    use super::*;

    #[test]
    fn parses_cat_numbered_markdown_code_block() {
        let parsed = parse_cat_numbered_markdown_code_block(
            "```rs zed/crates/example.rs\n     2\tfn main() {\n     3\t    println!(\"hi\");\n     4\t}\n```\n",
        )
        .expect("cat-numbered block should parse");

        assert_eq!(parsed.line_count, 3);
        assert_eq!(parsed.first_number, 2);
        assert_eq!(parsed.code, "fn main() {\n    println!(\"hi\");\n}");
    }

    #[test]
    fn parses_cat_numbered_code_with_crlf_line_endings() {
        let parsed = parse_cat_numbered_code("     1\tline one\r\n     2\tline two\r\n")
            .expect("crlf-terminated cat-numbered code should parse");

        assert_eq!(parsed.line_count, 2);
        assert_eq!(parsed.first_number, 1);
        assert_eq!(parsed.code, "line one\nline two");
    }

    #[test]
    fn rejects_non_cat_numbered_code_block() {
        assert!(parse_cat_numbered_markdown_code_block("```rs\nfn main() {}\n```\n").is_none());
    }

    #[test]
    fn rejects_non_contiguous_cat_numbers() {
        assert!(
            parse_cat_numbered_markdown_code_block(
                "```rs\n     2\tlet a = 1;\n     4\tlet b = 2;\n```\n"
            )
            .is_none()
        );
    }

    #[gpui::test]
    fn numbered_output_starts_parsing_when_rendered(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);

        let languages = Arc::new(language::LanguageRegistry::test(
            cx.background_executor.clone(),
        ));
        languages.add(language::rust_lang());
        let source = "```rust\n     1\tfn main() {}\n```\n";
        let markdown = cx.new(|cx| {
            Markdown::new_with_options(
                SharedString::from(source),
                Some(languages),
                None,
                markdown::MarkdownOptions {
                    defer_parsing: true,
                    ..markdown::MarkdownOptions::default()
                },
                cx,
            )
        });
        let cx = cx.add_empty_window();
        markdown.read_with(cx, |markdown, _| {
            assert!(markdown.first_code_block_language().is_none());
            assert!(!markdown.has_pending_render());
        });
        let view = cx.new(|_| NumberedOutputView(markdown.clone()));
        cx.draw(
            gpui::point(px(0.0), px(0.0)),
            gpui::size(px(600.0), px(600.0)),
            |_, _| view.into_any_element(),
        );
        cx.run_until_parked();

        markdown.read_with(cx, |markdown, _| {
            assert_eq!(
                markdown
                    .first_code_block_language()
                    .map(|language| language.name()),
                Some(language::LanguageName::from("Rust")),
            );
            assert!(!markdown.has_pending_render());
        });
    }

    struct NumberedOutputView(Entity<Markdown>);

    impl Render for NumberedOutputView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            CatNumberedCodeBlock {
                parsed: ParsedCatNumberedCode {
                    code: String::from("fn main() {}"),
                    first_number: 1,
                    line_count: 1,
                },
                markdown: self.0.clone(),
                markdown_style: MarkdownStyle::default(),
                copy_button_id: String::from("read-file-output-test"),
            }
        }
    }
}

/// Tracks the user's permission dropdown selection state for a specific request.
///
/// Default (no entry in the map) means the last dropdown choice is selected,
/// which is typically "仅此一次".
#[derive(Clone)]
pub(crate) enum PermissionSelection {
    /// A specific choice from the dropdown (e.g., "始终允许终端", "仅此一次").
    /// The index corresponds to the position in the `choices` list from `PermissionOptions`.
    Choice(usize),
    /// "选择选项…" mode where individual command patterns can be toggled.
    /// Contains the indices of checked patterns in the `patterns` list.
    /// Only the clicked pattern starts checked; additional patterns must be selected explicitly.
    SelectedPatterns(Vec<usize>),
}

impl PermissionSelection {
    /// Returns the choice index if a specific dropdown choice is selected,
    /// or `None` if in per-command pattern mode.
    pub(crate) fn choice_index(&self) -> Option<usize> {
        match self {
            Self::Choice(index) => Some(*index),
            Self::SelectedPatterns(_) => None,
        }
    }

    fn is_pattern_checked(&self, index: usize) -> bool {
        match self {
            Self::SelectedPatterns(checked) => checked.contains(&index),
            _ => false,
        }
    }

    pub(super) fn has_any_checked_patterns(&self) -> bool {
        match self {
            Self::SelectedPatterns(checked) => !checked.is_empty(),
            _ => false,
        }
    }

    pub(super) fn toggle_pattern(&mut self, index: usize) {
        if let Self::SelectedPatterns(checked) = self {
            if let Some(pos) = checked.iter().position(|&i| i == index) {
                checked.swap_remove(pos);
            } else {
                checked.push(index);
            }
        }
    }
}

struct EntryMarkdownState {
    entry_index: Rc<Cell<usize>>,
    tool_layout: Option<ToolLayout>,
    layout: Vec<(bool, usize)>,
    presentation: (bool, bool),
    subscriptions: HashMap<gpui::EntityId, Subscription>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ComposerSendAction {
    Pending,
    Protected,
    Empty,
    Stop,
    Queue,
    Send,
}

impl ComposerSendAction {
    fn for_input(status: ThreadStatus, empty: bool, protected: bool, pending: bool) -> Self {
        if pending {
            return Self::Pending;
        }
        if empty && matches!(status, ThreadStatus::Generating | ThreadStatus::Unconfirmed) {
            return Self::Stop;
        }
        match (status, empty, protected) {
            (_, _, true) => Self::Protected,
            (_, true, _) => Self::Empty,
            (ThreadStatus::Generating, false, _) => Self::Queue,
            _ => Self::Send,
        }
    }
}

struct QuotaWatch {
    owner: WeakEntity<ThreadView>,
    pending_turn: bool,
    timer: Option<Task<()>>,
    _subscriptions: [Subscription; 3],
}

impl QuotaWatch {
    fn new(
        owner: WeakEntity<ThreadView>,
        thread: &Entity<AcpThread>,
        source: &QuotaSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let activation = cx.observe_window_activation(window, Self::reschedule);
        let quota = match source {
            QuotaSource::Antigravity(_) => {
                let catalog = AntigravityModelCatalog::global(cx);
                cx.observe_in(&catalog, window, |this, catalog, window, cx| {
                    this.quota_changed(catalog.read(cx).is_refreshing_quota(), window, cx);
                })
            }
            QuotaSource::ChatGpt(quota) => {
                cx.observe_in(quota, window, |this, quota, window, cx| {
                    this.quota_changed(quota.read(cx).is_refreshing(), window, cx);
                })
            }
        };
        let activity = cx.subscribe_in(thread, window, |this, thread, event, window, cx| {
            match event {
                AcpThreadEvent::Stopped {
                    activity_generation,
                    stop_reason,
                    ..
                } => {
                    if !is_current_turn_stop(thread.read(cx), *activity_generation) {
                        return;
                    }
                    if *stop_reason == Some(acp_v2::StopReason::EndTurn) {
                        this.pending_turn = true;
                    }
                }
                AcpThreadEvent::StatusChanged | AcpThreadEvent::ActivityConfirmedIdle => {}
                _ => return,
            }
            this.reschedule(window, cx);
        });
        cx.defer_in(window, Self::reschedule);
        Self {
            owner,
            pending_turn: false,
            timer: None,
            _subscriptions: [activation, quota, activity],
        }
    }

    fn quota_changed(&mut self, refreshing: bool, window: &mut Window, cx: &mut Context<Self>) {
        if refreshing {
            self.pending_turn = false;
        }
        cx.notify();
        self.reschedule(window, cx);
    }

    fn reschedule(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.timer = None;
        let Some(owner) = self
            .owner
            .upgrade()
            .filter(|owner| owner.read(cx).quota_visible(window, cx))
        else {
            self.pending_turn = false;
            return;
        };
        if !matches!(owner.read(cx).thread.read(cx).status(), ThreadStatus::Idle) {
            // The next idle event will recheck the deadline, including any queued turn.
            return;
        }
        let Some(source) = owner.read(cx).active_quota_source(cx) else {
            return;
        };
        if !source.can_refresh(owner.read(cx), cx) {
            return;
        }
        let reason = if self.pending_turn {
            QuotaRefresh::TurnCompleted
        } else {
            QuotaRefresh::Visible
        };
        let Some(delay) = source.refresh_delay(reason, cx) else {
            return;
        };
        if delay.is_zero() {
            self.pending_turn = false;
            owner.update(cx, |thread, cx| source.refresh(thread, reason, cx));
        } else {
            self.timer = Some(cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(delay).await;
                this.update_in(cx, Self::reschedule).log_err();
            }));
        }
    }
}

pub struct ThreadView {
    pub(crate) root_thread_id: ThreadId,
    pub session_id: acp_v2::SessionId,
    pub parent_session_id: Option<acp_v2::SessionId>,
    pub thread: Entity<AcpThread>,
    pub(crate) conversation: Entity<super::Conversation>,
    pub server_view: WeakEntity<ConversationView>,
    pub agent_icon: IconName,
    pub agent_icon_from_external_svg: Option<SharedString>,
    pub agent_id: AgentId,
    pub agent_display_name: SharedString,
    pub focus_handle: FocusHandle,
    pub workspace: WeakEntity<Workspace>,
    pub entry_view_state: Entity<EntryViewState>,
    pub title_editor: Entity<Editor>,
    title_editor_sync_version: Option<(gpui::EntityId, clock::Global)>,
    title_edited: bool,
    pub config_options_view: Option<Entity<ConfigOptionsView>>,
    pub mode_selector: Option<Entity<ModeSelector>>,
    pub model_selector: Option<Entity<ModelSelectorPopover>>,
    pub profile_selector: Option<Entity<ProfileSelector>>,
    pub permission_dropdown_handle: PopoverMenuHandle<ContextMenu>,
    pub thread_retry_status: Option<RetryStatus>,
    pub(super) thread_error: Option<ThreadError>,
    pub thread_error_markdown: Option<Entity<Markdown>>,
    pub token_limit_callout_dismissed: bool,
    pub list_state: EntryListState,
    entry_markdowns: HashMap<usize, EntryMarkdownState>,
    // Keep empty turns too: each nonzero key is one past a pinnable prompt.
    turn_layouts: BTreeMap<usize, TurnLayout>,
    first_user_message: Option<usize>,
    permission_tool_entries: BTreeSet<usize>,
    running_terminal_entries: BTreeSet<usize>,
    pub session_capabilities: SharedSessionCapabilities,
    pub expanded_tool_call_raw_inputs: HashSet<acp_v2::ToolCallId>,
    /// The previews of collapsed terminal results, by the Markdown they stream into.
    terminal_output_previews: RefCell<HashMap<gpui::EntityId, TerminalOutputPreview>>,
    pub edits_expanded: bool,
    pub plan_expanded: bool,
    pub goal_expanded: bool,
    pub queue_expanded: bool,
    pub editor_expanded: bool,
    /// Open context usage panel contents; `None` when the panel is closed.
    context_usage: Option<(agent::ContextBreakdown, Option<f64>)>,
    context_usage_transition: ui::PopoverTransition<(agent::ContextBreakdown, Option<f64>)>,
    quota_panel: PopoverMenuHandle<QuotaPanel>,
    /// Open MCP servers panel; `None` when the panel is closed.
    mcp_servers_panel: Option<(Entity<McpServersPanel>, Subscription)>,
    mcp_servers_panel_transition: ui::PopoverTransition<Entity<McpServersPanel>>,
    composer_bounds: Rc<Cell<Option<gpui::Bounds<Pixels>>>>,
    team_panel: PopoverMenuHandle<TeamPanel>,
    team_project_menu: PopoverMenuHandle<ContextMenu>,
    pub(crate) team_project_target: TeamProjectTarget,
    pub(crate) team_draft_root: Option<PathBuf>,
    pub(crate) team_capabilities: collaboration_view::Capabilities,
    pub(crate) team_retry: Option<(SubmissionId, collaboration_view::Retry)>,
    pub editing_message: Option<usize>,
    /// The edit was started on the pinned prompt, so it is edited there rather than in its row.
    edit_in_sticky: bool,
    /// Tracks the card of the message being edited, so its selector popovers keep it open.
    editing_card_focus: FocusHandle,
    pub message_queue: MessageQueue,
    pub turn_fields: TurnFields,
    turn_durations: RefCell<HashMap<String, Option<Duration>>>,
    /// The tool input palette merged into the theme it was built from.
    tool_input_syntax: RefCell<Option<(Arc<theme::Theme>, Arc<theme::SyntaxTheme>)>>,
    pub discarded_partial_edits: HashSet<acp_v2::ToolCallId>,
    pub is_loading_contents: bool,
    is_rewinding_message: bool,
    pub(crate) is_sending_team_update: bool,
    pub(super) is_local_draft: bool,
    _draft_session_start: Option<Task<()>>,
    pub(crate) pending_plan_build: Option<PathBuf>,
    pub new_server_version_available: Option<SharedString>,
    pub resumed_without_history: bool,
    elicitation_form_states: HashMap<ElicitationEntryId, ElicitationFormState>,
    pub _cancel_task: Option<Task<()>>,
    is_stopping_generation: bool,
    _save_task: Option<Task<()>>,
    _draft_resolve_task: Option<Task<()>>,
    pub hovered_edited_file_buttons: Option<usize>,
    /// Recently added entries driving their enter animation: when each arrived, how far its
    /// animation has got, and its natural height as last laid out.
    entry_enter_times: Vec<(usize, Instant, Cell<EntryEnter>, Rc<Cell<Pixels>>)>,
    /// Currently hovered rows, prompt cards and disclosure headers; drives spring-animated reveals
    /// that GPUI's instant `.hover()` styles can't provide.
    hovered: HashSet<SharedString>,
    /// Closing content remains mounted until its animation reaches the closed endpoint.
    collapse_states: RefCell<HashMap<SharedString, Rc<Cell<CollapseState>>>>,
    /// Each step group's fold, by the group's start.
    step_group_folds: RefCell<HashMap<StepPos, Fold>>,
    /// Each turn's fold of its process, by the turn's first entry.
    turn_folds: RefCell<HashMap<usize, TurnFold>>,
    pub current_submission: Option<SubmissionId>,
    revealed_unsettled_submissions: HashSet<SubmissionId>,
    submission_reveal_tasks: HashMap<SubmissionId, Task<()>>,
    pub _subscriptions: Vec<Subscription>,
    pub message_editor: Entity<MessageEditor>,
    pub project: WeakEntity<Project>,
    /// Cache + worktree snapshot for resolving paths in markdown code spans.
    /// Cloned from the parent `ConversationView` so the cache is shared and the
    /// snapshot stays in sync via the parent's project-event subscription.
    pub(crate) code_span_resolver: AgentCodeSpanResolver,
    pub show_external_source_prompt_warning: bool,
    /// Set until the end of a prompt pre-filled by an external link has been on
    /// screen.
    /// Sending is blocked meanwhile so content can't hide below the visible
    /// area.
    pub external_source_prompt_needs_review: bool,
    /// Watches the message editor's scroll position, only while
    /// [`Self::external_source_prompt_needs_review`] is set to `true`.
    pub(crate) _external_source_prompt_scroll_subscription: Option<Subscription>,
    pub multi_root_callout_dismissed: bool,
    pub generating_indicator_in_list: bool,
    tail_activity: Entity<TailActivityView>,
    pub skill_loading_issues: Vec<SkillLoadingIssue>,
    /// Issues the user has explicitly dismissed. Each entry is matched against
    /// emitted issues by full equality; when an issue no longer appears in the
    /// latest replacement list (because the underlying file was fixed/removed), it's
    /// dropped from this set so a future regression of the same kind would
    /// re-show.
    dismissed_skill_loading_issues: HashSet<SkillLoadingIssue>,
    pub(crate) thread_search_bar: Option<Entity<super::thread_search_bar::ThreadSearchBar>>,
    pub(crate) thread_search_visible: bool,
}
impl Focusable for ThreadView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ThreadView {
    pub(crate) fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        if self.parent_session_id.is_some() {
            self.focus_handle.clone()
        } else {
            self.active_editor(cx).focus_handle(cx)
        }
    }
}

#[derive(Default)]
pub struct TurnFields {
    pub _turn_timer_task: Option<Task<()>>,
    pub last_turn_duration: Option<Duration>,
    pub turn_generation: usize,
    pub turn_started_at: Option<Instant>,
    pub reported_activity_generation: Option<u64>,
}

enum QueuedMessageDispatchSource {
    Automatic,
    Manual,
}

enum ThreadControlsPosition {
    /// Below a finalized assistant message.
    TurnEnd {
        user_message_index: Option<usize>,
        is_thread_bottom: bool,
    },
    /// Below the last entry when it isn't an assistant message.
    ThreadBottom,
}

/// How a tool call is rendered relative to its surroundings.
///
/// `Standalone` draws its own border/margin/location header. `Embedded` is
/// hosted by a container that provides its own framing (e.g. the subagent
/// card). `Floating` is like `Embedded`, but used for the floating
/// awaiting-permission row above the message editor: the tool call's content
/// is height-capped and scrollable so the row can never grow to consume the
/// entire panel and squeeze the conversation list out of view.
#[derive(Copy, Clone, PartialEq, Eq)]
enum ToolCallLayout {
    Standalone,
    Embedded,
    Floating,
}

impl ToolCallLayout {
    /// Stable discriminant used to disambiguate element ids when the same tool
    /// call is rendered in more than one layout at once (e.g. inline in the
    /// list *and* in the floating awaiting-permission row).
    fn id_str(self) -> &'static str {
        match self {
            ToolCallLayout::Standalone => "standalone",
            ToolCallLayout::Embedded => "embedded",
            ToolCallLayout::Floating => "floating",
        }
    }
}

fn full_path_for_empty_project_path(file: &dyn language::File, cx: &App) -> Option<String> {
    if file.path().file_name().is_some() {
        return None;
    }

    let full_path = file.full_path(cx).display().to_string();
    (!full_path.is_empty()).then_some(full_path)
}

fn skill_issue_file_label(path: &std::path::Path) -> String {
    let file_name = path.file_name().and_then(|name| name.to_str());
    let parent_name = path
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str());

    match (parent_name, file_name) {
        (Some(parent_name), Some(file_name)) => format!("{parent_name}/{file_name}"),
        (_, Some(file_name)) => file_name.to_string(),
        _ => path.display().to_string(),
    }
}

pub fn open_markdown_in_workspace(
    title: String,
    markdown: String,
    workspace: Entity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> Task<Result<()>> {
    let markdown_language_task = workspace
        .read(cx)
        .app_state()
        .languages
        .language_for_name("Markdown");
    let project = workspace.read(cx).project().clone();

    window.spawn(cx, async move |cx| {
        let markdown_language = markdown_language_task.await?;

        let buffer = project
            .update(cx, |project, cx| {
                project.create_buffer(Some(markdown_language), false, cx)
            })
            .await?;

        buffer.update(cx, |buffer, cx| {
            buffer.set_text(markdown, cx);
            buffer.set_capability(language::Capability::ReadWrite, cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            let buffer = cx.new(|cx| MultiBuffer::singleton(buffer, cx).with_title(title.clone()));

            workspace.add_item_to_active_pane(
                Box::new(cx.new(|cx| {
                    let mut editor =
                        Editor::for_multibuffer(buffer, Some(project.clone()), window, cx);
                    editor.set_breadcrumb_header(title);
                    editor.disable_mouse_wheel_zoom();
                    editor
                })),
                None,
                true,
                window,
                cx,
            );
        })?;
        anyhow::Ok(())
    })
}

impl ThreadView {
    pub(super) fn snapshot_recovery(&self, cx: &App) -> Option<ThreadRecovery> {
        let thread = self.thread.read(cx);
        if !thread.uses_reported_activity() || !thread.is_observation_closed() {
            return None;
        }
        let editor = self.message_editor.read(cx);
        let draft = if editor.editor().read(cx).read_only(cx) {
            thread
                .draft_prompt()
                .map(<[_]>::to_vec)
                .unwrap_or_else(|| editor.draft_content_blocks_snapshot(cx))
        } else {
            editor.draft_content_blocks_snapshot(cx)
        };
        Some(ThreadRecovery {
            session_id: thread.session_id().clone(),
            work_dirs: thread.work_dirs().cloned(),
            title: thread.title(),
            submissions: thread
                .recoverable_submissions()
                .map(|(_, record)| SavedSubmission {
                    content: record.content.clone(),
                    state: record.state.clone(),
                })
                .collect(),
            draft,
            queued: self
                .message_queue
                .iter()
                .map(|entry| {
                    let editor = entry.editor.read(cx);
                    QueuedMessageRecovery {
                        content: if editor.editor().read(cx).read_only(cx) {
                            entry.content.clone()
                        } else {
                            editor.draft_content_blocks_snapshot(cx)
                        },
                        tracked_buffers: entry.tracked_buffers.clone(),
                    }
                })
                .collect(),
        })
    }

    pub(super) fn restore_recovery(
        &mut self,
        recovery: &ThreadRecovery,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for queued in &recovery.queued {
            self.add_to_queue(
                queued.content.clone(),
                queued.tracked_buffers.clone(),
                window,
                cx,
            );
        }
        self.message_queue.pause();
    }

    pub(crate) fn new(
        root_thread_id: ThreadId,
        thread: Entity<AcpThread>,
        conversation: Entity<super::Conversation>,
        server_view: WeakEntity<ConversationView>,
        focus_handle: FocusHandle,
        agent_icon: IconName,
        agent_icon_from_external_svg: Option<SharedString>,
        agent_id: AgentId,
        agent_display_name: SharedString,
        workspace: WeakEntity<Workspace>,
        entry_view_state: Entity<EntryViewState>,
        config_options_view: Option<Entity<ConfigOptionsView>>,
        mode_selector: Option<Entity<ModeSelector>>,
        model_selector: Option<Entity<ModelSelectorPopover>>,
        profile_selector: Option<Entity<ProfileSelector>>,
        list_state: EntryListState,
        session_capabilities: SharedSessionCapabilities,
        resumed_without_history: bool,
        is_local_draft: bool,
        project: WeakEntity<Project>,
        code_span_resolver: AgentCodeSpanResolver,
        thread_store: Option<Entity<ThreadStore>>,
        initial_content: Option<AgentInitialContent>,
        reused_editor: Option<Entity<MessageEditor>>,
        mut subscriptions: Vec<Subscription>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let session_id = thread.read(cx).session_id().clone();
        let parent_session_id = thread.read(cx).parent_session_id().cloned();

        // Retained rows already track the entities they read. Marking the whole view
        // changed here would also discard rows unrelated to a permission prompt.
        subscriptions.push(cx.observe(&thread, |this, _, cx| {
            this.sync_plan_markdowns(cx);
            collaboration_view::refresh(this, false, cx);
            let view = cx.entity_id();
            cx.notify_presentation_only(view);
        }));
        subscriptions.push(cx.observe(&conversation, |_, _, cx| {
            let view = cx.entity_id();
            cx.notify_presentation_only(view);
        }));
        if let Some(options) = &config_options_view {
            subscriptions.push(cx.observe(options, |_, _, cx| cx.notify()));
        }
        if let Some(server_view) = server_view.upgrade() {
            subscriptions.push(cx.subscribe(&server_view, |this, _, event, cx| {
                if matches!(event, AcpServerViewEvent::ActiveThreadChanged) {
                    this.tail_activity.update(cx, |tail, cx| tail.settle(cx));
                }
            }));
        }
        subscriptions.push(
            cx.subscribe_in(&thread, window, |this, thread, event, window, cx| {
                match event {
                    AcpThreadEvent::EntryUpdated(index)
                    | AcpThreadEvent::StreamingTextQueued(index) => {
                        if matches!(
                            thread.read(cx).entries().get(*index),
                            Some(
                                AgentThreadEntry::ToolCall(_)
                                    | AgentThreadEntry::AssistantMessage(_)
                            )
                        ) {
                            this.tail_activity
                                .update(cx, |tail, cx| tail.schedule_sync(*index, window, cx));
                        }
                        return;
                    }
                    AcpThreadEvent::ToolAuthorizationRequested(_)
                    | AcpThreadEvent::ToolAuthorizationReceived(_) => {
                        this.sync_tool_permissions(cx);
                    }
                    AcpThreadEvent::NewEntry
                    | AcpThreadEvent::EntriesRemoved(_)
                    | AcpThreadEvent::StatusChanged
                    | AcpThreadEvent::ElicitationRequested(_)
                    | AcpThreadEvent::ElicitationResponded(_)
                    | AcpThreadEvent::Stopped { .. }
                    | AcpThreadEvent::Error
                    | AcpThreadEvent::Refusal
                    | AcpThreadEvent::ConnectionLost
                    | AcpThreadEvent::LoadError(_) => {}
                    _ => return,
                }
                this.tail_activity
                    .update(cx, |tail, cx| tail.sync(Some(event), cx));
            }),
        );

        let has_slash_completions = session_capabilities.read().has_slash_completions();
        let placeholder = placeholder_text(agent_display_name.as_ref(), has_slash_completions);

        let mut should_auto_submit = false;
        let mut show_external_source_prompt_warning = false;
        let mut external_source_prompt_needs_review = false;

        let create_editor = |cx: &mut Context<MessageEditor>| {
            let mut editor = MessageEditor::new(
                workspace.clone(),
                project.clone(),
                thread_store,
                session_capabilities.clone(),
                agent_id.clone(),
                &placeholder,
                editor::EditorMode::AutoHeight {
                    min_lines: AgentSettings::get_global(cx).message_editor_min_lines,
                    max_lines: Some(AgentSettings::get_global(cx).set_message_editor_max_lines()),
                },
                window,
                cx,
            );
            let content_blocks = if let Some(content) = initial_content {
                match content {
                    AgentInitialContent::ThreadSummary { session_id, title } => {
                        editor.insert_thread_summary(session_id, title, window, cx);
                        None
                    }
                    AgentInitialContent::ContentBlock {
                        blocks,
                        auto_submit,
                    } => {
                        should_auto_submit = auto_submit;
                        Some(blocks)
                    }
                    AgentInitialContent::FromExternalSource {
                        blocks,
                        needs_review,
                    } => {
                        show_external_source_prompt_warning = true;
                        external_source_prompt_needs_review = needs_review;
                        // SECURITY: Be explicit about not auto submitting
                        // prompt from external source.
                        should_auto_submit = false;
                        Some(blocks)
                    }
                }
            } else {
                thread.read(cx).draft_prompt().map(|draft| draft.to_vec())
            };
            if let Some(blocks) = content_blocks {
                if blocks.iter().all(acp_thread::content::can_convert_to_v1) {
                    editor.set_message(blocks, window, cx);
                } else {
                    should_auto_submit = false;
                    thread.update(cx, |thread, cx| {
                        thread.set_draft_prompt(Some(blocks.clone()), cx);
                    });
                    editor.set_read_only(true, cx);
                    editor.set_source_message(blocks, window, cx);
                }
            }
            editor
        };
        let message_editor = if let Some(editor) = reused_editor {
            editor.update(cx, |editor, cx| {
                editor.set_placeholder_text(&placeholder, window, cx);
            });
            editor
        } else {
            cx.new(create_editor)
        };

        if let Some(project) = project.upgrade() {
            subscriptions.push(collaboration_view::observe_projfs(cx));
            subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() { collaboration_view::refresh(this, true, cx); }
            }));
            subscriptions.push(cx.observe_global::<settings::SettingsStore>(|this, cx| {
                collaboration_view::refresh(this, false, cx);
                let view = cx.entity_id();
                cx.notify_presentation_only(view);
            }));
            if let Some(trust) = project::trusted_worktrees::TrustedWorktrees::try_get_global(cx) {
                subscriptions.push(cx.observe(&trust, |this, _, cx| {
                    collaboration_view::refresh(this, false, cx);
                    cx.notify();
                }));
            }
            subscriptions.push(cx.subscribe(&project, {
                let resolver = code_span_resolver.clone();
                move |this: &mut Self, _project, event: &project::Event, cx| {
                    if matches!(event, project::Event::WorktreeAdded(_) | project::Event::WorktreeRemoved(_)) {
                        collaboration_view::refresh(this, false, cx);
                    }
                    if matches!(
                        event,
                        project::Event::WorktreeAdded(_)
                            | project::Event::WorktreeRemoved(_)
                            | project::Event::WorktreeUpdatedEntries(_, _)
                    ) {
                        resolver.clear_cache();
                        cx.notify();
                    }
                }
            }));
        }

        let (title_editor, title_editor_sync_version) = {
            let metadata = ThreadMetadataStore::try_global(cx)
                .and_then(|store| store.read(cx).entry(root_thread_id).cloned());
            let initial_title = if parent_session_id.is_none() {
                metadata
                    .as_ref()
                    .and_then(|metadata| metadata.title_override.clone())
            } else {
                None
            }
            .or_else(|| thread.read(cx).title())
            .unwrap_or_else(|| DEFAULT_THREAD_TITLE.into());
            let is_root_thread = parent_session_id.is_none();
            let editor = cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_text(initial_title, window, cx);
                // Root thread titles render in the panel tabs, which use the large UI text size.
                if is_root_thread {
                    editor.set_text_style_refinement(gpui::TextStyleRefinement {
                        font_size: Some(TextSize::Large.rems(cx).into()),
                        ..Default::default()
                    });
                }
                editor
            });
            let version = Self::title_editor_version(editor.read(cx), cx);
            subscriptions.push(cx.subscribe_in(&editor, window, Self::handle_title_editor_event));
            (editor, version)
        };

        if parent_session_id.is_none()
            && let Some(store) = ThreadMetadataStore::try_global(cx)
        {
            subscriptions.push(cx.subscribe_in(
                &store,
                window,
                |this,
                 store,
                 event: &crate::thread_metadata_store::ThreadTitleChanged,
                 window,
                 cx| {
                    if event.thread_id != this.root_thread_id {
                        return;
                    }
                    let Some(metadata) = store.read(cx).entry(event.thread_id) else {
                        return;
                    };
                    let display_title = metadata.display_title();
                    if let Some(title) = &event.stored_title {
                        if metadata.title.as_ref() == Some(title) {
                            this.thread.update(cx, |thread, cx| {
                                thread.update_session_info(
                                    acp_v2::SessionInfoUpdate::new().title(title.to_string()),
                                    cx,
                                );
                            });
                        }
                    } else if let Some(thread) = this.as_native_thread(cx) {
                        thread.update(cx, |thread, cx| thread.cancel_title_generation(cx));
                    }
                    this.sync_title_editor(display_title, window, cx);
                },
            ));
        }

        subscriptions.push(cx.subscribe_in(
            &entry_view_state,
            window,
            Self::handle_entry_view_event,
        ));

        subscriptions.push(cx.subscribe_in(
            &message_editor,
            window,
            Self::handle_message_editor_event,
        ));

        let external_source_prompt_scroll_subscription =
            external_source_prompt_needs_review.then(|| {
                let editor = message_editor.read(cx).editor().clone();

                cx.subscribe(
                    &editor,
                    |this: &mut Self, _editor, event: &EditorEvent, cx| {
                        if matches!(event, EditorEvent::ScrollPositionChanged { .. }) {
                            this.update_external_source_prompt_review(cx);
                        }
                    },
                )
            });

        if let Some(config_options_view) = &config_options_view {
            subscriptions.push(cx.observe(config_options_view, |_, _, cx| cx.notify()));
        }

        // If this thread is backed by a NativeAgent, listen for skill loading
        // issues so we can surface them as banners. The agent emits a single
        // replacement-style event per project refresh, so we overwrite our
        // local list rather than appending — this also clears stale issues
        // once a user resolves them.
        if let Some(native_connection) = thread
            .read(cx)
            .connection()
            .clone()
            .downcast::<agent::NativeAgentConnection>()
        {
            subscriptions.push(cx.subscribe(
                &LanguageModelRegistry::global(cx),
                |_, _, event: &language_model::Event, cx| {
                    if let language_model::Event::ProviderStateChanged(id) = event
                        && *id == CHATGPT_PROVIDER_ID
                    {
                        cx.notify();
                    }
                },
            ));
            let project_id = thread.read(cx).project().entity_id();
            subscriptions.push(cx.subscribe(
                &native_connection.0,
                move |this: &mut Self, _agent, event: &SkillLoadingIssuesUpdated, cx| {
                    if event.project_id != project_id {
                        return;
                    }
                    // Drop dismissals for issues that no longer appear in the emitted
                    // list — the underlying file must have been fixed or removed, so a
                    // future regression should re-show.
                    this.dismissed_skill_loading_issues
                        .retain(|dismissed| event.issues.contains(dismissed));

                    // Show only issues that haven't been dismissed.
                    this.skill_loading_issues = event
                        .issues
                        .iter()
                        .filter(|issue| !this.dismissed_skill_loading_issues.contains(issue))
                        .cloned()
                        .collect();
                    cx.notify();
                },
            ));

            // A "未选择模型" error is stale as soon as the thread has a
            // usable model
            if let Some(native_thread) = native_connection.thread(thread.read(cx).session_id(), cx)
            {
                subscriptions.push(cx.subscribe_in(
                    &native_thread,
                    window,
                    |this: &mut Self, _thread, _event: &agent::ModelChanged, window, cx| {
                        if matches!(this.thread_error, Some(ThreadError::NoModelSelected)) {
                            this.clear_thread_error(cx);
                        }
                        if let Some(model_selector) = &this.model_selector {
                            model_selector.update(cx, |model_selector, cx| {
                                model_selector.refresh_selected_model(window, cx);
                            });
                        }
                    },
                ));
                // The thread-only indicator follows the thread's mark.
                subscriptions.push(cx.observe(&native_thread, |_, _, cx| cx.notify()));
            }
        }

        subscriptions.push(cx.observe(&message_editor, |this, editor, cx| {
            if editor.read(cx).editor().read(cx).read_only(cx) {
                this._draft_resolve_task.take();
                return;
            }
            let is_empty = editor.read(cx).editor().read(cx).is_empty(cx);
            let draft_contents_task = if is_empty {
                None
            } else {
                Some(editor.update(cx, |editor, cx| editor.draft_contents(cx)))
            };
            this._draft_resolve_task = Some(cx.spawn(async move |this, cx| {
                let draft = if let Some(task) = draft_contents_task {
                    let blocks = task.await.ok().filter(|b| !b.is_empty());
                    blocks
                } else {
                    None
                };
                this.update(cx, |this, cx| {
                    if this.message_editor.read(cx).editor().read(cx).read_only(cx) {
                        return;
                    }
                    this.thread.update(cx, |thread, cx| {
                        thread.set_draft_prompt(draft, cx);
                    });
                    this.schedule_save(cx);
                })
                .ok();
            }));
        }));

        let editing_card_focus = cx.focus_handle();
        subscriptions.push(
            cx.on_focus_out(&editing_card_focus, window, |this, _, _window, cx| {
                this.leave_editing_message(cx)
            }),
        );
        let antigravity_catalog = AntigravityModelCatalog::global(cx);
        subscriptions.push(cx.observe(&antigravity_catalog, |_, _, cx| cx.notify()));

        let current_submission = thread.read(cx).latest_submission_id();
        let tail_activity = cx.new(|cx| TailActivityView::new(thread.clone(), cx));
        // Submissions that were already in flight when this view was built have had
        // time to settle, so they are shown without a reveal delay.
        let revealed_unsettled_submissions = thread
            .read(cx)
            .recoverable_submissions()
            .map(|(submission_id, _)| submission_id)
            .collect();
        let mut this = Self {
            root_thread_id,
            session_id,
            parent_session_id,
            focus_handle,
            thread,
            conversation,
            server_view,
            agent_icon,
            agent_icon_from_external_svg,
            agent_id,
            agent_display_name,
            workspace,
            entry_view_state,
            title_editor,
            title_editor_sync_version,
            title_edited: false,
            config_options_view,
            mode_selector,
            model_selector,
            profile_selector,
            list_state,
            entry_markdowns: HashMap::default(),
            turn_layouts: BTreeMap::new(),
            first_user_message: None,
            permission_tool_entries: BTreeSet::new(),
            running_terminal_entries: BTreeSet::new(),
            session_capabilities,
            resumed_without_history,
            _subscriptions: subscriptions,
            permission_dropdown_handle: PopoverMenuHandle::default(),
            thread_retry_status: None,
            thread_error: None,
            thread_error_markdown: None,
            token_limit_callout_dismissed: false,
            expanded_tool_call_raw_inputs: HashSet::default(),
            terminal_output_previews: RefCell::new(HashMap::default()),
            edits_expanded: false,
            plan_expanded: false,
            goal_expanded: false,
            queue_expanded: true,
            editor_expanded: false,
            context_usage: None,
            context_usage_transition: ui::PopoverTransition::default(),
            quota_panel: PopoverMenuHandle::default(),
            mcp_servers_panel: None,
            mcp_servers_panel_transition: ui::PopoverTransition::default(),
            composer_bounds: Rc::default(),
            team_panel: PopoverMenuHandle::default(),
            team_project_menu: PopoverMenuHandle::default(),
            team_project_target: TeamProjectTarget::Draft,
            team_draft_root: None,
            team_capabilities: collaboration_view::Capabilities::default(),
            team_retry: None,
            editing_message: None,
            edit_in_sticky: false,
            editing_card_focus,
            message_queue: MessageQueue::default(),
            turn_fields: TurnFields::default(),
            turn_durations: RefCell::default(),
            tool_input_syntax: RefCell::default(),
            discarded_partial_edits: HashSet::default(),
            is_loading_contents: false,
            is_rewinding_message: false,
            is_sending_team_update: false,
            is_local_draft,
            _draft_session_start: None,
            pending_plan_build: None,
            new_server_version_available: None,
            elicitation_form_states: HashMap::default(),
            _cancel_task: None,
            is_stopping_generation: false,
            _save_task: None,
            _draft_resolve_task: None,
            hovered_edited_file_buttons: None,
            entry_enter_times: Vec::new(),
            hovered: HashSet::default(),
            collapse_states: RefCell::default(),
            step_group_folds: RefCell::default(),
            turn_folds: RefCell::default(),
            current_submission,
            revealed_unsettled_submissions,
            submission_reveal_tasks: HashMap::default(),
            message_editor,
            project,
            code_span_resolver,
            show_external_source_prompt_warning,
            external_source_prompt_needs_review,
            _external_source_prompt_scroll_subscription: external_source_prompt_scroll_subscription,
            multi_root_callout_dismissed: false,
            generating_indicator_in_list: false,
            tail_activity,
            skill_loading_issues: Vec::new(),
            dismissed_skill_loading_issues: HashSet::default(),
            thread_search_bar: None,
            thread_search_visible: false,
        };

        if let Some(selector) = this.model_selector.clone() {
            let direction_view = cx.weak_entity();
            // The composer sits at the bottom only once the conversation has content.
            let options = Self::model_options(
                cx.weak_entity(),
                None,
                Rc::new(move |cx| {
                    direction_view
                        .read_with(cx, |view, cx| !view.has_visible_conversation(cx))
                        .unwrap_or(false)
                }),
            );
            selector.update(cx, |selector, cx| selector.set_model_options(options, cx));
        }

        let entry_count = this.thread.read(cx).entries().len();
        this.sync_plan_markdowns(cx);
        for index in 0..entry_count {
            this.sync_entry_markdowns(index, window, cx);
        }
        this.sync_turn_layouts(cx);
        this.sync_reported_activity(cx);
        this.sync_generating_indicator(cx);
        this.sync_editor_mode(cx);
        this.sync_existing_elicitation_states(window, cx);
        this.list_state.set_item_measurement_readiness({
            let view = cx.weak_entity();
            move |index, cx| {
                view.upgrade()
                    .is_none_or(|view| view.read(cx).entry_measurement_ready(index, cx))
            }
        });
        let thread_view = cx.entity().downgrade();

        this.list_state
            .rows()
            .set_scroll_handler(move |_, window, cx| {
                let thread_view = thread_view.clone();
                // N.B. We must defer because the scroll handler is called while the
                // ListState's RefCell is mutably borrowed. Reading logical_scroll_top()
                // directly would panic from a double borrow.
                window.defer(cx, move |_, cx| {
                    let _ = thread_view.update(cx, |this, cx| {
                        if let Some(thread) = this.as_native_thread(cx) {
                            let scroll_top = this.list_state.logical_scroll_top();
                            thread.update(cx, |thread, _cx| {
                                thread.set_ui_scroll_position(Some(scroll_top));
                            });
                        }
                        this.schedule_save(cx);
                        // Scrolls redraw only the list, but the floating permission card
                        // shows which way its tool call is from the viewport.
                        let session_id = this.thread.read(cx).session_id().clone();
                        if this
                            .conversation
                            .read(cx)
                            .pending_permission_request_for_session(&session_id, cx)
                            .is_some()
                        {
                            let view = cx.entity_id();
                            cx.notify_presentation_only(view);
                        }
                    });
                });
            });

        collaboration_view::restore(&mut this, cx);
        collaboration_view::refresh(&mut this, false, cx);
        if this.team_selected(cx) {
            this.update_message_placeholder(&this.agent_display_name, window, cx);
        }
        if should_auto_submit {
            this.send(window, cx);
        }
        this
    }

    pub(super) fn sync_entry_markdowns(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(entry) = self.thread.read(cx).entries().get(index) else {
            return false;
        };
        let mut layout = Vec::new();
        let mut markdowns = Vec::new();
        let mut has_non_markdown = false;
        let mut presentation = (false, false);
        let is_assistant = matches!(entry, AgentThreadEntry::AssistantMessage(_));
        match entry {
            AgentThreadEntry::AssistantMessage(message) => {
                for chunk in &message.chunks {
                    let (is_thought, content) = match chunk {
                        AssistantMessageChunk::Message { block, .. } => (false, block),
                        AssistantMessageChunk::Thought { block, .. } => (true, block),
                    };
                    layout.push((is_thought, content.blocks().len()));
                    for block in content.blocks() {
                        if let Some(markdown) = block.markdown() {
                            markdowns.push(markdown.clone());
                        } else {
                            has_non_markdown = true;
                        }
                    }
                }
                presentation = (message.indented, message.is_subagent_output);
            }
            AgentThreadEntry::ToolCall(call) => {
                markdowns.push(call.label.clone());
                markdowns.extend(
                    self.entry_view_state
                        .read(cx)
                        .entry(index)
                        .and_then(|entry| entry.raw_input_markdown()),
                );
                markdowns.extend(
                    call.content()
                        .iter()
                        .filter_map(|content| content.markdown().cloned()),
                );
                // Rendered instead of the content blocks it combines.
                markdowns.extend(
                    self.entry_view_state
                        .read(cx)
                        .entry(index)
                        .and_then(|entry| entry.combined_tool_output()),
                );
                let mut running = false;
                for terminal in call.terminals() {
                    let terminal = terminal.read(cx);
                    markdowns.push(terminal.command().clone());
                    running |= terminal.output().is_none();
                }
                if running {
                    self.running_terminal_entries.insert(index);
                } else {
                    self.running_terminal_entries.remove(&index);
                }
            }
            AgentThreadEntry::UserMessage(message) => {
                markdowns.extend(message.content.markdowns().cloned());
            }
            AgentThreadEntry::SessionMessage(message) => {
                markdowns.extend(message.content.markdowns().cloned());
            }
            AgentThreadEntry::ContextCompaction(compaction) => {
                markdowns.extend(compaction.summary.markdowns().cloned());
                markdowns.extend(compaction.error.iter().cloned());
            }
            AgentThreadEntry::Elicitation(_) => {}
        }
        let markdown_ids = markdowns
            .iter()
            .map(Entity::entity_id)
            .collect::<HashSet<_>>();
        let state = self
            .entry_markdowns
            .entry(index)
            .or_insert_with(|| EntryMarkdownState {
                entry_index: Rc::new(Cell::new(index)),
                tool_layout: None,
                layout: Vec::new(),
                presentation,
                subscriptions: HashMap::default(),
            });
        let needs_remeasure = !is_assistant
            || has_non_markdown
            || state.layout != layout
            || state.presentation != presentation
            || state.subscriptions.len() != markdown_ids.len()
            || markdown_ids
                .iter()
                .any(|id| !state.subscriptions.contains_key(id));
        state.layout = layout;
        state.presentation = presentation;
        state.subscriptions.retain(|id, _| {
            let retained = markdown_ids.contains(id);
            if !retained {
                self.terminal_output_previews.get_mut().remove(id);
            }
            retained
        });
        for markdown in markdowns {
            if let collections::hash_map::Entry::Vacant(entry) =
                state.subscriptions.entry(markdown.entity_id())
            {
                let mut revision = markdown.read(cx).render_revision();
                let mut is_blank = markdown.read(cx).source_is_blank();
                let mut parsed_source = markdown.read(cx).parsed_markdown().source().clone();
                let entry_index = state.entry_index.clone();
                let subscription =
                    cx.observe_in(&markdown, window, move |this, markdown, window, cx| {
                        let next_revision = markdown.read(cx).render_revision();
                        let next_is_blank = markdown.read(cx).source_is_blank();
                        if next_revision != revision || next_is_blank != is_blank {
                            let blank_changed = next_is_blank != is_blank;
                            revision = next_revision;
                            is_blank = next_is_blank;
                            let previous_source = std::mem::replace(
                                &mut parsed_source,
                                markdown.read(cx).parsed_markdown().source().clone(),
                            );
                            // Virtual block measurements can change without a new parse.
                            if blank_changed || previous_source != parsed_source {
                                this.sync_entry_rows(entry_index.get(), cx);
                            }
                            let remeasured = !blank_changed
                                && this.remeasure_assistant_markdown(
                                    entry_index.get(),
                                    &markdown,
                                    &previous_source,
                                    cx,
                                );
                            if !remeasured && this.transcript_only(cx) {
                                // Playback has no entry in the server's live session map.
                                let index = entry_index.get();
                                this.list_state.remeasure_items(index..index + 1);
                            } else if !remeasured
                                && let Some(server_view) = this.server_view.upgrade()
                            {
                                server_view.update(cx, |server_view, cx| {
                                    server_view.queue_entry_remeasure(
                                        &this.thread,
                                        entry_index.get(),
                                        window,
                                        cx,
                                    );
                                });
                            }
                        }
                        let view = cx.entity_id();
                        this.list_state.request_redraw(view, cx);
                    });
                let render_parent = cx.weak_entity().into();
                let list_state = self.list_state.rows().clone();
                markdown.update(cx, |markdown, _cx| {
                    markdown.set_render_parent(render_parent, Some(list_state));
                });
                entry.insert(subscription);
            }
        }
        self.sync_entry_rows(index, cx);
        needs_remeasure
    }

    /// Splits a long assistant message into one list row per part, so that a change inside
    /// it, such as the pointer entering one of its code blocks, rebuilds only the row it's in.
    fn sync_entry_rows(&self, entry_ix: usize, cx: &App) {
        self.list_state
            .set_part_starts(entry_ix, self.entry_part_starts(entry_ix, cx));
    }

    /// Where the parts of entry `entry_ix` after the first start: in the Markdown of its
    /// messages, before a paragraph, once the part above holds enough of the source.
    fn entry_part_starts(&self, entry_ix: usize, cx: &App) -> Vec<RowStart> {
        /// About a third of a screen of prose.
        const MIN_PART_LEN: usize = 1024;

        let mut starts = Vec::new();
        let Some(AgentThreadEntry::AssistantMessage(message)) =
            self.thread.read(cx).entries().get(entry_ix)
        else {
            return starts;
        };
        for (chunk, message_chunk) in message.chunks.iter().enumerate() {
            let AssistantMessageChunk::Message { block: content, .. } = message_chunk else {
                continue;
            };
            if !content.visible_content(cx) {
                continue;
            }
            for (block, content_block) in content.blocks().enumerate() {
                if !content_block.visible_content(cx) {
                    continue;
                }
                let Some(markdown) = content_block.markdown() else {
                    continue;
                };
                starts.extend(
                    markdown
                        .read(cx)
                        .parsed_markdown()
                        .split_points(MIN_PART_LEN)
                        .into_iter()
                        .map(|source| RowStart {
                            chunk,
                            block,
                            source,
                        }),
                );
            }
        }
        starts
    }

    /// When visibility is unchanged, only the row showing the changed Markdown needs a new
    /// height, unless it shares a moving fold edge with other rows.
    fn remeasure_assistant_markdown(
        &self,
        entry_ix: usize,
        markdown: &Entity<Markdown>,
        previous_source: &str,
        cx: &App,
    ) -> bool {
        let Some(AgentThreadEntry::AssistantMessage(message)) =
            self.thread.read(cx).entries().get(entry_ix)
        else {
            return false;
        };
        let Some(turn) = self.turn_layout_for_entry(entry_ix) else {
            return false;
        };
        let first_group = turn.groups.partition_point(|group| group.end.0 < entry_ix);
        if self
            .turn_folds
            .borrow()
            .get(&turn.range.start)
            .is_some_and(|fold| fold.fold.advancing)
            || turn.groups[first_group..]
                .iter()
                .take_while(|group| group.start.0 <= entry_ix)
                .any(|group| {
                    self.step_group_folds
                        .borrow()
                        .get(&group.start)
                        .is_some_and(|fold| fold.advancing)
                })
        {
            return false;
        }

        let starts = self.list_state.part_starts(entry_ix);
        if starts.is_empty() {
            self.list_state.remeasure_part(entry_ix, 0);
            return true;
        }
        // For split entries, keep the preceding rows and remeasure where the append began.
        if !markdown
            .read(cx)
            .parsed_markdown()
            .source()
            .starts_with(previous_source)
        {
            return false;
        }
        let Some(previous_end) = message
            .chunks
            .iter()
            .enumerate()
            .find_map(|(chunk, message_chunk)| {
                let (AssistantMessageChunk::Message { block: content, .. }
                | AssistantMessageChunk::Thought { block: content, .. }) = message_chunk;
                let block = content.blocks().position(|content_block| {
                    content_block.markdown() == Some(markdown)
                })?;
                Some(RowStart {
                    chunk,
                    block,
                    source: previous_source.len().saturating_sub(1),
                })
            })
        else {
            return false;
        };
        let part = starts.partition_point(|start| *start <= previous_end);
        self.list_state.remeasure_part(entry_ix, part);
        true
    }

    /// The part of entry `entry_ix` holding the target of a Markdown's pending autoscroll
    /// request, which only the row showing it can reveal.
    fn part_with_autoscroll_target(&self, entry_ix: usize, cx: &App) -> Option<usize> {
        let starts = self.list_state.part_starts(entry_ix);
        if starts.is_empty() {
            return None;
        }
        let Some(AgentThreadEntry::AssistantMessage(message)) =
            self.thread.read(cx).entries().get(entry_ix)
        else {
            return None;
        };
        message
            .chunks
            .iter()
            .enumerate()
            .find_map(|(chunk, message_chunk)| {
                let AssistantMessageChunk::Message { block: content, .. } = message_chunk else {
                    return None;
                };
                content
                    .blocks()
                    .enumerate()
                    .find_map(|(block, content_block)| {
                        let source = content_block.markdown()?.read(cx).autoscroll_target()?;
                        Some(RowStart {
                            chunk,
                            block,
                            source,
                        })
                    })
            })
            .map(|target| starts.iter().take_while(|start| **start <= target).count())
    }

    /// Drops the folds of turns with removed entries. Folds are keyed by entry index, so the turns
    /// that come to reuse those indices would otherwise start from them, animating where nothing
    /// was clicked.
    pub(super) fn remove_turn_folds(&mut self, range: &std::ops::Range<usize>) {
        let collapse_states = self.collapse_states.get_mut();
        self.turn_folds.get_mut().retain(|turn_start, turn_fold| {
            let kept = *turn_start < range.start
                && turn_fold
                    .fold
                    .rows
                    .keys()
                    .all(|(entry_ix, _)| *entry_ix < range.start);
            if !kept {
                for row in turn_fold.fold.rows.keys() {
                    collapse_states.remove(&Self::turn_fold_key(*row));
                }
            }
            kept
        });
    }

    pub(super) fn remove_entry_markdowns(&mut self, range: &std::ops::Range<usize>) {
        self.running_terminal_entries = self
            .running_terminal_entries
            .iter()
            .filter_map(|&index| reindex_after_removal(index, range))
            .collect();
        self.entry_markdowns = std::mem::take(&mut self.entry_markdowns)
            .into_iter()
            .filter_map(|(index, state)| {
                let Some(index) = reindex_after_removal(index, range) else {
                    for id in state.subscriptions.keys() {
                        self.terminal_output_previews.get_mut().remove(id);
                    }
                    return None;
                };
                state.entry_index.set(index);
                Some((index, state))
            })
            .collect();
    }

    /// Schedule a throttled save of the thread state (draft prompt, scroll position, etc.).
    /// Multiple calls within `SERIALIZATION_THROTTLE_TIME` are coalesced into a single save.
    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        self._save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(SERIALIZATION_THROTTLE_TIME)
                .await;
            this.update(cx, |this, cx| {
                if let Some(thread) = this.as_native_thread(cx) {
                    thread.update(cx, |_thread, cx| cx.notify());
                }
            })
            .ok();
        }));
    }

    pub fn handle_message_editor_event(
        &mut self,
        _editor: &Entity<MessageEditor>,
        event: &MessageEditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The three skill-watcher trigger points all live here:
        // - `Focus` fires when the user clicks into the input box.
        // - `SlashAutocompleteOpened` fires when the completion
        //   provider is asked for slash commands.
        // - `Send` fires when the user submits the conversation.
        // All three triggers are idempotent; firing the same one
        // repeatedly is a no-op once a scan or watch is active.
        if matches!(
            event,
            MessageEditorEvent::Focus
                | MessageEditorEvent::SlashAutocompleteOpened
                | MessageEditorEvent::Send
        ) {
            if let Some(connection) = self.as_native_connection(cx) {
                connection.ensure_skills_scan_started(cx);
                if let Some(project) = self.project.upgrade() {
                    connection.refresh_skills_for_project(project, cx);
                }
            }
        }

        match event {
            MessageEditorEvent::Send => self.send(window, cx),
            MessageEditorEvent::SendImmediately => self.interrupt_and_send(window, cx),
            MessageEditorEvent::Cancel => {
                if !self.close_thread_search(window, cx) {
                    self.cancel_generation(cx);
                }
            }
            MessageEditorEvent::Focus => {
                self.leave_editing_message(cx);
            }
            MessageEditorEvent::LostFocus => {}
            MessageEditorEvent::SlashAutocompleteOpened => {}
            MessageEditorEvent::InputAttempted { .. } => {}
            MessageEditorEvent::Edited => {
                if self.team_draft_root.take().is_some() {
                    cx.notify();
                }
            }
        }
    }

    pub(crate) fn as_native_connection(
        &self,
        cx: &App,
    ) -> Option<Rc<agent::NativeAgentConnection>> {
        let acp_thread = self.thread.read(cx);
        acp_thread.connection().clone().downcast()
    }

    pub fn as_native_thread(&self, cx: &App) -> Option<Entity<agent::Thread>> {
        let acp_thread = self.thread.read(cx);
        self.as_native_connection(cx)?
            .thread(acp_thread.session_id(), cx)
    }

    /// Context window / effort options shown next to models in a picker for this thread.
    /// With a `draft`, changes are held there instead of applying to the thread.
    fn model_options(
        view: WeakEntity<Self>,
        draft: Option<Entity<ModelDraft>>,
        opens_down: Rc<dyn Fn(&App) -> bool>,
    ) -> crate::model_selector::ModelOptions {
        let label_view = view.clone();
        let editable_view = view.clone();
        let effort_view = view.clone();
        let label_draft = draft.clone();
        let effort_draft = draft.clone();
        crate::model_selector::ModelOptions {
            label: Rc::new(move |model_id, cx| {
                label_view
                    .read_with(cx, |view, cx| {
                        view.model_options_summary(model_id, label_draft.as_ref(), cx)
                    })
                    .ok()
                    .flatten()
            }),
            can_edit: Rc::new(move |_, cx| {
                editable_view
                    .read_with(cx, |view, cx| view.as_native_thread(cx).is_some())
                    .unwrap_or(false)
            }),
            render: Rc::new(move |model_id, _, cx| {
                view.update(cx, |view, cx| view.render_model_options(model_id, &draft, cx))
                    .ok()
                    .flatten()
            }),
            render_effort: Rc::new(move |model_id, _, cx| {
                effort_view
                    .update(cx, |view, cx| view.render_model_effort(model_id, &effort_draft, cx))
                    .ok()
                    .flatten()
            }),
            opens_down,
        }
    }

    /// The plan tab's picker: same list and options as the composer's, but choices
    /// stay in its draft until Build applies them to this thread.
    pub(crate) fn new_model_selector_popover(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<ModelSelectorPopover>> {
        let selector = self
            .thread
            .read(cx)
            .connection()
            .model_selector(&self.session_id)?;
        let draft = cx.new(|_| ModelDraft::default());
        let selector = Rc::new(DraftModelSelector {
            inner: selector,
            draft: draft.clone(),
            thread_view: cx.weak_entity(),
        });
        let options =
            Self::model_options(cx.weak_entity(), Some(draft.clone()), Rc::new(|_| true));
        let focus_handle = self.focus_handle.clone();
        Some(cx.new(|cx| {
            let mut popover = ModelSelectorPopover::new(
                selector,
                PopoverMenuHandle::default(),
                focus_handle,
                window,
                cx,
            )
            .muted()
            .with_draft(draft, cx);
            popover.set_model_options(options, cx);
            popover
        }))
    }

    /// Resolves the message editor's contents into content blocks. For profiles
    /// that do not enable any tools, directory mentions are expanded to inline
    /// file contents since the agent can't read files on its own.
    fn resolve_message_contents(
        &self,
        message_editor: &Entity<MessageEditor>,
        cx: &mut App,
    ) -> Task<Result<(Vec<acp_v2::ContentBlock>, Vec<Entity<Buffer>>)>> {
        if message_editor.read(cx).editor().read(cx).read_only(cx) {
            return Task::ready(Err(anyhow!(
                "此草稿包含不支持的内容,无法编辑或发送。丢弃草稿以编写新消息。"
            )));
        }
        let expand = self.as_native_thread(cx).is_some_and(|thread| {
            let thread = thread.read(cx);
            AgentSettings::get_global(cx)
                .profiles
                .get(thread.profile())
                .is_some_and(|profile| profile.tools.is_empty())
        });
        message_editor.update(cx, |message_editor, cx| message_editor.contents(expand, cx))
    }

    pub fn current_model_id(&self, cx: &App) -> Option<String> {
        let selector = self.model_selector.as_ref()?;
        let model = selector.read(cx).active_model(cx)?;
        Some(model.id.to_string())
    }

    pub fn current_mode_id(&self, cx: &App) -> Option<Arc<str>> {
        if let Some(thread) = self.as_native_thread(cx) {
            Some(thread.read(cx).profile().0.clone())
        } else if let Some(mode) = self
            .config_options_view
            .as_ref()
            .and_then(|view| {
                let view = view.read(cx);
                view.agent_mode_id(cx).map(Arc::from).or_else(|| {
                    view.current_toolbar_choice(acp_v2::SessionConfigOptionCategory::Mode, cx)
                        .map(|mode| mode.0)
                })
            })
        {
            Some(mode)
        } else {
            let mode_selector = self.mode_selector.as_ref()?;
            Some(mode_selector.read(cx).mode().0)
        }
    }

    fn is_subagent(&self) -> bool {
        self.parent_session_id.is_some()
    }

    pub(super) fn transcript_only(&self, cx: &App) -> bool {
        self.entry_view_state.read(cx).transcript_only
    }

    fn has_visible_conversation(&self, cx: &App) -> bool {
        self.generating_indicator_in_list
            || self.thread.read(cx).entries().iter().any(|entry| {
                !matches!(entry, AgentThreadEntry::UserMessage(message)
                    if message.content.source_blocks().is_empty())
            })
    }

    pub(super) fn can_edit_user_message(&self, index: usize, cx: &App) -> bool {
        let thread = self.thread.read(cx);
        let Some(message) = thread
            .entries()
            .get(index)
            .and_then(|entry| entry.user_message())
        else {
            return false;
        };
        thread.can_edit_user_message(message, cx)
            && !message.content.source_blocks().is_empty()
            && message
                .content
                .source_blocks()
                .iter()
                .all(acp_thread::content::can_convert_to_v1)
    }

    /// Returns the currently active editor, either for a message that is being
    /// edited or the editor for a new message.
    pub(crate) fn active_editor(&self, cx: &App) -> Entity<MessageEditor> {
        if let Some(index) = self.editing_message
            && let Some(editor) = self
                .entry_view_state
                .read(cx)
                .entry(index)
                .and_then(|entry| entry.message_editor())
                .cloned()
        {
            editor
        } else {
            self.message_editor.clone()
        }
    }

    pub fn has_queued_messages(&self) -> bool {
        !self.message_queue.is_empty()
    }

    fn materialize_tool_call_views(
        &mut self,
        entry_ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.entry_view_state.update(cx, |state, cx| {
            state.materialize_entry(entry_ix, &self.thread, window, cx);
        });
        // Materializing can create the tool call's combined output Markdown.
        self.sync_entry_markdowns(entry_ix, window, cx);
    }

    /// Builds the views every restored tool call still defers, for readers that don't wait for
    /// its row to render.
    fn materialize_deferred_tool_calls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let deferred = (0..self.thread.read(cx).entries().len())
            .filter(|ix| self.entry_view_state.read(cx).has_deferred_views(*ix))
            .collect::<Vec<_>>();
        for entry_ix in deferred {
            self.materialize_tool_call_views(entry_ix, window, cx);
        }
    }

    fn toggle_tool_call_expansion(
        &mut self,
        entry_ix: usize,
        tool_call_id: &acp_v2::ToolCallId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.list_state.hold_scroll_position();
        let is_expanded_after = self.entry_view_state.update(cx, |state, _cx| {
            state.toggle_tool_call_expansion(tool_call_id);
            state.is_tool_call_expanded(tool_call_id)
        });
        if is_expanded_after {
            self.materialize_tool_call_views(entry_ix, window, cx);
        } else if !self.thread_search_visible {
            let thread = self.thread.clone();
            self.entry_view_state.update(cx, |state, cx| {
                state.release_finalized_diff_views(entry_ix, &thread, cx);
            });
        }
        self.refresh_thread_search(window, cx);
        // Expanding output changes this row's height, not the contents of the other rows.
        self.list_state.remeasure_items(entry_ix..entry_ix + 1);
        self.list_state.request_redraw(cx.entity_id(), cx);
    }

    // events

    pub fn handle_entry_view_event(
        &mut self,
        _: &Entity<EntryViewState>,
        event: &EntryViewEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &event.view_event {
            ViewEvent::NewDiff(tool_call_id) => {
                if AgentSettings::get_global(cx).expand_edit_card {
                    self.entry_view_state.update(cx, |state, _cx| {
                        state.expand_tool_call(tool_call_id.clone());
                    });
                }
            }
            ViewEvent::DiffChanged | ViewEvent::OutputHighlighted => {
                self.remeasure_diff_preview(event.entry_index, window, cx);
            }
            ViewEvent::NewTerminal(tool_call_id) => {
                if AgentSettings::get_global(cx).expand_terminal_card {
                    self.entry_view_state.update(cx, |state, _cx| {
                        state.expand_tool_call(tool_call_id.clone());
                    });
                }
            }
            ViewEvent::TerminalMovedToBackground(tool_call_id) => {
                self.entry_view_state.update(cx, |state, _cx| {
                    state.collapse_tool_call(tool_call_id);
                });
            }
            ViewEvent::MessageEditorEvent(_editor, MessageEditorEvent::Focus) => {
                let index = event.entry_index;
                if self.editing_message != Some(index) && self.can_edit_user_message(index, cx) {
                    // A prompt focused in its row is edited there.
                    let previous = self.editing_message.replace(index);
                    self.edit_in_sticky = false;
                    self.remeasure_edited_rows(previous.into_iter().chain([index]), cx);
                }
            }
            // Leaving the edit card is handled by `editing_card_focus`, so moving focus
            // into the card's model selectors keeps the edit open.
            ViewEvent::MessageEditorEvent(_editor, MessageEditorEvent::LostFocus) => {}
            ViewEvent::MessageEditorEvent(_editor, MessageEditorEvent::SendImmediately) => {}
            ViewEvent::MessageEditorEvent(editor, MessageEditorEvent::Send) => {
                if self.can_edit_user_message(event.entry_index, cx) {
                    self.regenerate(event.entry_index, editor.clone(), window, cx);
                }
            }
            ViewEvent::MessageEditorEvent(_editor, MessageEditorEvent::Cancel) => {
                self.cancel_editing(&Default::default(), window, cx);
            }
            ViewEvent::MessageEditorEvent(_editor, MessageEditorEvent::SlashAutocompleteOpened) => {
            }
            ViewEvent::MessageEditorEvent(_editor, MessageEditorEvent::Edited) => {}
            ViewEvent::MessageEditorEvent(_editor, MessageEditorEvent::InputAttempted { .. }) => {}
            ViewEvent::OpenDiffLocation {
                path,
                position,
                split,
            } => {
                self.open_diff_location(path, *position, *split, window, cx);
            }
        }
    }

    fn open_diff_location(
        &self,
        path: &str,
        position: Point,
        split: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(project) = self.project.upgrade() else {
            return;
        };
        let Some(project_path) = project.read(cx).find_project_path(path, cx) else {
            if !split {
                self.workspace
                    .update(cx, |workspace, cx| {
                        open_abs_path_at_point(
                            workspace,
                            PathBuf::from(path),
                            Some(Point::new(position.row, 0)),
                            window,
                            cx,
                        );
                    })
                    .log_err();
            }
            return;
        };

        let open_task = self.workspace
            .update(cx, |workspace, cx| {
                if split {
                    workspace.split_path(project_path, window, cx)
                } else {
                    workspace.open_path(project_path, None, true, window, cx)
                }
            })
            .log_err();

        let Some(open_task) = open_task else {
            return;
        };

        window
            .spawn(cx, async move |cx| {
                let item = open_task.await?;
                let Some(editor) = item.downcast::<Editor>() else {
                    return anyhow::Ok(());
                };
                editor.update_in(cx, |editor, window, cx| {
                    if let Some(buffer) = editor.buffer().read(cx).as_singleton() {
                        let point = buffer.read(cx).clip_point(position, text::Bias::Left);
                        editor.go_to_singleton_buffer_point(point, window, cx);
                        editor.request_autoscroll(Autoscroll::center(), cx);
                    }
                })?;
                anyhow::Ok(())
            })
            .detach_and_log_err(cx);
    }

    // turns

    pub fn start_turn(&mut self, cx: &mut Context<Self>) -> usize {
        // A previous response may have settled while the new prompt's contents were loading.
        self.thread_error.take();
        self.initialize_turn(cx)
    }

    fn initialize_turn(&mut self, cx: &mut Context<Self>) -> usize {
        self.tail_activity.update(cx, |tail, cx| tail.reset(cx));
        self.turn_fields.turn_generation += 1;
        let generation = self.turn_fields.turn_generation;
        self.turn_fields.turn_started_at = Some(Instant::now());
        self.turn_fields.last_turn_duration = None;
        self.turn_fields._turn_timer_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let ticked = this.update(cx, |this, cx| this.refresh_running_clocks(cx));
                if ticked.is_err() {
                    break;
                }
            }
        }));
        generation
    }

    /// Redraws the wall-clock text: the turn stopwatch, the retry countdown, running
    /// terminals' elapsed time, and the expanded goal's running time. Notifying the view
    /// would rebuild every retained row of the thread each second, so only the rows
    /// showing a clock are refreshed.
    fn refresh_running_clocks(&mut self, cx: &mut Context<Self>) {
        let goal_clock_shown = self.goal_expanded
            && self.as_native_thread(cx).is_some_and(|native_thread| {
                native_thread
                    .read(cx)
                    .goal()
                    .is_some_and(|goal| self.is_goal_running(goal, cx))
            });
        let entries = self.thread.read(cx).entries();
        let mut rows = Vec::new();
        if self.turn_fields.turn_started_at.is_some() {
            // The live turn header sits above the turn's first step, or in the generating row.
            if let Some((_, turn)) = self.turn_layouts.last_key_value()
                && let Some((entry_ix, _)) = turn.header_at
            {
                rows.push(entry_ix);
            }
            if self.generating_indicator_in_list {
                rows.push(entries.len());
            }
        }
        // A local process can exit without another update to its tool call.
        self.running_terminal_entries.retain(|&index| {
            entries.get(index).is_some_and(|entry| {
                entry
                    .terminals()
                    .any(|terminal| terminal.read(cx).output().is_none())
            })
        });
        rows.extend(self.running_terminal_entries.iter().copied());
        if rows.is_empty() && self.thread_retry_status.is_none() && !goal_clock_shown {
            return;
        }
        for ix in rows {
            self.list_state.refresh_items(ix..ix + 1);
        }
        let view = cx.entity_id();
        if self.thread_retry_status.is_some() || goal_clock_shown {
            cx.notify_presentation_only(view);
        } else {
            self.list_state.request_redraw(view, cx);
        }
    }

    fn turn_duration_key(&self, user_entry: usize, cx: &App) -> Option<String> {
        let thread = self.thread.read(cx);
        let AgentThreadEntry::UserMessage(message) = thread.entries().get(user_entry)? else {
            return None;
        };
        let message_id = if let Some(client_id) = &message.client_id {
            format!("client:{}", client_id.message_id().0)
        } else if let acp_thread::MessageIdentity::Keyed(id) = &message.identity {
            format!("agent:{}", id.0)
        } else {
            return None;
        };
        Some(format!(
            "{}:{}:{}:{}",
            self.root_thread_id.to_key_string(),
            self.session_id.0.len(),
            self.session_id.0,
            message_id
        ))
    }

    fn save_turn_duration(&self, duration: Duration, cx: &mut Context<Self>) {
        let user_entry = self
            .turn_layouts
            .last_key_value()
            .and_then(|(start, _)| start.checked_sub(1));
        let Some(key) = user_entry.and_then(|entry| self.turn_duration_key(entry, cx)) else {
            return;
        };
        if self.turn_durations.borrow().get(&key) == Some(&Some(duration)) {
            return;
        }
        self.turn_durations
            .borrow_mut()
            .insert(key.clone(), Some(duration));
        let Some(value) = serde_json::to_string(&duration).log_err() else {
            return;
        };
        let kvp = KeyValueStore::global(cx);
        cx.background_spawn(
            async move { kvp.scoped("agent_turn_durations").write(key, value).await },
        )
        .detach_and_log_err(cx);
    }

    pub fn stop_turn(&mut self, generation: usize, cx: &mut Context<Self>) {
        if self.turn_fields.turn_generation != generation {
            return;
        }
        self.turn_fields.last_turn_duration = self
            .turn_fields
            .turn_started_at
            .take()
            .map(|started| started.elapsed());
        self.turn_fields._turn_timer_task = None;
        if !self.thread.read(cx).uses_reported_activity()
            && let Some(duration) = self.turn_fields.last_turn_duration
        {
            self.save_turn_duration(duration, cx);
        }
    }

    pub(crate) fn sync_reported_activity(&mut self, cx: &mut Context<Self>) {
        let thread = self.thread.read(cx);
        if !thread.uses_reported_activity() {
            return;
        }
        let activity = thread.foreground_activity();
        let activity_generation = thread.activity_generation();
        let started_at = thread.activity_started_at();
        let duration = thread.activity_duration();
        let shown = |fields: &TurnFields| (fields.turn_started_at, fields.last_turn_duration);
        let previous = shown(&self.turn_fields);

        match activity {
            ForegroundActivity::Unconfirmed => {
                self.turn_fields.reported_activity_generation = None;
            }
            // Unknown activity neither ends the current turn nor starts a new one.
            ForegroundActivity::Unknown => {}
            ForegroundActivity::Running | ForegroundActivity::RequiresAction => {
                if self.turn_fields.reported_activity_generation != Some(activity_generation) {
                    self.initialize_turn(cx);
                    self.turn_fields.turn_started_at = started_at;
                    self.turn_fields.reported_activity_generation = Some(activity_generation);
                }
            }
            ForegroundActivity::Idle => {
                if self.turn_fields.turn_started_at.is_some() {
                    self.stop_turn(self.turn_fields.turn_generation, cx);
                }
                self.turn_fields.reported_activity_generation = Some(activity_generation);
                self.turn_fields.last_turn_duration = duration;
                if let Some(duration) = duration {
                    self.save_turn_duration(duration, cx);
                }
            }
        }
        if shown(&self.turn_fields) == previous {
            return;
        }
        // Only the latest turn's header and the rows around the turn's end depend on these
        // fields; notifying the view would rebuild every retained row.
        let entries = self.thread.read(cx).entries();
        let rows = self
            .turn_layouts
            .last_key_value()
            .and_then(|(_, turn)| turn.header_at)
            .map(|(ix, _)| ix)
            .into_iter()
            .chain(entries.len().checked_sub(1))
            .chain(self.generating_indicator_in_list.then_some(entries.len()))
            .collect::<Vec<_>>();
        for ix in rows {
            self.list_state.remeasure_items(ix..ix + 1);
        }
        let view = cx.entity_id();
        cx.notify_presentation_only(view);
    }

    pub(crate) fn in_flight_prompt(&self, cx: &App) -> Option<Arc<[acp_v2::ContentBlock]>> {
        let record = self.thread.read(cx);
        let record = record.submission(self.current_submission?)?;
        (!matches!(record.state, SubmissionState::Completed)).then(|| record.content.clone())
    }

    fn submission_text_parts<'a>(
        content: &'a [acp_v2::ContentBlock],
        separator: &'a str,
    ) -> impl Iterator<Item = &'a str> {
        let mut previous_text = None;
        content.iter().flat_map(move |block| {
            let is_text = matches!(block, acp_v2::ContentBlock::Text(_));
            let separate = previous_text
                .replace(is_text)
                .is_some_and(|previous| !(previous && is_text));
            let text = match block {
                acp_v2::ContentBlock::Text(text) => text.text.as_str(),
                acp_v2::ContentBlock::ResourceLink(link) => link.name.as_str(),
                acp_v2::ContentBlock::Resource(resource) => match &resource.resource {
                    acp_v2::EmbeddedResourceResource::TextResourceContents(resource) => {
                        resource.uri.as_str()
                    }
                    acp_v2::EmbeddedResourceResource::BlobResourceContents(resource) => {
                        resource.uri.as_str()
                    }
                    _ => "[资源附件]",
                },
                acp_v2::ContentBlock::Image(_) => "[图片附件]",
                acp_v2::ContentBlock::Audio(_) => "[音频附件]",
                _ => "[不支持的附件]",
            };
            separate
                .then_some(separator)
                .into_iter()
                .chain(std::iter::once(text))
        })
    }

    fn restore_submission(
        &mut self,
        submission_id: SubmissionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.message_editor.read(cx).text(cx).is_empty() {
            return;
        }
        let content = self
            .thread
            .read(cx)
            .submission(submission_id)
            .and_then(|record| {
                matches!(
                    record.state,
                    SubmissionState::Failed(_) | SubmissionState::Cancelled
                )
                .then(|| record.content.to_vec())
            });
        if let Some(content) = content {
            if !content.iter().all(acp_thread::content::can_convert_to_v1) {
                self.handle_thread_error(
                    anyhow!("此已保存的提交包含不支持的内容,无法恢复。原始提交已保留。"),
                    cx,
                );
                return;
            }
            self.message_editor.update(cx, |editor, cx| {
                editor.set_message(content, window, cx);
            });
            // The editor is not a lossless ACP round trip. Keep the original until explicit discard.
            cx.notify();
        }
    }

    pub(crate) fn sync_submission_reveal(
        &mut self,
        submission_id: SubmissionId,
        cx: &mut Context<Self>,
    ) {
        let is_unsettled = self
            .thread
            .read(cx)
            .submission(submission_id)
            .is_some_and(|record| {
                matches!(
                    record.state,
                    SubmissionState::Pending | SubmissionState::Accepted { echoed: false, .. }
                )
            });
        if !is_unsettled {
            self.revealed_unsettled_submissions.remove(&submission_id);
            self.submission_reveal_tasks.remove(&submission_id);
            return;
        }
        if self.revealed_unsettled_submissions.contains(&submission_id)
            || self.submission_reveal_tasks.contains_key(&submission_id)
        {
            return;
        }
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(UNSETTLED_SUBMISSION_REVEAL_DELAY)
                .await;
            this.update(cx, |this, cx| {
                this.submission_reveal_tasks.remove(&submission_id);
                this.revealed_unsettled_submissions.insert(submission_id);
                // The recovery controls are outside the list; no transcript row changed.
                let view = cx.entity_id();
                cx.notify_presentation_only(view);
            })
            .log_err();
        });
        self.submission_reveal_tasks.insert(submission_id, task);
    }

    fn render_recoverable_submissions(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let submissions = {
            let thread = self.thread.read(cx);
            if !thread.uses_reported_activity() {
                return None;
            }
            thread
                .recoverable_submissions()
                .filter(|(submission_id, record)| {
                    !matches!(
                        record.state,
                        SubmissionState::Pending | SubmissionState::Accepted { echoed: false, .. }
                    ) || self.revealed_unsettled_submissions.contains(submission_id)
                })
                .map(|(submission_id, record)| {
                    let (status, detail, settled): (SharedString, Option<SharedString>, bool) =
                        match &record.state {
                            SubmissionState::Pending => ("正在发送…".into(), None, false),
                            SubmissionState::Accepted { echoed: false, .. } => (
                                "等待中…".into(),
                                Some("智能体已接受此消息，但尚未显示。".into()),
                                false,
                            ),
                            SubmissionState::Disconnected { receipt: Some(_) } => (
                                "连接已断开".into(),
                                Some("智能体已接受此消息，随后连接断开。".into()),
                                true,
                            ),
                            SubmissionState::Disconnected { receipt: None } => (
                                "连接已断开".into(),
                                Some("智能体可能已经处理了此消息。再次发送可能会重复执行相同任务。".into()),
                                true,
                            ),
                            SubmissionState::Failed(error) => (
                                "发送失败".into(),
                                Some(util::truncate_and_trailoff(error, 500).into()),
                                true,
                            ),
                            SubmissionState::Cancelled => ("已取消".into(), None, true),
                            _ => ("消息".into(), None, false),
                        };
                    let preview: String =
                        Self::submission_text_parts(&record.content, " ")
                            .flat_map(str::chars)
                            .take(201)
                            .map(|character| {
                                if character.is_whitespace() {
                                    ' '
                                } else {
                                    character
                                }
                            })
                            .collect();
                    (
                        submission_id,
                        status,
                        detail,
                        settled,
                        matches!(
                            record.state,
                            SubmissionState::Failed(_) | SubmissionState::Cancelled
                        ),
                        SharedString::from(util::truncate_and_trailoff(&preview, 200)),
                    )
                })
                .collect::<Vec<_>>()
        };
        if submissions.is_empty() {
            return None;
        }
        let rows = submissions
            .into_iter()
            .map(|(submission_id, status, detail, settled, restorable, preview)| {
                let row_id = submission_id.as_u64();
                let status_color = match (settled, restorable) {
                    (false, _) => Color::Muted,
                    (true, true) => Color::Error,
                    (true, false) => Color::Warning,
                };
                h_flex()
                    .id(("recoverable-submission", row_id))
                    .w_full()
                    .px_3()
                    .py_0p5()
                    .gap_2()
                    .child(
                        div()
                            .id(("recoverable-submission-status", row_id))
                            .flex_none()
                            .child(
                                Label::new(status)
                                    .size(LabelSize::Small)
                                    .color(status_color),
                            )
                            .when_some(detail, |this, detail| {
                                this.tooltip(Tooltip::text(detail))
                            }),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            Label::new(preview)
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .single_line()
                                .truncate(),
                        ),
                    )
                    .child(
                        h_flex()
                            .flex_none()
                            .gap_1()
                            .child(
                                div()
                                    .debug_selector(move || format!("copy-submission-{row_id}"))
                                    .child(
                                        Button::new(("copy-submission", row_id), "复制")
                                            .label_size(LabelSize::Small)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(record) =
                                                    this.thread.read(cx).submission(submission_id)
                                                {
                                                    let text = Self::submission_text_parts(
                                                        &record.content,
                                                        "\n",
                                                    )
                                                    .collect::<String>();
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(text),
                                                    );
                                                }
                                            })),
                                    ),
                            )
                            .when(restorable, |this| {
                                this.child(
                                    div()
                                        .debug_selector(move || {
                                            format!("restore-submission-{row_id}")
                                        })
                                        .child(
                                            Button::new(("restore-submission", row_id), "恢复")
                                                .label_size(LabelSize::Small)
                                                .tooltip(Tooltip::text("复制到空白的输入框中。已保存的提交内容会保留,直到被丢弃。"))
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.restore_submission(
                                                            submission_id,
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                )),
                                        ),
                                )
                            })
                            .when(settled, |this| {
                                this.child(
                                    Button::new(("discard-submission", row_id), "丢弃")
                                        .label_size(LabelSize::Small)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.thread.update(cx, |thread, cx| {
                                                thread.forget_submission(submission_id, cx);
                                            });
                                            cx.notify();
                                        })),
                                )
                            }),
                    )
            })
            .collect::<Vec<_>>();
        Some(
            v_flex()
                .id("recoverable-submissions")
                .py_1()
                .border_t_1()
                .border_color(cx.theme().colors().border)
                .max_h(px(120.))
                .overflow_y_scroll()
                .children(rows),
        )
    }

    pub fn handle_token_usage_update(
        &mut self,
        update: OutputTokensUpdate,
        cx: &mut Context<Self>,
    ) {
        match update {
            OutputTokensUpdate::Unchanged => {}
            OutputTokensUpdate::LegacyAdd {
                activity_generation,
                ..
            } => {
                if self.thread.read(cx).activity_generation() != activity_generation {
                    return;
                }
                if self.thread.read(cx).foreground_activity() != ForegroundActivity::Idle {
                    self.sync_reported_activity(cx);
                }
            }
            OutputTokensUpdate::Snapshot {
                activity_generation,
                ..
            } => {
                if self.thread.read(cx).activity_generation() != activity_generation {
                    return;
                }
                self.sync_reported_activity(cx);
            }
        }
    }

    // sending

    fn clear_external_source_prompt_warning(&mut self, cx: &mut Context<Self>) {
        if self.show_external_source_prompt_warning || self.external_source_prompt_needs_review {
            self.show_external_source_prompt_warning = false;
            self.finish_external_source_prompt_review(cx);
        }
    }

    fn finish_external_source_prompt_review(&mut self, cx: &mut Context<Self>) {
        self.external_source_prompt_needs_review = false;
        self._external_source_prompt_scroll_subscription = None;
        cx.notify();
    }

    fn update_external_source_prompt_review(&mut self, cx: &mut Context<Self>) {
        if !self.external_source_prompt_needs_review {
            return;
        }

        let editor = self.message_editor.read(cx).editor().clone();
        if editor.update(cx, |editor, cx| is_end_of_editor_visible(editor, cx)) {
            self.finish_external_source_prompt_review(cx);
        }
    }

    fn can_send_external_source_prompt(&mut self, cx: &mut Context<Self>) -> bool {
        self.update_external_source_prompt_review(cx);

        if !self.external_source_prompt_needs_review {
            return true;
        }

        // Bring back a dismissed warning, since it explains why sending did
        // nothing.
        if !self.show_external_source_prompt_warning {
            self.show_external_source_prompt_warning = true;
            cx.notify();
        }

        false
    }

    pub(crate) fn send_pending(&self) -> bool {
        self.is_loading_contents
            || self.is_rewinding_message
            || self.is_stopping_generation
            || self.is_sending_team_update
    }

    pub(crate) fn mode_switch_blocker(&self, cx: &App) -> Option<&'static str> {
        if collaboration_view::is_active(&self.session_id.0, cx) {
            Some("协作结束后可切换模式")
        } else if self.profile_selector.is_some() && self.send_pending() {
            Some("正在处理当前消息，请稍后再切换模式")
        } else {
            None
        }
    }

    fn composer_send_action(&self, cx: &App) -> ComposerSendAction {
        let editor = self.message_editor.read(cx);
        ComposerSendAction::for_input(
            self.thread.read(cx).status(),
            editor.is_empty(cx),
            editor.editor().read(cx).read_only(cx),
            self.send_pending(),
        )
    }

    fn team_parent(&self, cx: &App) -> anyhow::Result<Entity<agent::Thread>> {
        anyhow::ensure!(self.parent_session_id.is_none(), "请在主会话中使用协作");
        anyhow::ensure!(!self.thread.read(cx).plan_mode(), "请先退出计划模式");
        self.as_native_thread(cx).ok_or_else(|| anyhow!("协作需要已就绪的内置 Agent 会话"))
    }

    pub(crate) fn validate_team_environment(&self, cx: &App) -> anyhow::Result<()> {
        self.team_parent(cx)?.read(cx).validate_collaboration_environment(cx)
    }

    pub(crate) fn validate_team_session(&self, cx: &App) -> anyhow::Result<()> {
        self.team_parent(cx)?.read(cx).validate_collaboration_parent(cx)
    }

    pub(crate) fn should_probe_team(&self, cx: &App) -> bool {
        if self.team_project_menu.is_deployed()
            || self.profile_selector.as_ref().is_some_and(|selector| {
                selector.read(cx).menu_handle().is_deployed()
            })
        {
            self.validate_team_environment(cx).is_ok()
        } else {
            self.validate_team_session(cx).is_ok()
        }
    }

    pub(crate) fn team_selected(&self, cx: &App) -> bool {
        collaboration_view::enabled(self, cx) || collaboration_view::is_active(&self.session_id.0, cx)
    }

    pub(crate) fn team_unavailable_reason(&self, cx: &App) -> Option<String> {
        if let Err(error) = self.validate_team_environment(cx) {
            return Some(error.to_string());
        }
        if self.send_pending()
            || self.pending_plan_build.is_some()
            || self.thread.read(cx).status() != ThreadStatus::Idle
            || self.has_queued_messages()
        {
            return Some("请等主会话空闲后再使用协作".into());
        }
        None
    }

    pub(crate) fn pick_native_mode(
        &mut self,
        mode: NativeMode,
        thread_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mode_switch_blocker(cx).is_some() { return; }
        match mode {
            NativeMode::Team => self.open_team(window, cx),
            NativeMode::Profile(profile) => {
                let Some(thread) = self.as_native_thread(cx) else { return };
                if collaboration_view::enabled(self, cx) {
                    self.disable_team(window, cx);
                }
                thread.pick_profile(profile, thread_only, cx);
                collaboration_view::refresh(self, false, cx);
                cx.notify();
            }
        }
    }

    pub(crate) fn close_team_panel(&self, cx: &mut App) {
        self.team_panel.hide(cx);
        self.team_project_menu.hide(cx);
    }

    pub(crate) fn update_message_placeholder(
        &self,
        agent_name: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        let placeholder = if collaboration_view::is_active(&self.session_id.0, cx) {
            "补充协作需求…".to_owned()
        } else if collaboration_view::analyzing(self, cx) {
            "输入分析问题，按需附上所选资料…".to_owned()
        } else if collaboration_view::enabled(self, cx) {
            "输入协作任务…".to_owned()
        } else {
            placeholder_text(agent_name, self.session_capabilities.read().has_slash_completions())
        };
        self.message_editor.update(cx, |editor, cx| {
            editor.set_placeholder_text(&placeholder, window, cx);
        });
    }

    pub(crate) fn select_team_project(
        &mut self,
        root: PathBuf,
        target: TeamProjectTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(error) = self.apply_team_project(root, target, cx) {
            self.handle_thread_error(error, cx);
            return;
        }
        if target.is_activation() {
            self.update_message_placeholder(&self.agent_display_name, window, cx);
        }
        if target != TeamProjectTarget::Settings {
            self.message_editor.focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }

    fn apply_team_project(
        &mut self,
        root: PathBuf,
        target: TeamProjectTarget,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        if let Some(reason) = self.team_unavailable_reason(cx) {
            anyhow::bail!("{reason}");
        }
        if !target.is_activation() {
            self.validate_team_session(cx)?;
            return collaboration_view::select_project(self, root, target, cx);
        }
        let thread = self.team_parent(cx)?;
        let choice = agent::collaboration::MemberModel::from_parent(thread.read(cx))?;
        self.as_native_connection(cx).ok_or_else(|| anyhow!("主会话已关闭"))?
            .validate_member(&choice, false, cx)?;
        collaboration_view::select_project(self, root, target, cx)?;
        // A profile's preferred model must not replace the model the user chose for Team.
        if thread.read(cx).profile().as_str() != agent_settings::builtin_profiles::WRITE {
            thread.update(cx, |thread, cx| {
                let model = thread.model().cloned();
                thread.set_profile(AgentProfileId(agent_settings::builtin_profiles::WRITE.into()), cx);
                if let Some(model) = model { thread.set_model(model, cx); }
            });
        }
        Ok(())
    }

    pub(crate) fn disable_team(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode_switch_blocker(cx).is_some() {
            return;
        }
        self.close_team_panel(cx);
        collaboration_view::disable(self.root_thread_id, cx);
        self.update_message_placeholder(&self.agent_display_name, window, cx);
        self.message_editor.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn is_team_command(&self, editor: &Entity<MessageEditor>, cx: &App) -> bool {
        self.as_native_connection(cx).is_some()
            && editor.read(cx).text(cx).split_whitespace().next() == Some("/team")
    }

    fn open_team(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if collaboration_view::is_active(&self.session_id.0, cx) {
            if let Err(error) = collaboration_view::show_active(self, window, cx) {
                self.handle_thread_error(error, cx);
            }
            return;
        }
        if let Some(reason) = self.team_unavailable_reason(cx) {
            self.handle_thread_error(anyhow!("{reason}，草稿已保留"), cx);
            collaboration_view::refresh(self, true, cx);
            return;
        }
        if collaboration_view::enabled(self, cx) && self.validate_team_session(cx).is_ok() {
            let panel = self.team_panel.clone();
            window.defer(cx, move |window, cx| panel.show(window, cx));
        } else if let Some(root) = collaboration_view::default_root(self, cx).cloned() {
            self.select_team_project(root, TeamProjectTarget::Activate, window, cx);
        } else {
            self.open_team_projects(TeamProjectTarget::Activate, window, cx);
        }
    }

    fn open_team_projects(&mut self, target: TeamProjectTarget, window: &mut Window, cx: &mut Context<Self>) {
        self.team_project_target = target;
        let projects = self.team_project_menu.clone();
        window.defer(cx, move |window, cx| projects.show(window, cx));
    }

    fn team_settings_menu(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<TeamPanel>> {
        let panel = match TeamPanel::open(self, window, cx) {
            Ok(panel) => panel,
            Err(error) => {
                self.handle_thread_error(error, cx);
                return None;
            }
        };
        cx.subscribe_in(&panel, window, |this, panel, _: &gpui::DismissEvent, window, cx| {
            if panel.focus_handle(cx).contains_focused(window, cx) {
                this.message_editor.focus_handle(cx).focus(window, cx);
            }
        }).detach();
        self.mcp_servers_panel = None;
        self.context_usage = None;
        self.quota_panel.hide(cx);
        self.dismiss_composer_pickers(window, cx);
        cx.notify();
        Some(panel)
    }

    fn try_send_team(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let run = match team_input(self, cx) {
            None if !self.is_team_command(&self.message_editor, cx) => return false,
            None | Some(TeamInput::Configure) => {
                if !self.team_panel.is_deployed() && !self.team_project_menu.is_deployed() {
                    self.open_team(window, cx);
                }
                return true;
            }
            Some(TeamInput::SelectProject) => {
                if let Some(reason) = self.team_unavailable_reason(cx) {
                    self.handle_thread_error(anyhow!("{reason}，草稿已保留"), cx);
                } else if !self.team_project_menu.is_deployed() {
                    self.open_team_projects(TeamProjectTarget::Draft, window, cx);
                }
                return true;
            }
            Some(TeamInput::Blocked(reason)) => {
                if !collaboration_view::analyzing(self, cx) && self.team_capabilities.probing() && !collaboration_view::is_active(&self.session_id.0, cx) {
                    self.handle_thread_error(anyhow!("正在检测文件隔离能力，草稿已保留。"), cx);
                    return true;
                }
                if !collaboration_view::is_active(&self.session_id.0, cx)
                    && let Some(reason) = self.team_unavailable_reason(cx)
                {
                    self.handle_thread_error(anyhow!("{reason}。请重新选择项目或退出协作，草稿已保留。"), cx);
                    return true;
                }
                self.handle_thread_error(anyhow!("{reason}。草稿已保留。"), cx);
                return true;
            }
            Some(TeamInput::Start | TeamInput::Continue(_)) => {
                match collaboration_view::start(self, window, cx) {
                    Ok(()) => {
                        self.thread_error.take();
                        self.close_team_panel(cx);
                        cx.emit(AcpThreadViewEvent::Interacted);
                        cx.notify();
                    }
                    Err(error) => self.handle_thread_error(error, cx),
                }
                return true;
            }
            Some(TeamInput::Update(run)) => run,
        };
        let editor = self.message_editor.read(cx);
        if !editor.mention_set().read(cx).is_empty() {
            self.handle_thread_error(anyhow!("协作补充需求只支持纯文字。请移除附件或引用后再发送，草稿已保留。"), cx);
            return true;
        }
        let text = editor.text(cx);
        let validation = self.as_native_thread(cx)
            .ok_or_else(|| anyhow!("原主会话已关闭"))
            .and_then(|owner| run.validate_owner(owner.read(cx), cx));
        if let Err(error) = validation {
            self.handle_thread_error(anyhow!("补充需求未送达：{error:#}"), cx);
            return true;
        }

        self.thread_error.take();
        self.is_sending_team_update = true;
        cx.emit(AcpThreadViewEvent::Interacted);
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let request = collaboration_view::task_text(&text).to_owned();
            let result = cx.background_spawn(async move { run.update(request) }).await;
            this.update_in(cx, |this, window, cx| {
                this.is_sending_team_update = false;
                match result {
                    Ok(()) => {
                        let editor = this.message_editor.read(cx);
                        if editor.text(cx) == text && editor.mention_set().read(cx).is_empty()
                            && !editor.editor().read(cx).read_only(cx)
                        {
                            this.message_editor.update(cx, |editor, cx| editor.clear(window, cx));
                            this.clear_external_source_prompt_warning(cx);
                        }
                    }
                    Err(error) => this.handle_thread_error(anyhow!("补充需求未送达：{error:#}"), cx),
                }
                cx.notify();
            })?;
            anyhow::Ok(())
        }).detach_and_log_err(cx);
        true
    }

    pub fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let action = self.composer_send_action(cx);
        if action == ComposerSendAction::Pending {
            return;
        }
        if action == ComposerSendAction::Protected
            || self.message_editor.read(cx).editor().read(cx).read_only(cx)
        {
            self.handle_thread_error(
                anyhow!("此草稿包含不支持的内容,无法编辑或发送。丢弃草稿以编写新消息。"),
                cx,
            );
            return;
        }
        if !self.can_send_external_source_prompt(cx) {
            return;
        }
        let message_editor = self.message_editor.clone();

        if matches!(action, ComposerSendAction::Empty | ComposerSendAction::Stop) {
            if self.message_queue.can_fast_track()
                && let Some(id) = self.message_queue.first_id()
                && !self.validate_queued_entry(id, cx)
            {
                return;
            }
            if let Some(entry) = self.message_queue.try_fast_track() {
                self.dispatch_queued_entry(entry, QueuedMessageDispatchSource::Manual, window, cx);
            }
            return;
        }

        if self.try_send_team(window, cx) {
            return;
        }
        if action == ComposerSendAction::Queue {
            cx.emit(AcpThreadViewEvent::Interacted);
            self.queue_message(message_editor, window, cx);
            return;
        }

        let text = message_editor.read(cx).text(cx);
        let text = text.trim();
        if text == "/login" || text == "/logout" {
            let connection = self.thread.read(cx).connection().clone();
            let can_login = connection
                .auth_methods()
                .iter()
                .any(acp_thread::auth_methods::is_supported);
            // Does the agent have a specific logout command? Prefer that in case they need to reset internal state.
            let logout_supported = text == "/logout"
                && self
                    .session_capabilities
                    .read()
                    .available_commands()
                    .iter()
                    .any(|available_command| available_command.name() == "logout");
            if can_login && !logout_supported {
                message_editor.update(cx, |editor, cx| editor.clear(window, cx));
                self.clear_external_source_prompt_warning(cx);

                let connection = self.thread.read(cx).connection().clone();
                window.defer(cx, {
                    let server_view = self.server_view.clone();
                    move |window, cx| {
                        ConversationView::handle_auth_required(
                            server_view.clone(),
                            AuthRequired::new(),
                            connection,
                            None,
                            window,
                            cx,
                        );
                    }
                });
                cx.notify();
                return;
            }
        }

        // A built-in command (e.g. `/compact`): run the bare command without
        // echoing it as a user message, and queue any trailing text the user
        // typed so it isn't silently dropped.
        // `/goal` reads its arguments, so it is sent whole like any prompt.
        let native_command =
            leading_native_command(text, self.session_capabilities.read().available_commands())
                .filter(|command_name| command_name != agent::GOAL_COMMAND_NAME);
        if let Some(command_name) = native_command {
            cx.emit(AcpThreadViewEvent::Interacted);
            self.send_command_queueing_remainder(message_editor, command_name, window, cx);
            return;
        }

        if !self.is_local_draft {
            cx.emit(AcpThreadViewEvent::Interacted);
        }
        self.send_impl(message_editor, window, cx)
    }

    /// Sends a bare `/command` turn and queues everything the user typed after
    /// it as a follow-up message. The queued remainder auto-processes when the
    /// command turn stops, so e.g. `/compact do X` compacts and then runs `do X`
    /// rather than discarding it.
    fn send_command_queueing_remainder(
        &mut self,
        message_editor: Entity<MessageEditor>,
        command_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Resolve the editor contents before clearing it: the resolve task
        // reads the editor lazily, so clearing first would wipe the contents.
        let contents = self.resolve_message_contents(&message_editor, cx);
        self.thread_error.take();
        self.editing_message.take();

        cx.spawn_in(window, async move |this, cx| {
            let (mut content, tracked_buffers) = contents.await?;

            cx.update(|window, cx| {
                message_editor.update(cx, |message_editor, cx| {
                    message_editor.clear(window, cx);
                });
            })?;

            // Strip the leading `/command` from the first text block; whatever
            // remains (including any later mention blocks) becomes the queued
            // follow-up message.
            if let Some(acp_v2::ContentBlock::Text(text_content)) = content.first_mut() {
                text_content.text = strip_leading_command(&text_content.text, &command_name);
            }
            if matches!(
                content.first(),
                Some(acp_v2::ContentBlock::Text(text)) if text.text.trim().is_empty()
            ) {
                content.remove(0);
            }

            let command_block =
                acp_v2::ContentBlock::Text(acp_v2::TextContent::new(format!("/{command_name}")));

            this.update_in(cx, |this, window, cx| {
                // Queue the remainder first, then start the command turn; the
                // queue auto-processes when the command turn stops.
                if !content.is_empty() {
                    this.add_to_queue(content, tracked_buffers, window, cx);
                }
                this.send_content(
                    Task::ready(Ok(Some((vec![command_block], Vec::new())))),
                    true,
                    window,
                    cx,
                );
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    pub fn send_impl(
        &mut self,
        message_editor: Entity<MessageEditor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_team_command(&message_editor, cx) {
            if message_editor == self.message_editor {
                self.try_send_team(window, cx);
            } else {
                self.handle_thread_error(anyhow!("请在主输入框中使用 /team，原消息和文件已保留"), cx);
            }
            return;
        }
        if self.is_local_draft {
            self.send_local_draft(message_editor, window, cx);
            return;
        }
        let contents = self.resolve_message_contents(&message_editor, cx);

        self.thread_error.take();
        self.editing_message.take();
        // Sending a message is active engagement: un-freeze the queue if it
        // was paused by a manual stop.
        self.message_queue.resume();
        self.sync_queue_flag_to_native_thread(cx);

        let thread = self.thread.downgrade();
        let contents_task = cx.spawn_in(window, async move |_this, cx| {
            let (contents, tracked_buffers) = contents.await?;

            if contents.is_empty() {
                return Ok(None);
            }
            thread.read_with(cx, |thread, _| thread.validate_prompt_content(&contents))??;

            cx.update(|window, cx| {
                message_editor.update(cx, |message_editor, cx| {
                    message_editor.clear(window, cx);
                });
            })?;

            Ok(Some((contents, tracked_buffers)))
        });

        self.send_content(contents_task, false, window, cx);
    }

    fn send_local_draft(
        &mut self,
        message_editor: Entity<MessageEditor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_loading_contents || message_editor.read(cx).is_empty(cx) {
            return;
        }
        self.is_loading_contents = true;
        self.thread_error.take();
        // Keep the submitted draft unchanged until the real session can take it.
        message_editor.update(cx, |editor, cx| editor.set_read_only(true, cx));
        self._draft_session_start = Some(cx.spawn_in(window, async move |this, cx| {
            let result = ConversationView::open_local_draft_session(&this, cx).await;
            this.update(cx, |this, cx| {
                this.is_loading_contents = false;
                message_editor.update(cx, |editor, cx| editor.set_read_only(false, cx));
                if let Err(error) = result {
                    this.handle_thread_error(error, cx);
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    pub fn send_content(
        &mut self,
        contents_task: Task<
            anyhow::Result<Option<(Vec<acp_v2::ContentBlock>, Vec<Entity<Buffer>>)>>,
        >,
        is_native_command: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.send_content_inner(contents_task, is_native_command, None, window, cx);
    }

    pub(crate) fn send_content_inner(
        &mut self,
        contents_task: Task<anyhow::Result<Option<(Vec<acp_v2::ContentBlock>, Vec<Entity<Buffer>>)>>>,
        is_native_command: bool,
        collaboration: Option<collaboration_view::ParentSubmission>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_first_message = self.thread.read(cx).entries().is_empty();
        let thread = self.thread.downgrade();

        self.is_loading_contents = true;
        cx.notify();

        let guard = cx.new(|_| ());
        cx.observe_release(&guard, |this, _guard, cx| {
            this.is_loading_contents = false;
            cx.notify();
        })
        .detach();

        let task = cx.spawn_in(window, async move |this, cx| {
            let Some((contents, tracked_buffers)) = contents_task.await? else {
                return Ok(());
            };

            let uses_reported_activity =
                thread.read_with(cx, |thread, _| thread.uses_reported_activity())?;
            let generation = this.update(cx, |this, cx| {
                this.clear_external_source_prompt_warning(cx);
                this.thread_error.take();
                (!uses_reported_activity).then(|| this.start_turn(cx))
            })?;

            this.update_in(cx, |this, _window, cx| {
                this.set_editor_is_expanded(false, cx);
            })?;

            let _ = this.update(cx, |this, cx| {
                this.list_state.scroll_to_end();
                cx.notify();
            });

            let _stop_turn = (!uses_reported_activity).then(|| {
                let this = this.clone();
                let mut cx = cx.clone();
                defer(move || {
                    this.update(&mut cx, |this, cx| {
                        if let Some(generation) = generation {
                            this.stop_turn(generation, cx);
                        }
                        cx.notify();
                    })
                    .ok();
                })
            });
            if is_first_message && thread.read_with(cx, |thread, _cx| thread.title().is_none())? {
                let mut text = String::new();
                let mut previous_text = false;
                for block in &contents {
                    let is_text = matches!(block, acp_v2::ContentBlock::Text(_));
                    match block {
                        acp_v2::ContentBlock::Text(content) => {
                            if !previous_text && !text.is_empty() {
                                text.push(' ');
                            }
                            text.push_str(&content.text);
                        }
                        acp_v2::ContentBlock::ResourceLink(link) => {
                            if !text.is_empty() {
                                text.push(' ');
                            }
                            text.push('@');
                            text.push_str(&link.name);
                        }
                        _ => {}
                    }
                    previous_text = is_text;
                }
                let text = text.lines().next().unwrap_or("").trim();
                if !text.is_empty() {
                    let title: SharedString = util::truncate_and_trailoff(text, 200).into();
                    thread.update(cx, |thread, cx| {
                        thread.set_provisional_title(title, cx);
                    })?;
                }
            }

            let (send, retry) = thread.update(cx, |thread, cx| {
                thread.action_log().update(cx, |action_log, cx| {
                    for buffer in tracked_buffers {
                        action_log.buffer_read(buffer, cx)
                    }
                });
                drop(guard);

                if let Some(submission) = collaboration {
                    let receipt = submission.connection.submit_collaboration_prompt(
                        thread.session_id().clone(), &contents, submission.dispatch, submission.finished, cx,
                    );
                    (thread.submit_receipt(contents, receipt, cx), Some(submission.retry))
                } else if is_native_command {
                    (thread.send_command(contents, cx), None)
                } else {
                    (thread.send(contents, cx), None)
                }
            })?;
            let submission_id = send.id;

            let _ = this.update(cx, |this, cx| {
                this.current_submission = Some(submission_id);
                this.team_retry = retry.map(|retry| (submission_id, retry));
                this.sync_generating_indicator(cx);
                cx.notify();
            });

            let res = send.await;
            drop(_stop_turn);
            this.update(cx, |this, cx| {
                // Cancellation can return control to the UI before this response settles.
                if this.current_submission != Some(submission_id)
                    || generation
                        .is_some_and(|generation| this.turn_fields.turn_generation != generation)
                {
                    if let Err(error) = res {
                        log::debug!("忽略来自已被取代的 agent 发送的错误: {error:#}");
                    }
                    return;
                }
                match res {
                    Ok(Some(SubmissionResponse::LegacyCompleted(_))) => {
                        this.current_submission.take();
                    }
                    Ok(Some(SubmissionResponse::Accepted(_))) => {}
                    Ok(None) => {}
                    Err(error) => this.handle_thread_error(error, cx),
                }
            })?;
            anyhow::Ok(())
        });

        cx.spawn(async move |this, cx| {
            if let Err(err) = task.await {
                this.update(cx, |this, cx| {
                    this.handle_thread_error(err, cx);
                })
                .ok();
            }
        })
        .detach();
    }

    pub fn interrupt_and_send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.send_pending() {
            return;
        }
        if self.message_editor.read(cx).editor().read(cx).read_only(cx) {
            self.handle_thread_error(
                anyhow!("此草稿包含不支持的内容,无法编辑或发送。丢弃草稿以编写新消息。"),
                cx,
            );
            return;
        }
        if !self.can_send_external_source_prompt(cx) {
            return;
        }
        let message_editor = self.message_editor.clone();
        if message_editor.read(cx).is_empty(cx) {
            return;
        }
        if self.try_send_team(window, cx) {
            return;
        }
        if !self.is_local_draft {
            cx.emit(AcpThreadViewEvent::Interacted);
        }


        if self.thread.read(cx).status() == ThreadStatus::Idle {
            self.send_impl(message_editor, window, cx);
            return;
        }
        if collaboration_view::is_active(&self.session_id.0, cx) {
            self.queue_message(message_editor, window, cx);
            return;
        }
        self.stop_current_and_send_new_message(message_editor, window, cx);
    }

    fn stop_current_and_send_new_message(
        &mut self,
        message_editor: Entity<MessageEditor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.message_queue.pause();
        self.sync_queue_flag_to_native_thread(cx);
        self.is_loading_contents = true;
        cx.notify();

        let cancelled = self.cancel_for_composer(cx);

        cx.spawn_in(window, async move |this, cx| {
            let result = cancelled.await;
            this.update_in(cx, |this, window, cx| {
                this.is_loading_contents = false;
                match result {
                    Ok(()) => this.send_impl(message_editor, window, cx),
                    Err(error) => this.handle_thread_error(error, cx),
                }
                cx.notify();
            })
            .log_err();
        })
        .detach();
    }

    pub(crate) fn handle_thread_error(
        &mut self,
        error: impl Into<ThreadError>,
        cx: &mut Context<Self>,
    ) {
        let error = error.into();
        self.thread_error = Some(error);
        self.thread_error_markdown = None;
        cx.notify();
    }

    pub fn cancel_generation(&mut self, cx: &mut Context<Self>) {
        if self.is_stopping_generation {
            return;
        }
        if self.is_local_draft {
            if self.is_loading_contents {
                self._draft_session_start.take();
                self.is_loading_contents = false;
                self.message_editor
                    .update(cx, |editor, cx| editor.set_read_only(false, cx));
                cx.notify();
            }
            return;
        }
        if let Some((_, turn)) = self.turn_layouts.last_key_value()
            && turn.is_live
        {
            let waiting_for_user = self.thread.read(cx).is_waiting_for_confirmation()
                || self.has_pending_request_elicitation(cx);
            self.entry_view_state.update(cx, |state, _cx| {
                if state.turn_open_override(turn.range.start).is_none() {
                    state.set_turn_open(turn.range.start, true);
                }
                if waiting_for_user {
                    for group in &turn.groups {
                        if turn.is_live_group(group) && !state.is_step_group_expanded(group.start) {
                            state.toggle_step_group_expansion(group.start);
                        }
                    }
                }
            });
        }
        self.thread_retry_status.take();
        self.thread_error.take();
        self.message_queue.pause();
        self.sync_queue_flag_to_native_thread(cx);
        self.is_stopping_generation = true;
        let cancellation = self.cancel_for_composer(cx);
        self._cancel_task = Some(cx.spawn(async move |this, cx| {
            let result = cancellation.await;
            this.update(cx, |this, cx| {
                this.is_stopping_generation = false;
                if let Err(error) = result {
                    this.handle_thread_error(error, cx);
                }
                cx.notify();
            })
            .log_err();
        }));
        self.tail_activity.update(cx, |tail, cx| tail.settle(cx));
        self.sync_generating_indicator(cx);
        cx.notify();
    }

    fn cancel_for_composer(
        &self,
        cx: &mut Context<Self>,
    ) -> impl std::future::Future<Output = Result<()>> + use<> {
        use gpui::FutureExt as _;

        let cancellation = self
            .thread
            .update(cx, |thread, cx| thread.cancel(cx))
            .with_timeout(CANCEL_CONFIRMATION_TIMEOUT, cx.background_executor());
        async move {
            cancellation
                .await
                .map_err(|_| anyhow!("等待 Agent 停止超时，尚未确认停止。"))?
        }
    }

    fn cancel_tool_call(&self, tool_call_id: acp_v2::ToolCallId, cx: &mut Context<Self>) {
        let cancellation = self
            .thread
            .update(cx, |thread, cx| thread.cancel_tool_call(&tool_call_id, cx));
        cx.spawn(async move |this, cx| {
            if let Err(error) = cancellation.await {
                this.update(cx, |this, cx| this.handle_thread_error(error, cx))
                    .log_err();
            }
        })
        .detach();
    }

    fn cancel_terminal(&self, terminal_id: acp_v2::TerminalId, cx: &mut Context<Self>) {
        let cancellation = self
            .thread
            .update(cx, |thread, cx| thread.cancel_terminal(&terminal_id, cx));
        cx.spawn(async move |this, cx| {
            if let Err(error) = cancellation.await {
                this.update(cx, |this, cx| this.handle_thread_error(error, cx))
                    .log_err();
            }
        })
        .detach();
    }

    fn cancel_thread(&self, thread: &Entity<AcpThread>, cx: &mut Context<Self>) -> Task<()> {
        let cancellation = thread.update(cx, |thread, cx| thread.cancel(cx));
        cx.spawn(async move |this, cx| {
            if let Err(error) = cancellation.await {
                this.update(cx, |this, cx| this.handle_thread_error(error, cx))
                    .log_err();
            }
        })
    }

    pub fn retry_generation(&mut self, cx: &mut Context<Self>) {
        self.thread_error.take();
        match collaboration_view::retry(self, cx) {
            Ok(true) => {
                cx.emit(AcpThreadViewEvent::Interacted);
                return;
            }
            Err(error) => {
                self.handle_thread_error(error, cx);
                return;
            }
            Ok(false) => {}
        }

        let thread = &self.thread;
        if !thread.read(cx).can_retry(cx) {
            return;
        }

        let task = thread.update(cx, |thread, cx| thread.retry(cx));
        let submission_id = task.id;
        self.current_submission = Some(submission_id);
        cx.emit(AcpThreadViewEvent::Interacted);
        self.sync_generating_indicator(cx);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await;

            this.update(cx, |this, cx| {
                if this.current_submission != Some(submission_id) {
                    return;
                }
                match result {
                    Err(error) => this.handle_thread_error(error, cx),
                    Ok(Some(SubmissionResponse::LegacyCompleted(_))) => {
                        this.current_submission = None;
                    }
                    Ok(Some(SubmissionResponse::Accepted(_)) | None) => {}
                }
            })
        })
        .detach();
    }

    fn history_resend_blocker(&self, editor: &Entity<MessageEditor>, cx: &App) -> Option<&'static str> {
        if self.team_selected(cx) {
            Some("请在主输入框发送协作任务，或退出 Team 后重发历史消息")
        } else if self.is_team_command(editor, cx) {
            Some("请在主输入框中使用 /team")
        } else {
            None
        }
    }

    pub fn regenerate(
        &mut self,
        entry_ix: usize,
        message_editor: Entity<MessageEditor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.send_pending() || !self.can_edit_user_message(entry_ix, cx) {
            return;
        }
        if let Some(reason) = self.history_resend_blocker(&message_editor, cx) {
            self.handle_thread_error(anyhow!("{reason}，原消息和文件已保留"), cx);
            return;
        }
        if !self.thread.read(cx).supports_truncate(cx) {
            self.regenerate_locally(entry_ix, message_editor, window, cx);
            return;
        }
        let thread = self.thread.clone();

        let Some(client_id) = thread.update(cx, |thread, _| {
            thread
                .entries()
                .get(entry_ix)?
                .user_message()?
                .client_id
                .clone()
        }) else {
            return;
        };

        // Rewind may wait for a checkpoint decision before the normal send guard takes over.
        let rewind_guard = self.profile_selector.is_some().then(|| {
            self.is_rewinding_message = true;
            cx.notify();
            let guard = cx.new(|_| ());
            cx.observe_release(&guard, |this, _, cx| {
                this.is_rewinding_message = false;
                cx.notify();
            }).detach();
            guard
        });
        cx.spawn_in(window, async move |this, cx| {
            let _rewind_guard = rewind_guard;
            let restore_paths = thread.read_with(cx, |thread, cx| {
                thread
                    .action_log()
                    .read(cx)
                    .checkpoint_paths_since(&client_id.as_shared_string())
            });
            let rewind_mode = if restore_paths.is_empty() {
                RewindMode::RestoreFiles
            } else {
                let (answer_tx, answer_rx) = futures::channel::oneshot::channel();
                this.update_in(cx, |this, window, cx| {
                    this.workspace.update(cx, |workspace, cx| {
                        workspace.toggle_modal(window, cx, |_, cx| {
                            RestoreCheckpointModal::new(restore_paths, answer_tx, cx)
                        });
                    })
                })??;
                let Ok(mode) = answer_rx.await else {
                    return anyhow::Ok(());
                };
                mode
            };

            // Protect earlier edits from rejection when restoring files.
            //
            // Subagent edits never show up as diffs in the parent thread's entries (they
            // are only forwarded to the parent's action log), so treat any earlier
            // subagent tool call as potentially having edits. Keeping all edits is a
            // no-op when the subagent didn't make any.
            let has_earlier_edits = thread.read_with(cx, |thread, _| {
                thread.entries().iter().take(entry_ix).any(|entry| {
                    entry.diffs().next().is_some()
                        || matches!(
                            entry,
                            AgentThreadEntry::ToolCall(tool_call) if tool_call.is_subagent()
                        )
                })
            });

            if rewind_mode == RewindMode::RestoreFiles && has_earlier_edits {
                thread.update(cx, |thread, cx| {
                    thread.action_log().update(cx, |action_log, cx| {
                        action_log.keep_all_edits(cx);
                    });
                });
            }

            thread
                .update(cx, |thread, cx| {
                    thread.rewind_with_mode(client_id, rewind_mode, cx)
                })
                .await?;
            this.update_in(cx, |thread, window, cx| {
                // Rewind can outlive a source update that replaces the editor with a fallback.
                if message_editor.read(cx).editor().read(cx).read_only(cx) {
                    thread.handle_thread_error(
                        anyhow!("对话已回退,但消息已变为只读,未能重新发送。"),
                        cx,
                    );
                    return;
                }
                cx.emit(AcpThreadViewEvent::Interacted);
                thread.send_impl(message_editor, window, cx);
                thread.activation_focus_handle(cx).focus(window, cx);
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    /// The agent cannot truncate, so it keeps the removed turns in its context; only
    /// Zed's transcript rewinds before the edited message is sent again.
    fn regenerate_locally(
        &mut self,
        entry_ix: usize,
        message_editor: Entity<MessageEditor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let thread = self.thread.clone();
        let cancelled = thread.update(cx, |thread, cx| thread.cancel(cx));

        cx.spawn_in(window, async move |this, cx| {
            let truncated = match cancelled.await {
                Ok(()) => thread.update(cx, |thread, cx| thread.truncate_locally(entry_ix, cx)),
                Err(error) => Err(error),
            };
            this.update_in(cx, |this, window, cx| match truncated {
                Ok(()) => {
                    cx.emit(AcpThreadViewEvent::Interacted);
                    this.send_impl(message_editor, window, cx);
                    this.activation_focus_handle(cx).focus(window, cx);
                }
                Err(error) => this.handle_thread_error(error, cx),
            })
            .log_err();
        })
        .detach();
    }

    // message queueing

    fn queue_message(
        &mut self,
        message_editor: Entity<MessageEditor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_idle = self.thread.read(cx).status() == acp_thread::ThreadStatus::Idle;

        if is_idle {
            self.send_impl(message_editor, window, cx);
            return;
        }

        let pause_generation_at_submit = self.message_queue.pause_generation();
        let contents = self.resolve_message_contents(&message_editor, cx);
        self.is_loading_contents = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = contents.await;
            this.update_in(cx, |this, window, cx| {
                this.is_loading_contents = false;
                match result {
                    Ok((content, tracked_buffers)) if !content.is_empty() => {
                        if let Err(error) = this.thread.read(cx).validate_prompt_content(&content) {
                            this.handle_thread_error(error, cx);
                            return;
                        }
                        this.add_prepared_message_to_queue(
                            content,
                            tracked_buffers,
                            pause_generation_at_submit,
                            window,
                            cx,
                        );
                        message_editor.update(cx, |editor, cx| editor.clear(window, cx));
                        let first_is_focused = this.message_queue.first().is_some_and(|entry| {
                            entry.editor.focus_handle(cx).is_focused(window)
                        });
                        this.send_queued_message_after_generation_stopped(
                            first_is_focused, window, cx,
                        );
                    }
                    Err(error) => this.handle_thread_error(error, cx),
                    Ok(_) => {}
                }
                cx.notify();
            })
            .log_err();
        })
        .detach();
    }

    pub fn add_to_queue(
        &mut self,
        content: Vec<acp_v2::ContentBlock>,
        tracked_buffers: Vec<Entity<Buffer>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.add_prepared_message_to_queue(
            content,
            tracked_buffers,
            self.message_queue.pause_generation(),
            window,
            cx,
        );
    }

    fn add_prepared_message_to_queue(
        &mut self,
        content: Vec<acp_v2::ContentBlock>,
        tracked_buffers: Vec<Entity<Buffer>>,
        pause_generation_at_submit: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The ID must be allocated up front so the editor event subscription
        // can capture it before the entry (which owns the subscription) exists.
        let id = self.message_queue.next_id();

        let editor = cx.new(|cx| {
            let mut editor = MessageEditor::new(
                self.workspace.clone(),
                self.project.clone(),
                None,
                self.session_capabilities.clone(),
                self.agent_id.clone(),
                "",
                EditorMode::AutoHeight {
                    min_lines: 1,
                    max_lines: Some(10),
                },
                window,
                cx,
            );
            editor.set_read_only(true, cx);
            editor.set_source_message(content.clone(), window, cx);
            editor
        });

        let subscription =
            cx.subscribe_in(&editor, window, move |this, _editor, event, window, cx| {
                this.handle_queue_editor_event(id, event, window, cx);
            });

        self.message_queue.enqueue(
            QueueEntry {
                id,
                content,
                tracked_buffers,
                steer: true,
                editor,
                _subscription: subscription,
            },
            pause_generation_at_submit,
        );
        self.sync_queue_flag_to_native_thread(cx);
        cx.notify();
    }

    fn handle_queue_editor_event(
        &mut self,
        id: QueueEntryId,
        event: &MessageEditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            MessageEditorEvent::InputAttempted {
                attempt,
                cursor_offset,
            } => {
                self.move_queued_message_to_main_editor(
                    id,
                    Some(attempt.clone()),
                    Some(*cursor_offset),
                    window,
                    cx,
                );
            }
            MessageEditorEvent::LostFocus => {
                self.save_queued_message(id, cx);
            }
            MessageEditorEvent::Cancel | MessageEditorEvent::Send => {
                window.focus(&self.message_editor.focus_handle(cx), cx);
            }
            MessageEditorEvent::SendImmediately => {
                self.send_queued_message_now(id, window, cx);
            }
            _ => {}
        }
    }

    fn save_queued_message(&mut self, id: QueueEntryId, cx: &mut Context<Self>) {
        let Some(entry) = self.message_queue.entry_by_id(id) else {
            return;
        };
        if !entry
            .content
            .iter()
            .all(acp_thread::content::can_convert_to_v1)
        {
            return;
        }
        let contents_task = entry
            .editor
            .update(cx, |editor, cx| editor.contents(false, cx));

        cx.spawn(async move |this, cx| {
            let (content, tracked_buffers) = contents_task.await?;

            this.update(cx, |this, cx| {
                if let Some(entry) = this.message_queue.entry_by_id_mut(id) {
                    if !entry
                        .content
                        .iter()
                        .all(acp_thread::content::can_convert_to_v1)
                    {
                        return;
                    }
                    entry.content = content;
                    entry.tracked_buffers = tracked_buffers;
                }
                cx.notify();
            })?;

            Ok::<(), anyhow::Error>(())
        })
        .detach_and_log_err(cx);
    }

    pub fn remove_from_queue(
        &mut self,
        id: QueueEntryId,
        cx: &mut Context<Self>,
    ) -> Option<QueueEntry> {
        let removed = self.message_queue.remove(id);
        if removed.is_some() {
            self.sync_queue_flag_to_native_thread(cx);
        }
        removed
    }

    fn toggle_queue_entry_steer(&mut self, id: QueueEntryId, cx: &mut Context<Self>) {
        if self.as_native_thread(cx).is_none() {
            return;
        }
        self.message_queue.toggle_steer(id);
        self.sync_queue_flag_to_native_thread(cx);
        cx.notify();
    }

    pub fn sync_queue_flag_to_native_thread(&self, cx: &mut Context<Self>) {
        if let Some(native_thread) = self.as_native_thread(cx) {
            // Queued messages steer by default: a steering front message ends
            // the turn at the next boundary. With steering switched off, it
            // waits for the turn to fully complete.
            let end_at_boundary = self.message_queue.front_wants_steer()
                && self.message_queue.first().is_some_and(|entry| {
                    self.thread
                        .read(cx)
                        .validate_prompt_content(&entry.content)
                        .is_ok()
                });
            native_thread.update(cx, |thread, _| {
                thread.set_end_turn_at_next_boundary(end_at_boundary);
            });
        }
    }

    fn validate_queued_entry(&mut self, id: QueueEntryId, cx: &mut Context<Self>) -> bool {
        let Some(entry) = self.message_queue.entry_by_id(id) else {
            return false;
        };
        if let Err(error) = self.thread.read(cx).validate_prompt_content(&entry.content) {
            self.handle_thread_error(error, cx);
            return false;
        }
        true
    }

    pub fn send_queued_message_after_generation_stopped(
        &mut self,
        is_first_editor_focused: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.thread.read(cx).foreground_activity() != ForegroundActivity::Idle
            || self.send_pending()
        {
            return false;
        }
        if let Some(id) = self
            .message_queue
            .auto_send_candidate(is_first_editor_focused)
            .map(|entry| entry.id)
            && !self.validate_queued_entry(id, cx)
        {
            self.message_queue.pause();
        }
        if let Some(entry) = self
            .message_queue
            .on_generation_stopped(is_first_editor_focused)
        {
            self.dispatch_queued_entry(entry, QueuedMessageDispatchSource::Automatic, window, cx);
            true
        } else {
            false
        }
    }

    pub fn send_queued_message_now(
        &mut self,
        id: QueueEntryId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.send_pending() || !self.validate_queued_entry(id, cx) {
            return;
        }
        if let Some(entry) = self.message_queue.remove(id) {
            self.dispatch_queued_entry(entry, QueuedMessageDispatchSource::Manual, window, cx);
        }
    }

    /// The shared "实际发送此条目" path, used by fast-track,
    /// auto-processing on Stopped, and "立即发送". The entry must already have
    /// been removed from the queue.
    fn dispatch_queued_entry(
        &mut self,
        entry: QueueEntry,
        source: QueuedMessageDispatchSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.emit(AcpThreadViewEvent::Interacted);

        let is_native = self.as_native_thread(cx).is_some();
        if matches!(source, QueuedMessageDispatchSource::Manual) {
            self.message_editor.focus_handle(cx).focus(window, cx);
            if self.thread.read(cx).status() == ThreadStatus::Generating {
                if is_native && entry.steer {
                    self.message_queue.steer_next(entry);
                    self.sync_queue_flag_to_native_thread(cx);
                    cx.notify();
                    return;
                }
                self.message_queue.expect_cancellation();
            }
        }
        self.sync_queue_flag_to_native_thread(cx);

        // A queued message can itself be a built-in command (e.g. the user typed
        // `/compact` while a turn was generating). Detect that so we run it as a
        // command turn without echoing it as a user message, matching the
        // non-queued path.
        let is_native_command = entry
            .content
            .first()
            .and_then(|block| match block {
                acp_v2::ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .and_then(|text| {
                leading_native_command(text, self.session_capabilities.read().available_commands())
            })
            .is_some();

        // Native automatic dispatch already waited for idle. An explicit cancel
        // here could also stop work the completed turn left running in subagents.
        let cancellation = (!is_native || matches!(source, QueuedMessageDispatchSource::Manual))
            .then(|| self.cancel_for_composer(cx));

        let contents_task = cx.spawn_in(window, async move |this, cx| {
            if let Some(cancellation) = cancellation
                && let Err(error) = cancellation.await
            {
                this.update(cx, |this, cx| {
                    this.message_queue.restore_after_failed_send(entry);
                    this.sync_queue_flag_to_native_thread(cx);
                    cx.notify();
                })
                .log_err();
                return Err(error);
            }

            Ok(Some((entry.content, entry.tracked_buffers)))
        });

        self.send_content(contents_task, is_native_command, window, cx);
    }

    pub fn move_queued_message_to_main_editor(
        &mut self,
        id: QueueEntryId,
        attempt: Option<InputAttempt>,
        cursor_offset: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.message_editor.read(cx).editor().read(cx).read_only(cx) {
            self.handle_thread_error(anyhow!("将排队消息移入编辑器前,先丢弃不支持的草稿。"), cx);
            return false;
        }
        if self.message_queue.entry_by_id(id).is_some_and(|entry| {
            !entry
                .content
                .iter()
                .all(acp_thread::content::can_convert_to_v1)
        }) {
            self.handle_thread_error(anyhow!("此排队消息包含不支持的内容,无法编辑。"), cx);
            return false;
        }
        let Some(queued_message) = self.remove_from_queue(id, cx) else {
            return false;
        };
        let queued_content = queued_message.content;
        let message_editor = self.message_editor.clone();

        window.focus(&message_editor.focus_handle(cx), cx);

        let adjusted_cursor_offset = if message_editor.read(cx).is_empty(cx) {
            message_editor.update(cx, |editor, cx| {
                editor.set_message(queued_content, window, cx);
            });
            cursor_offset
        } else {
            let existing_len = message_editor.read(cx).text(cx).len();
            let separator = "\n\n";
            message_editor.update(cx, |editor, cx| {
                editor.append_message(queued_content, Some(separator), window, cx);
            });
            cursor_offset.map(|offset| existing_len + separator.len() + offset)
        };

        message_editor.update(cx, |editor, cx| {
            if let Some(offset) = adjusted_cursor_offset {
                editor.set_cursor_offset(offset, window, cx);
            }
            match attempt {
                Some(InputAttempt::Text(text)) => {
                    editor.insert_text(&text, window, cx);
                }
                Some(InputAttempt::Paste(clipboard)) => {
                    editor.paste_item(&clipboard, window, cx);
                }
                None => {}
            }
        });

        cx.notify();
        true
    }



    /// Gates whether the thread's message editor should toggle soft wrap based
    /// on whether the current prompt was imported and, thus, needs to be
    /// reviewed before being sent.
    ///
    /// Disabling soft wrap could end up with text overflowing horizontally,
    /// which would break the way we're currently checking whether the prompt
    /// has been reviewed, which is simply done by confirming whether the last
    /// display row is fully visible.
    fn handle_message_editor_toggle_soft_wrap(
        &mut self,
        _: &editor::actions::ToggleSoftWrap,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.external_source_prompt_needs_review {
            return;
        }

        cx.stop_propagation();
        if let Some(workspace) = self.workspace.upgrade() {
            workspace.update(cx, |workspace, cx| {
                let toast = notifications::status_toast::StatusToast::new(
                    "检查完外部提示词前，请保持自动换行开启。",
                    cx,
                    |toast, _| toast,
                );
                workspace.toggle_status_toast(toast, cx);
            });
        }
    }

    fn handle_message_editor_move_up(
        &mut self,
        _: &zed_actions::editor::MoveUp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.message_editor.read(cx).is_empty(cx) {
            cx.propagate();
            return;
        }
        let Some(last_id) = self.message_queue.last_id() else {
            cx.propagate();
            return;
        };
        self.move_queued_message_to_main_editor(last_id, None, None, window, cx);
    }

    // editor methods

    pub fn expand_message_editor(
        &mut self,
        _: &ExpandMessageEditor,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_visible_conversation(cx) {
            return;
        }
        self.set_editor_is_expanded(!self.editor_expanded, cx);
        cx.stop_propagation();
    }

    pub fn set_editor_is_expanded(&mut self, is_expanded: bool, cx: &mut Context<Self>) {
        self.editor_expanded = is_expanded;
        self.sync_editor_mode(cx);
        cx.notify();
    }

    fn compute_context_usage(&self, cx: &App) -> Option<(agent::ContextBreakdown, Option<f64>)> {
        // Use the usage the ring shows: it keeps the previous request's usage while a new turn
        // awaits its first response, when the native thread has none for the latest message.
        let thread = self.thread.read(cx);
        if let Some(native_thread) = self.as_native_thread(cx) {
            let usage = thread.token_usage()?;
            let native_thread = native_thread.read(cx);
            return Some((
                native_thread.context_breakdown(usage, cx),
                native_thread.conversation_cost_usd(),
            ));
        }
        let cost_usd = thread
            .cost()
            .filter(|cost| cost.currency.eq_ignore_ascii_case("USD"))
            .map(|cost| cost.amount);
        Some((thread.context_breakdown()?.clone(), cost_usd))
    }

    fn toggle_context_usage(&mut self, cx: &mut Context<Self>) {
        self.context_usage = match self.context_usage {
            Some(_) => None,
            None => {
                self.mcp_servers_panel = None;
                self.quota_panel.hide(cx);
                self.close_team_panel(cx);
                self.compute_context_usage(cx)
            }
        };
        cx.notify();
    }

    pub(super) fn active_quota_source(&self, cx: &App) -> Option<QuotaSource> {
        if self.thread.read(cx).connection().agent_id().as_ref() == ANTIGRAVITY_ID {
            let model = self
                .config_options_view
                .as_ref()
                .and_then(|view| {
                    view.read(cx)
                        .current_toolbar_choice(acp_v2::SessionConfigOptionCategory::Model, cx)
                })
                .map(|value| value.0.to_string());
            return Some(QuotaSource::Antigravity(model));
        }
        let thread = self.as_native_thread(cx)?.read(cx);
        if let Some(model_id) = self.current_model_id(cx) {
            if let Some(model) = parse_antigravity_model_id(&model_id) {
                return Some(QuotaSource::Antigravity(Some(model.to_owned())));
            }
            if model_id.split_once('/')?.0 != CHATGPT_PROVIDER_ID.0.as_str() {
                return None;
            }
        } else if let Some(model) = thread.antigravity_model() {
            return Some(QuotaSource::Antigravity(Some(model.to_owned())));
        } else if thread.model()?.provider_id() != CHATGPT_PROVIDER_ID {
            return None;
        }
        LanguageModelRegistry::read_global(cx)
            .provider(&CHATGPT_PROVIDER_ID)?
            .quota(cx)
            .map(QuotaSource::ChatGpt)
    }

    fn quota_visible(&self, window: &Window, cx: &App) -> bool {
        if !window.is_window_active() || self.is_subagent() {
            return false;
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return false;
        };
        if let Some(multi_workspace) = window.root::<MultiWorkspace>().flatten()
            && multi_workspace.read(cx).workspace() != &workspace
        {
            return false;
        }
        let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx) else {
            return false;
        };
        let Some(view) = panel.read(cx).visible_conversation_view() else {
            return false;
        };
        view.downgrade() == self.server_view
            && view
                .read(cx)
                .active_thread()
                .is_some_and(|active| active.read(cx).thread == self.thread)
            && AgentPanel::is_visible(&workspace, cx)
    }

    pub(super) fn refresh_antigravity_quota(&self, reason: QuotaRefresh, cx: &mut App) {
        let Some(project) = self
            .project
            .upgrade()
            .filter(|project| project.read(cx).is_local())
        else {
            return;
        };
        let connection = if self.thread.read(cx).connection().agent_id().as_ref() == ANTIGRAVITY_ID
        {
            Some(self.thread.read(cx).connection().clone())
        } else {
            self.workspace
                .upgrade()
                .and_then(|workspace| workspace.read(cx).panel::<AgentPanel>(cx))
                .and_then(|panel| {
                    panel
                        .read(cx)
                        .connection_store()
                        .read(cx)
                        .active_acp_connections(cx)
                        .into_iter()
                        .find(|active| active.agent_id.as_ref() == ANTIGRAVITY_ID)
                        .map(|active| active.connection)
                })
        };
        AntigravityModelCatalog::global(cx).update(cx, |catalog, cx| {
            catalog.refresh_quota(project, connection, reason, cx);
        });
    }

    fn dismiss_composer_pickers(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(config_options_view) = &self.config_options_view {
            config_options_view.update(cx, |view, cx| view.dismiss_model_picker(window, cx));
        }
        if let Some(model_selector) = &self.model_selector {
            model_selector.update(cx, |selector, cx| selector.dismiss(window, cx));
        }
    }

    fn toggle_mcp_servers_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mcp_servers_panel.take().is_none() {
            let Some(project) = self.project.upgrade() else {
                return;
            };
            let Some(registry) = self.workspace.upgrade().and_then(|workspace| {
                let panel = workspace.read(cx).panel::<AgentPanel>(cx)?;
                Some(panel.read(cx).context_server_registry().clone())
            }) else {
                return;
            };
            let fs = <dyn fs::Fs>::global(cx);
            let panel = cx.new(|cx| McpServersPanel::new(project, registry, fs, cx));
            let subscription = cx.subscribe(&panel, |this, _, _: &gpui::DismissEvent, cx| {
                this.mcp_servers_panel = None;
                cx.notify();
            });
            self.dismiss_composer_pickers(window, cx);
            self.close_team_panel(cx);
            self.mcp_servers_panel = Some((panel, subscription));
            self.context_usage = None;
            self.quota_panel.hide(cx);
        }
        cx.notify();
    }



    pub fn refresh_context_usage(&mut self, cx: &mut Context<Self>) {
        if self.context_usage.is_some() {
            self.context_usage = self.compute_context_usage(cx);
            // The panel sits outside the list, so the list's retained rows stay valid.
            let view = cx.entity_id();
            cx.notify_presentation_only(view);
        }
    }

    fn title_editor_version(editor: &Editor, cx: &App) -> Option<(gpui::EntityId, clock::Global)> {
        editor
            .buffer()
            .read(cx)
            .as_singleton()
            .map(|buffer| (buffer.entity_id(), buffer.read(cx).version()))
    }

    pub(super) fn sync_title_editor(
        &mut self,
        title: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.title_editor.read(cx).text(cx) == title
            || ThreadMetadataStore::try_global(cx).is_some_and(|store| {
                store
                    .read(cx)
                    .is_editing_title(self.root_thread_id, &self.title_editor)
            })
        {
            return;
        }
        self.title_editor_sync_version = self.title_editor.update(cx, |editor, cx| {
            editor.set_text(title, window, cx);
            Self::title_editor_version(editor, cx)
        });
    }

    pub fn handle_title_editor_event(
        &mut self,
        title_editor: &Entity<Editor>,
        event: &EditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            EditorEvent::BufferEdited => {
                if self.is_subagent() || !title_editor.read(cx).is_focused(window) {
                    return;
                }

                // BufferEdited has no origin; equal text can still be an explicit user rename.
                let version = Self::title_editor_version(title_editor.read(cx), cx);
                if version.is_some() && version == self.title_editor_sync_version {
                    return;
                }
                self.title_edited = true;
                if let Some(store) = ThreadMetadataStore::try_global(cx) {
                    store.update(cx, |store, cx| {
                        store.edit_title(self.root_thread_id, title_editor, cx);
                    });
                }
            }
            EditorEvent::Blurred => {
                let store = ThreadMetadataStore::try_global(cx)
                    .filter(|store| store.read(cx).entry(self.root_thread_id).is_some());
                if std::mem::take(&mut self.title_edited) {
                    let title = if let Some(store) = &store {
                        store.update(cx, |store, cx| {
                            store.finish_title_edit(self.root_thread_id, title_editor, cx)
                        })
                    } else {
                        let title = title_editor.read(cx).text(cx);
                        (!title.is_empty()).then(|| title.into())
                    };
                    if let Some(title) = title {
                        self.sync_renamed_title(title, window, cx);
                    }
                }
                if title_editor.read(cx).text(cx).is_empty() {
                    let title = store
                        .and_then(|store| store.read(cx).entry(self.root_thread_id)?.title())
                        .or_else(|| self.thread.read(cx).title())
                        .unwrap_or_else(|| DEFAULT_THREAD_TITLE.into());
                    self.sync_title_editor(title, window, cx);
                }
            }
            _ => {}
        }
    }

    pub fn sync_renamed_title(&self, title: SharedString, window: &mut Window, cx: &mut App) {
        if self.is_subagent() {
            return;
        }
        let connection = self.thread.read(cx).connection().clone();
        if self.as_native_thread(cx).is_none()
            && let Some(store) = ThreadMetadataStore::try_global(cx)
            && store.read(cx).entry(self.root_thread_id).is_some()
        {
            store
                .update(cx, |store, cx| {
                    store.sync_session_title(
                        self.root_thread_id,
                        self.session_id.clone(),
                        title,
                        std::future::ready(Ok(AgentConnectedState { connection })),
                        cx,
                    )
                })
                .detach_and_notify_err(self.workspace.clone(), window, cx);
        } else {
            self.thread
                .update(cx, |thread, cx| thread.set_title(title, cx))
                .detach_and_notify_err(self.workspace.clone(), window, cx);
        }
    }

    pub fn cancel_editing(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.close_editing_message(window, cx);
        self.message_editor.focus_handle(cx).focus(window, cx);
    }

    /// Leaves edit mode but keeps the draft, so focusing the message again resumes the edit.
    /// Only an explicit cancel restores the sent message.
    fn leave_editing_message(&mut self, cx: &mut Context<Self>) {
        if let Some(index) = self.editing_message.take() {
            self.remeasure_edited_rows([index], cx);
        }
    }

    /// Leaves edit mode and restores the editor to the sent message.
    fn close_editing_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.editing_message.take() else {
            return;
        };
        if let Some(editor) = &self
            .entry_view_state
            .read(cx)
            .entry(index)
            .and_then(|e| e.message_editor())
            .cloned()
        {
            editor.update(cx, |editor, cx| {
                if let Some(user_message) = self
                    .thread
                    .read(cx)
                    .entries()
                    .get(index)
                    .and_then(|e| e.user_message())
                {
                    editor.set_source_message(
                        user_message.content.source_blocks().to_vec(),
                        window,
                        cx,
                    );
                }
            })
        }
        self.remeasure_edited_rows([index], cx);
    }

    /// Redraws the rows of the messages starting or ending an edit. Nothing those rows read
    /// changes with the edit, so without remeasuring the list would replay their retained cards
    /// and heights; notifying the view instead would rebuild every retained row of the thread.
    fn remeasure_edited_rows(
        &self,
        rows: impl IntoIterator<Item = usize>,
        cx: &mut Context<Self>,
    ) {
        for ix in rows {
            self.list_state.remeasure_items(ix..ix + 1);
        }
        self.list_state.request_redraw(cx.entity_id(), cx);
    }

    pub fn authorize_permission_request(
        &mut self,
        session_id: acp_v2::SessionId,
        request_id: PermissionRequestId,
        outcome: SelectedPermissionOutcome,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.conversation.update(cx, |conversation, cx| {
            conversation.authorize_permission_request(session_id, request_id, outcome, cx);
        });
        cx.notify();
    }

    pub fn allow_always(&mut self, _: &AllowAlways, window: &mut Window, cx: &mut Context<Self>) {
        self.authorize_pending_tool_call(acp_v2::PermissionOptionKind::AllowAlways, window, cx);
    }

    pub fn allow_once(&mut self, _: &AllowOnce, window: &mut Window, cx: &mut Context<Self>) {
        self.authorize_pending_with_granularity(true, window, cx);
    }

    pub fn reject_once(&mut self, _: &RejectOnce, window: &mut Window, cx: &mut Context<Self>) {
        self.authorize_pending_with_granularity(false, window, cx);
    }

    pub fn authorize_pending_tool_call(
        &mut self,
        kind: acp_v2::PermissionOptionKind,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<()> {
        let session_id = self.thread.read(cx).session_id().clone();
        self.conversation.update(cx, |conversation, cx| {
            conversation.authorize_pending_tool_call(&session_id, kind, cx)
        })?;
        cx.notify();
        Some(())
    }

    fn has_pending_request_elicitation(&self, cx: &App) -> bool {
        // Thread events can query this while the parent ConversationView is being updated.
        self.thread
            .read(cx)
            .connection()
            .request_elicitations()
            .is_some_and(|store| {
                store.read(cx).elicitations().iter().any(|elicitation| {
                    matches!(elicitation.status, ElicitationStatus::Pending { .. })
                })
            })
    }

    pub fn sync_elicitation_state_for_entry(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let elicitation_id = {
            let thread = self.thread.read(cx);
            let Some(AgentThreadEntry::Elicitation(elicitation_id)) = thread.entries().get(index)
            else {
                return;
            };
            elicitation_id.clone()
        };

        let thread = self.thread.read(cx);
        let entry = thread.elicitation(&elicitation_id).map(|(_, elicitation)| {
            (
                elicitation_id.clone(),
                matches!(elicitation.status, ElicitationStatus::Pending { .. }),
                match &elicitation.request.mode {
                    acp_v2::ElicitationMode::Form(mode) => Some((
                        mode.requested_schema.clone(),
                        elicitation.v1_string_patterns.clone(),
                    )),
                    _ => None,
                },
            )
        });

        let Some((id, is_pending, schema)) = entry else {
            return;
        };

        if is_pending
            && let Some((schema, patterns)) = schema
            && !self.elicitation_form_states.contains_key(&id)
        {
            self.elicitation_form_states.insert(
                id,
                ElicitationFormState::with_v1_string_patterns(&schema, patterns, window, cx),
            );
        } else if !is_pending {
            self.elicitation_form_states.remove(&id);
        }
    }

    fn sync_existing_elicitation_states(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let entry_count = self.thread.read(cx).entries().len();
        for index in 0..entry_count {
            self.sync_elicitation_state_for_entry(index, window, cx);
        }
    }

    #[cfg(test)]
    pub(crate) fn has_elicitation_form_state(&self, id: &ElicitationEntryId) -> bool {
        self.elicitation_form_states.contains_key(id)
    }

    fn submit_elicitation(
        &mut self,
        elicitation_id: ElicitationEntryId,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mode = self
            .thread
            .read(cx)
            .elicitation(&elicitation_id)
            .map(|(_, elicitation)| elicitation.request.mode.clone());

        let Some(mode) = mode else {
            return;
        };

        match mode {
            acp_v2::ElicitationMode::Form(mode) => {
                let Some(state) = self.elicitation_form_states.get_mut(&elicitation_id) else {
                    return;
                };
                let Some(submission) = state.begin_submission(cx) else {
                    return;
                };
                let schema = mode.requested_schema;
                let validation_task = cx.background_spawn(async move {
                    let result = submission.validate(&schema);
                    (submission, result)
                });
                cx.notify();
                cx.spawn(async move |this, cx| {
                    let (submission, result) = validation_task.await;
                    this.update(cx, |this, cx| {
                        let is_current = this
                            .elicitation_form_states
                            .get_mut(&elicitation_id)
                            .is_some_and(|state| {
                                state.validation_matches_current_values(&submission, cx)
                            });
                        if !is_current {
                            cx.notify();
                            return;
                        }
                        match result {
                            Ok(content) => {
                                this.respond_to_elicitation(
                                    elicitation_id,
                                    acp_v2::CreateElicitationResponse::new(
                                        acp_v2::ElicitationAction::Accept(
                                            acp_v2::ElicitationAcceptAction::new().content(content),
                                        ),
                                    ),
                                    cx,
                                );
                            }
                            Err(errors) => {
                                if let Some(state) =
                                    this.elicitation_form_states.get_mut(&elicitation_id)
                                {
                                    state.set_errors(errors);
                                }
                                cx.notify();
                            }
                        }
                    })
                    .log_err();
                })
                .detach();
            }
            acp_v2::ElicitationMode::Url(_) => {
                self.respond_to_elicitation(
                    elicitation_id,
                    acp_v2::CreateElicitationResponse::new(acp_v2::ElicitationAction::Accept(
                        acp_v2::ElicitationAcceptAction::new(),
                    )),
                    cx,
                );
            }
            _ => {}
        }
    }

    fn decline_elicitation(
        &mut self,
        elicitation_id: ElicitationEntryId,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.respond_to_elicitation(
            elicitation_id,
            acp_v2::CreateElicitationResponse::new(acp_v2::ElicitationAction::Decline),
            cx,
        );
    }

    fn cancel_elicitation(
        &mut self,
        elicitation_id: ElicitationEntryId,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.respond_to_elicitation(
            elicitation_id,
            acp_v2::CreateElicitationResponse::new(acp_v2::ElicitationAction::Cancel),
            cx,
        );
    }

    fn dismiss_url_elicitation(
        &mut self,
        elicitation_id: ElicitationEntryId,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.elicitation_form_states.remove(&elicitation_id);
        self.thread.update(cx, |thread, cx| {
            thread.cancel_elicitation(&elicitation_id, cx);
        });
        cx.notify();
    }

    fn respond_to_elicitation(
        &mut self,
        elicitation_id: ElicitationEntryId,
        response: acp_v2::CreateElicitationResponse,
        cx: &mut Context<Self>,
    ) {
        let session_id = self.session_id.clone();
        self.elicitation_form_states.remove(&elicitation_id);
        self.conversation.update(cx, |conversation, cx| {
            conversation.respond_to_elicitation(session_id, elicitation_id, response, cx);
        });
        cx.notify();
    }

    fn handle_authorize_tool_call(
        &mut self,
        action: &AuthorizeToolCall,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((session_id, request_id)) = self.permission_action_target(
            action.session_id.as_deref(),
            action.request_id,
            &action.tool_call_id,
            cx,
        ) else {
            return;
        };
        let option_id = acp_v2::PermissionOptionId::new(action.option_id.clone());
        let option_kind = match action.option_kind.as_str() {
            "允许一次" => acp_v2::PermissionOptionKind::AllowOnce,
            "始终允许" => acp_v2::PermissionOptionKind::AllowAlways,
            "拒绝一次" => acp_v2::PermissionOptionKind::RejectOnce,
            "始终拒绝" => acp_v2::PermissionOptionKind::RejectAlways,
            _ => return,
        };

        self.authorize_permission_request(
            session_id,
            request_id,
            SelectedPermissionOutcome::new(option_id, option_kind),
            window,
            cx,
        );
    }

    fn permission_action_target(
        &self,
        session_id: Option<&str>,
        request_id: Option<PermissionRequestId>,
        tool_call_id: &str,
        cx: &App,
    ) -> Option<(acp_v2::SessionId, PermissionRequestId)> {
        let session_id = session_id
            .map(acp_v2::SessionId::new)
            .unwrap_or_else(|| self.thread.read(cx).session_id().clone());
        let conversation = self.conversation.read(cx);
        let request = if let Some(id) = request_id {
            conversation.permission_request(&session_id, id, cx)?
        } else {
            conversation
                .threads
                .get(&session_id)?
                .read(cx)
                .permission_request_for_tool(&acp_v2::ToolCallId::new(tool_call_id))?
        };
        request.legacy_options()?;
        Some((session_id, request.id))
    }

    pub fn handle_select_permission_granularity(
        &mut self,
        action: &SelectPermissionGranularity,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((session_id, request_id)) = self.permission_action_target(
            action.session_id.as_deref(),
            action.request_id,
            &action.tool_call_id,
            cx,
        ) else {
            return;
        };
        self.conversation.update(cx, |conversation, cx| {
            conversation.set_permission_choice(&session_id, request_id, action.index, cx);
        });
    }

    pub fn handle_toggle_command_pattern(
        &mut self,
        action: &crate::ToggleCommandPattern,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((session_id, request_id)) = self.permission_action_target(
            action.session_id.as_deref(),
            action.request_id,
            &action.tool_call_id,
            cx,
        ) else {
            return;
        };
        self.conversation.update(cx, |conversation, cx| {
            conversation.toggle_permission_pattern(
                &session_id,
                request_id,
                action.pattern_index,
                cx,
            );
        });
    }

    fn authorize_pending_with_granularity(
        &mut self,
        is_allow: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<()> {
        let session_id = self.thread.read(cx).session_id().clone();
        let (returned_session_id, request) = self
            .conversation
            .read(cx)
            .pending_permission_request(&session_id, cx)?;
        self.authorize_with_granularity(returned_session_id, request.id, is_allow, window, cx)
    }

    fn authorize_with_granularity(
        &mut self,
        session_id: acp_v2::SessionId,
        request_id: PermissionRequestId,
        is_allow: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<()> {
        self.conversation.update(cx, |conversation, cx| {
            conversation.authorize_with_granularity(session_id, request_id, is_allow, cx)
        })?;
        cx.notify();
        Some(())
    }

    // edits

    pub fn keep_all(&mut self, _: &KeepAll, _window: &mut Window, cx: &mut Context<Self>) {
        let thread = &self.thread;
        let action_log = thread.read(cx).action_log().clone();
        action_log.update(cx, |action_log, cx| action_log.keep_all_edits(cx));
    }

    pub fn reject_all(&mut self, _: &RejectAll, _window: &mut Window, cx: &mut Context<Self>) {
        let thread = &self.thread;
        let action_log = thread.read(cx).action_log().clone();
        let has_changes = action_log.read(cx).has_changed_files(cx);

        action_log
            .update(cx, |action_log, cx| action_log.reject_all_edits(cx))
            .detach();

        if has_changes {
            if let Some(workspace) = self.workspace.upgrade() {
                workspace.update(cx, |workspace, cx| {
                    crate::ui::show_undo_reject_toast(workspace, action_log, cx);
                });
            }
        }
    }

    pub fn undo_last_reject(
        &mut self,
        _: &UndoLastReject,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let thread = &self.thread;
        let action_log = thread.read(cx).action_log().clone();
        action_log
            .update(cx, |action_log, cx| action_log.undo_last_reject(cx))
            .detach()
    }

    pub fn open_edited_file(
        &mut self,
        file: &action_log::ChangedFileSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let thread = &self.thread;

        let Some(diff) =
            AgentDiffPane::deploy(thread.clone(), self.workspace.clone(), window, cx).log_err()
        else {
            return;
        };

        match &file.source {
            action_log::ChangedFileSource::Buffer { buffer } => {
                let path_key = PathKey::for_buffer(buffer, cx);
                diff.update(cx, |diff, cx| diff.move_to_path(path_key, window, cx));
            }
            action_log::ChangedFileSource::Disk {
                project_path: Some(project_path),
                ..
            } => {
                let path_key = PathKey::with_sort_prefix(
                    project_path.worktree_id.to_proto(),
                    project_path.path.clone(),
                );
                diff.update(cx, |diff, cx| diff.move_to_path(path_key, window, cx));
            }
            action_log::ChangedFileSource::Disk {
                abs_path,
                project_path: None,
            } => {
                let abs_path = abs_path.clone();
                diff.update(cx, |diff, cx| diff.move_to_abs_path(abs_path, window, cx));
            }
        }
    }

    // thread stuff

    pub fn clear_thread_error(&mut self, cx: &mut Context<Self>) {
        self.thread_error = None;
        self.thread_error_markdown = None;
        self.token_limit_callout_dismissed = true;
        cx.notify();
    }

    fn callout_border_position(&self) -> CalloutBorderPosition {
        if self.list_state.item_count() > 0 {
            CalloutBorderPosition::Top
        } else {
            CalloutBorderPosition::Bottom
        }
    }

    pub fn render_thread_retry_status_callout(&self, cx: &mut Context<Self>) -> Option<Callout> {
        let state = self.thread_retry_status.as_ref()?;

        if let Some(fallback_model) = acp_thread::refusal_fallback_model_from_meta(&state.meta) {
            return Some(
                Callout::new()
                    .icon(IconName::Warning)
                    .severity(Severity::Warning)
                    .title(state.last_error.clone())
                    .description(format!("正在使用 {fallback_model} 重试"))
                    .dismiss_action(
                        IconButton::new("dismiss-refusal-fallback", IconName::Close)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("关闭"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.thread_retry_status = None;
                                cx.notify();
                            })),
                    ),
            );
        }

        let next_attempt_in = state
            .duration
            .saturating_sub(Instant::now().saturating_duration_since(state.started_at));
        if next_attempt_in.is_zero() {
            return None;
        }

        let next_attempt_in_secs = next_attempt_in.as_secs() + 1;

        let retry_message = if state.max_attempts == 1 {
            if next_attempt_in_secs == 1 {
                "正在重试。1 秒后进行下一次尝试。".to_string()
            } else {
                format!("正在重试。{next_attempt_in_secs} 秒后进行下一次尝试。")
            }
        } else if next_attempt_in_secs == 1 {
            format!(
                "正在重试。1 秒后进行下一次尝试(第 {} 次,共 {} 次)。",
                state.attempt, state.max_attempts,
            )
        } else {
            format!(
                "正在重试。{next_attempt_in_secs} 秒后进行下一次尝试(第 {} 次,共 {} 次)。",
                state.attempt, state.max_attempts,
            )
        };

        Some(
            Callout::new()
                .border_position(self.callout_border_position())
                .icon(IconName::Warning)
                .severity(Severity::Warning)
                .title(state.last_error.clone())
                .description(retry_message),
        )
    }

    fn activity_bar_bg(&self, cx: &Context<Self>) -> Hsla {
        Self::chat_surface_bg(cx)
    }

    /// The composer and the cards docked above it (activity bar, elicitation tray) share this
    /// width so their edges line up.
    pub(crate) fn composer_max_width(cx: &App) -> Option<Pixels> {
        AgentSettings::get_global(cx)
            .max_content_width
            .map(|max_width| max_width.min(px(770.)))
    }
    pub(crate) fn card_border_color(cx: &App) -> Hsla {
        cx.theme().colors().editor_foreground.opacity(0.16)
    }

    pub(crate) fn card_emphasized_border_color(cx: &App) -> Hsla {
        cx.theme().colors().editor_foreground.opacity(0.24)
    }

    // The composer is tuned separately from the shared card stroke so either can change without affecting the other.
    fn composer_border_color(cx: &App) -> Hsla {
        cx.theme().colors().editor_foreground.opacity(0.16)
    }

    fn composer_focused_border_color(cx: &App) -> Hsla {
        cx.theme().colors().editor_foreground.opacity(0.26)
    }

    /// Shared surface for the composer, sent user messages and the tray above the composer.
    /// Light themes raise it onto the elevated surface; dark themes sink it below the editor.
    pub(crate) fn chat_surface_bg(cx: &App) -> Hsla {
        let colors = cx.theme().colors();
        if cx.theme().appearance().is_light() {
            colors.elevated_surface_background
        } else {
            colors.editor_background.blend(gpui::black().opacity(0.3))
        }
    }

    pub fn render_activity_bar(
        &self,
        window: &mut Window,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let thread = self.thread.read(cx);
        let action_log = thread.action_log();
        let changed_files = action_log.read(cx).changed_files(cx);
        let plan = thread.plan().filter(|plan| !plan.is_empty(cx));
        let has_plan = plan.is_some();
        let queue_is_empty = !self.has_queued_messages();
        // A finished goal stays shown until it is removed or replaced, like `/goal`.
        let goal = self
            .as_native_thread(cx)
            .and_then(|native_thread| native_thread.read(cx).goal().cloned());

        let awaiting_permission = self
            .render_main_agent_awaiting_permission(window, cx)
            .or_else(|| self.render_subagents_awaiting_permission(cx));
        let generic_permissions = self.render_generic_permissions(cx);
        let awaiting_permission = match (generic_permissions, awaiting_permission) {
            (Some(generic), Some(legacy)) => Some(
                v_flex()
                    .child(generic)
                    .child(Divider::horizontal().color(DividerColor::Border))
                    .child(legacy)
                    .into_any(),
            ),
            (generic, legacy) => generic.or(legacy),
        };
        let has_awaiting_permission = awaiting_permission.is_some();

        if changed_files.is_empty()
            && !has_plan
            && queue_is_empty
            && !has_awaiting_permission
            && goal.is_none()
        {
            return None;
        }
        let goal_has_section_above =
            has_awaiting_permission || has_plan || !changed_files.is_empty() || !queue_is_empty;

        // Temporarily always enable ACP edit controls. This is temporary, to lessen the
        // impact of a nasty bug that causes them to sometimes be disabled when they shouldn't
        // be, which blocks you from being able to accept or reject edits. This switches the
        // bug to be that sometimes it's enabled when it shouldn't be, which at least doesn't
        // block you from using the panel.
        let pending_edits = false;

        let plan_expanded = self.plan_expanded;
        let edits_expanded = self.edits_expanded;
        let queue_expanded = self.queue_expanded;

        let composer_max_width = Self::composer_max_width(cx);

        h_flex()
            .w_full()
            .px_4()
            .justify_center()
            .child(
                v_flex()
                    .when_some(composer_max_width, |this, max_w| this.flex_basis(max_w))
                    .when(composer_max_width.is_none(), |this| this.w_full())
                    .flex_shrink_1()
                    .flex_grow_0()
                    .max_w_full()
                    // Inset equally on both sides so the bar reads narrower than the composer below.
                    .px_3()
                    .child(
                        v_flex()
                            .w_full()
                            .bg(self.activity_bar_bg(cx))
                            .border_1()
                            .border_b_0()
                            .border_color(Self::card_border_color(cx))
                            .rounded_t(px(10.))
                            .overflow_hidden()
                            .when_some(awaiting_permission, |this, element| this.child(element))
                            .when(
                                has_awaiting_permission
                                    && (has_plan || !changed_files.is_empty() || !queue_is_empty),
                                |this| this.child(Divider::horizontal()),
                            )
                            .when_some(plan, |this, plan| {
                                this.child(self.render_plan_summary(plan, window, cx))
                                    .when(plan_expanded, |parent| {
                                        parent.child(self.render_plan_body(plan, window, cx))
                                    })
                            })
                            .when(has_plan && !changed_files.is_empty(), |this| {
                                this.child(Divider::horizontal())
                            })
                            .when(
                                !changed_files.is_empty() && thread.parent_session_id().is_none(),
                                |this| {
                                    this.child(self.render_edits_summary(
                                        &changed_files,
                                        edits_expanded,
                                        pending_edits,
                                        cx,
                                    ))
                                    .when(
                                        edits_expanded,
                                        |parent| {
                                            parent.child(self.render_edited_files(
                                                action_log,
                                                &changed_files,
                                                pending_edits,
                                                cx,
                                            ))
                                        },
                                    )
                                },
                            )
                            .when(!queue_is_empty, |this| {
                                this.when(has_plan || !changed_files.is_empty(), |this| {
                                    this.child(Divider::horizontal())
                                })
                                .child(self.render_message_queue_summary(window, cx))
                                .when(queue_expanded, |parent| {
                                    parent.child(self.render_message_queue_entries(window, cx))
                                })
                            })
                            .when_some(goal, |this, goal| {
                                this.when(goal_has_section_above, |this| {
                                    this.child(Divider::horizontal())
                                })
                                .child(self.render_goal_summary(&goal, cx))
                                .when(self.goal_expanded, |parent| {
                                    parent.child(self.render_goal_body(&goal, cx))
                                })
                            }),
                    ),
            )
            .into_any()
            .into()
    }

    fn render_edited_files(
        &self,
        action_log: &Entity<ActionLog>,
        changed_files: &[action_log::ChangedFileSummary],
        pending_edits: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        // Opaque so the hover buttons can cover the file label underneath.
        let row_hover_bg = self
            .activity_bar_bg(cx)
            .blend(cx.theme().colors().element_hover);

        let path_style = self
            .project
            .read_with(cx, |project, cx| project.path_style(cx))
            .unwrap_or_else(|_| util::paths::PathStyle::local());
        let separator = path_style.primary_separator();

        // Sort edited files alphabetically for consistency with Git diff view
        let mut sorted_files: Vec<_> = changed_files.iter().collect();
        sorted_files.sort_by_key(|file| file.sort_key());

        v_flex()
            .id("edited_files_list")
            .max_h_40()
            .overflow_y_scroll()
            .child(
                v_flex().children(sorted_files.into_iter().enumerate().map(
                    |(index, file_summary)| {
                        let (file_name_str, parent_str, full_path, icon_path) =
                            if let Some(rel_path) = &file_summary.rel_path {
                                let name = rel_path
                                    .file_name()
                                    .map(str::to_string)
                                    .or_else(|| {
                                        file_summary
                                            .abs_path
                                            .as_ref()
                                            .map(|path| path.to_string_lossy().into_owned())
                                    });
                                let parent = rel_path.parent().and_then(|parent| {
                                    if parent.is_empty() {
                                        None
                                    } else {
                                        Some(format!(
                                            "{}{separator}",
                                            parent.display(path_style)
                                        ))
                                    }
                                });
                                let full = rel_path.display(path_style).to_string();
                                let icon = FileIcons::get_icon(rel_path.as_std_path(), cx);
                                (name, parent, full, icon)
                            } else if let Some(abs_path) = &file_summary.abs_path {
                                let name = abs_path
                                    .file_name()
                                    .map(|name| name.to_string_lossy().into_owned())
                                    .or_else(|| Some(abs_path.to_string_lossy().into_owned()));
                                let parent = abs_path.parent().and_then(|parent| {
                                    let s = parent.to_string_lossy();
                                    if s.is_empty() {
                                        None
                                    } else {
                                        Some(format!("{s}{separator}"))
                                    }
                                });
                                let full = abs_path.to_string_lossy().into_owned();
                                let icon = FileIcons::get_icon(abs_path, cx);
                                (name, parent, full, icon)
                            } else {
                                (None, None, String::new(), None)
                            };

                        let file_path = parent_str.map(|parent| {
                            Label::new(parent)
                                .color(Color::Placeholder)
                                .size(LabelSize::Small)
                        });
                        let file_name = file_name_str.map(|name| {
                            Label::new(name)
                                .size(LabelSize::Default)
                                .color(Color::Muted)
                                .ml_1()
                        });
                        let file_icon = icon_path
                            .map(Icon::from_path)
                            .map(|icon| icon.color(Color::Muted).size(IconSize::Small))
                            .unwrap_or_else(|| {
                                Icon::new(IconName::File)
                                    .color(Color::Muted)
                                    .size(IconSize::Small)
                            });

                        let file_stats = file_summary.diff_stats;

                        let buttons = self.render_edited_files_buttons(
                            index,
                            file_summary,
                            action_log,
                            pending_edits,
                            row_hover_bg,
                            cx,
                        );

                        h_flex()
                            .group("edited-code")
                            .id(("file-container", index))
                            .relative()
                            .min_w_0()
                            .min_h(px(28.))
                            .px_2()
                            .gap_2()
                            .justify_between()
                            .hover(|s| s.bg(row_hover_bg))
                            .child(
                                h_flex()
                                    .id(("file-name-path", index))
                                    .cursor_pointer()
                                    .pr_0p5()
                                    .gap_0p5()
                                    .child(file_icon)
                                    .children(file_name)
                                    .children(file_path)
                                    .child(
                                        DiffStat::new(
                                            "file",
                                            file_stats.lines_added as usize,
                                            file_stats.lines_removed as usize,
                                        )
                                        .label_size(LabelSize::Small),
                                    )
                                    .tooltip({
                                        move |_, cx| {
                                            Tooltip::with_meta(
                                                "转到文件",
                                                None,
                                                full_path.clone(),
                                                cx,
                                            )
                                        }
                                    })
                                    .on_click({
                                        let file_summary = file_summary.clone();
                                        cx.listener(move |this, _, window, cx| {
                                            this.open_edited_file(&file_summary, window, cx);
                                        })
                                    }),
                            )
                            .child(buttons)
                    },
                )),
            )
            .into_any_element()
    }

    fn render_edited_files_buttons(
        &self,
        index: usize,
        file_summary: &action_log::ChangedFileSummary,
        action_log: &Entity<ActionLog>,
        pending_edits: bool,
        editor_bg_color: Hsla,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        h_flex()
            .id("edited-buttons-container")
            .visible_on_hover("edited-code")
            .absolute()
            .right_0()
            .px_1()
            .gap_1()
            .bg(editor_bg_color)
            .on_hover(cx.listener(move |this, is_hovered, _window, cx| {
                if *is_hovered {
                    this.hovered_edited_file_buttons = Some(index);
                } else if this.hovered_edited_file_buttons == Some(index) {
                    this.hovered_edited_file_buttons = None;
                }
                cx.notify();
            }))
            .child(
                Button::new("review", "审查")
                    .label_size(LabelSize::Default)
                    .on_click({
                        let file_summary = file_summary.clone();
                        cx.listener(move |this, _, window, cx| {
                            this.open_edited_file(&file_summary, window, cx);
                        })
                    }),
            )
            .child(
                Button::new(("reject-file", index), "拒绝")
                    .label_size(LabelSize::Default)
                    .color(Color::Error)
                    .disabled(pending_edits)
                    .on_click({
                        let source = file_summary.source.clone();
                        let action_log = action_log.clone();
                        let workspace = self.workspace.clone();
                        move |_, _, cx| match &source {
                            action_log::ChangedFileSource::Disk { abs_path, .. } => {
                                let abs_path = abs_path.clone();
                                let action_log_for_toast = action_log.clone();
                                let workspace = workspace.clone();
                                let task = action_log.update(cx, |action_log, cx| {
                                    action_log.reject_file(&abs_path, cx)
                                });
                                cx.spawn(async move |cx| {
                                    if task.await.log_err().is_some()
                                        && let Some(workspace) = workspace.upgrade()
                                    {
                                        workspace.update(cx, |workspace, cx| {
                                            crate::ui::show_undo_reject_toast(
                                                workspace,
                                                action_log_for_toast,
                                                cx,
                                            );
                                        });
                                    }
                                })
                                .detach();
                            }
                            action_log::ChangedFileSource::Buffer { buffer } => {
                                action_log.update(cx, |action_log, cx| {
                                    action_log
                                        .reject_edits_in_ranges(
                                            buffer.clone(),
                                            vec![Anchor::min_max_range_for_buffer(
                                                buffer.read(cx).remote_id(),
                                            )],
                                            cx,
                                        )
                                        .0
                                        .detach_and_log_err(cx);
                                });
                            }
                        }
                    }),
            )
            .child(
                Button::new(("keep-file", index), "保留")
                    .label_size(LabelSize::Default)
                    .color(Color::Success)
                    .disabled(pending_edits)
                    .on_click({
                        let source = file_summary.source.clone();
                        let action_log = action_log.clone();
                        move |_, _, cx| match &source {
                            action_log::ChangedFileSource::Disk { abs_path, .. } => {
                                action_log.update(cx, |action_log, cx| {
                                    action_log.keep_file(abs_path, cx);
                                });
                            }
                            action_log::ChangedFileSource::Buffer { buffer } => {
                                action_log.update(cx, |action_log, cx| {
                                    action_log.keep_edits_in_range(
                                        buffer.clone(),
                                        Anchor::min_max_range_for_buffer(
                                            buffer.read(cx).remote_id(),
                                        ),
                                        cx,
                                    );
                                });
                            }
                        }
                    }),
            )
    }

    fn collect_subagent_items_for_sessions(
        entries: &[AgentThreadEntry],
        awaiting_session_ids: &[acp_v2::SessionId],
        cx: &App,
    ) -> Vec<(SharedString, usize, Option<acp_v2::SessionId>)> {
        let mut tool_calls_by_session = HashMap::default();
        for (entry_ix, entry) in entries.iter().enumerate() {
            let AgentThreadEntry::ToolCall(tool_call) = entry else { continue };
            if let Some(info) = &tool_call.subagent_session_info {
                let label = tool_call.label.read(cx).source().to_string();
                let label = if label.is_empty() { SharedString::from("子代理") } else { label.into() };
                tool_calls_by_session.insert(&info.session_id, (label, entry_ix, None));
            }
            for item in &tool_call.subagent_batch {
                if let Some(info) = &item.session_info {
                    // Sibling cards share a list entry, so scrolling alone cannot select one.
                    tool_calls_by_session.insert(
                        &info.session_id,
                        (item.label.clone().into(), entry_ix, Some(info.session_id.clone())),
                    );
                }
            }
        }

        awaiting_session_ids
            .iter()
            .filter_map(|session_id| tool_calls_by_session.get(session_id).cloned())
            .collect()
    }

    fn sync_tool_permissions(&mut self, cx: &mut Context<Self>) {
        // The request is already gone when its response arrives, but its row can rejoin a group.
        let pending = Self::pending_tool_entries(self.thread.read(cx));
        let affected = self
            .permission_tool_entries
            .union(&pending)
            .copied()
            .collect::<Vec<_>>();
        self.permission_tool_entries = pending;
        self.remeasure_changed_entries(&affected, cx);
        self.tail_activity.update(cx, |tail, cx| {
            for index in affected {
                if tail.turn.is_some_and(|(_, start)| index >= start) {
                    tail.update_tool(index, cx);
                }
            }
        });
        self.refresh_confirmation_rows(cx);
    }

    fn refresh_confirmation_rows(&self, cx: &mut Context<Self>) {
        // An unanchored request also opens the live group or hides the bottom controls.
        if let Some((_, turn)) = self.turn_layouts.last_key_value()
            && let Some(group) = turn.groups.last().filter(|group| turn.is_live_group(group))
        {
            self.list_state
                .remeasure_items(group.start.0..group.end.0 + 1);
        }
        let thread = self.thread.read(cx);
        if thread.status() != ThreadStatus::Generating
            && let Some(last) = thread.entries().len().checked_sub(1)
        {
            self.list_state.remeasure_items(last..last + 1);
        }
        let view = cx.entity_id();
        cx.notify_presentation_only(view);
    }

    fn pending_tool_entries(thread: &AcpThread) -> BTreeSet<usize> {
        thread
            .pending_permission_requests()
            .filter_map(|request| {
                let (index, _) = if let Some(id) = request.legacy_tool_call_id() {
                    thread.tool_call(id)?
                } else {
                    Self::permission_tool_call(thread, request.generic_request()?)?
                };
                Some(index)
            })
            .collect()
    }

    fn permission_tool_id<'a>(
        thread: &AcpThread,
        request: &'a acp_v2::RequestPermissionRequest,
    ) -> Option<&'a acp_v2::ToolCallId> {
        if &request.session_id != thread.session_id() {
            return None;
        }
        let acp_v2::RequestPermissionSubject::ToolCall(subject) = request.subject.as_ref()? else {
            return None;
        };
        Some(&subject.tool_call.tool_call_id)
    }

    fn permission_tool_call<'a>(
        thread: &'a AcpThread,
        request: &acp_v2::RequestPermissionRequest,
    ) -> Option<(usize, &'a ToolCall)> {
        thread.tool_call(Self::permission_tool_id(thread, request)?)
    }

    fn render_generic_tool_permissions(
        &self,
        active_session_id: &acp_v2::SessionId,
        tool_call: &ToolCall,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        // Embedded child rows keep their session-labelled prompt in the parent permission area.
        if self.transcript_only(cx) || active_session_id != &self.session_id {
            return None;
        }
        let thread = self.thread.read(cx);
        let cards = thread
            .pending_permission_requests()
            .filter_map(|permission| {
                let request = permission.generic_request()?;
                (Self::permission_tool_id(thread, request)? == &tool_call.id).then(|| {
                    self.render_generic_permission_card(
                        self.session_id.clone(),
                        permission.id,
                        request,
                        None,
                        cx,
                    )
                })
            })
            .collect::<Vec<_>>();
        if cards.is_empty() {
            return None;
        }
        Some(
            v_flex()
                .id("generic-tool-permissions")
                .max_h(px(320.0))
                .overflow_y_scroll()
                .children(cards)
                .into_any(),
        )
    }

    fn render_generic_permissions(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let conversation = self.conversation.read(cx);
        let mut cards = Vec::new();
        for (session_id, request_ids) in &conversation.permission_requests {
            if self.is_subagent() && session_id != &self.session_id {
                continue;
            }
            let Some(thread) = conversation.threads.get(session_id) else {
                continue;
            };
            let thread = thread.read(cx);
            for request_id in request_ids {
                let Some(request) = thread
                    .permission_request(*request_id)
                    .and_then(PermissionRequest::generic_request)
                else {
                    continue;
                };
                if session_id == &self.session_id
                    && Self::permission_tool_call(thread, request).is_some()
                {
                    continue;
                }
                let source = if session_id == &self.session_id {
                    None
                } else {
                    Some(format!("子代理: {} ({session_id})", subagent_label(thread)))
                };
                cards.push(self.render_generic_permission_card(
                    session_id.clone(),
                    *request_id,
                    request,
                    source,
                    cx,
                ));
            }
        }
        if cards.is_empty() {
            return None;
        }
        Some(
            v_flex()
                .id("generic-permissions")
                .debug_selector(|| "standalone-generic-permissions".to_string())
                .max_h(px(320.0))
                .overflow_y_scroll()
                .children(cards)
                .into_any(),
        )
    }

    pub(super) fn render_generic_permission_card(
        &self,
        session_id: acp_v2::SessionId,
        request_id: PermissionRequestId,
        request: &acp_v2::RequestPermissionRequest,
        source: Option<String>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let subject = match &request.subject {
            Some(acp_v2::RequestPermissionSubject::Command(command)) => Some(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .debug_selector(|| {
                                format!("generic-permission-command-{}", command.command)
                            })
                            .child(command.command.clone()),
                    )
                    .child(format!("工作目录: {}", command.cwd.0.display())),
            ),
            Some(acp_v2::RequestPermissionSubject::ToolCall(_)) => None,
            Some(acp_v2::RequestPermissionSubject::Other(subject)) => Some(
                v_flex()
                    .debug_selector(|| format!("generic-permission-unknown-{}", subject.type_))
                    .child(format!("未知权限主体: {}", subject.type_)),
            ),
            Some(_) => Some(v_flex().child("未知权限主体")),
            None => None,
        };
        v_flex()
            .id(format!("generic-permission-{request_id:?}"))
            .debug_selector(|| format!("generic-permission-{request_id:?}"))
            .p_2()
            .gap_2()
            .w_full()
            .min_w_0()
            .text_ui_sm(cx)
            .children(source.map(|source| {
                div()
                    .debug_selector(|| format!("generic-permission-source-{session_id}"))
                    .text_color(cx.theme().colors().text_muted)
                    .child(source)
            }))
            .child(
                div()
                    .debug_selector(|| format!("generic-permission-title-{}", request.title))
                    .child(request.title.clone()),
            )
            .children(request.description.as_ref().map(|description| {
                div()
                    .debug_selector(|| format!("generic-permission-description-{description}"))
                    .child(markdown::MarkdownLabel(description.into()))
            }))
            .children(subject)
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .flex_wrap()
                    .children(request.options.iter().map(|option| {
                        let option_id = option.option_id.clone();
                        let session_id = session_id.clone();
                        div()
                            .min_w_0()
                            .max_w_full()
                            .debug_selector(|| {
                                format!("generic-permission-option-{request_id:?}-{option_id}")
                            })
                            .child(
                                Button::new(
                                    format!("generic-permission-option-{request_id:?}-{option_id}"),
                                    option.name.clone(),
                                )
                                .label_size(LabelSize::Small)
                                .full_width()
                                .truncate(true)
                                .tooltip(Tooltip::text(option.name.clone()))
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.conversation.update(cx, |conversation, cx| {
                                            conversation.select_permission_option(
                                                &session_id,
                                                request_id,
                                                option_id.clone(),
                                                cx,
                                            );
                                        });
                                        cx.notify();
                                    },
                                )),
                            )
                    }))
                    .child(
                        div()
                            .debug_selector(|| format!("generic-permission-cancel-{request_id:?}"))
                            .child(
                                Button::new(
                                    format!("generic-permission-cancel-{request_id:?}"),
                                    "取消",
                                )
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.conversation.update(cx, |conversation, cx| {
                                            conversation.cancel_permission_request(
                                                &session_id,
                                                request_id,
                                                cx,
                                            );
                                        });
                                        cx.notify();
                                    },
                                )),
                            ),
                    ),
            )
            .into_any()
    }

    fn render_subagents_awaiting_permission(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let awaiting = self.conversation.read(cx).subagents_awaiting_permission(cx);

        if awaiting.is_empty() {
            return None;
        }

        let awaiting_session_ids: Vec<_> = awaiting
            .iter()
            .map(|(session_id, _)| session_id.clone())
            .collect();

        let thread = self.thread.read(cx);
        let entries = thread.entries();
        let subagent_items =
            Self::collect_subagent_items_for_sessions(entries, &awaiting_session_ids, cx);

        if subagent_items.is_empty() {
            return None;
        }

        let item_count = subagent_items.len();

        Some(
            v_flex()
                .child(
                    h_flex()
                        .py_1()
                        .px_2()
                        .w_full()
                        .gap_1()
                        .border_b_1()
                        .border_color(cx.theme().colors().border)
                        .child(
                            Label::new("等待授权的子代理:")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .child(Label::new(item_count.to_string()).size(LabelSize::Small)),
                )
                .child(
                    v_flex().children(subagent_items.into_iter().enumerate().map(
                        |(ix, (label, entry_ix, batch_session))| {
                            let is_last = ix == item_count - 1;
                            let group = format!("group-{entry_ix}-{ix}");

                            h_flex()
                                .cursor_pointer()
                                .id(format!("subagent-permission-{entry_ix}-{ix}"))
                                .when_some(batch_session.as_ref(), |row, session_id| {
                                    row.debug_selector(|| format!("subagent-permission-{session_id}"))
                                })
                                .group(&group)
                                .p_1()
                                .pl_2()
                                .min_w_0()
                                .w_full()
                                .gap_1()
                                .justify_between()
                                .bg(cx.theme().colors().editor_background)
                                .hover(|s| s.bg(cx.theme().colors().element_hover))
                                .when(!is_last, |this| {
                                    this.border_b_1().border_color(cx.theme().colors().border)
                                })
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .child(
                                            Icon::new(IconName::Circle)
                                                .size(IconSize::XSmall)
                                                .color(Color::Warning),
                                        )
                                        .child(
                                            Label::new(label)
                                                .size(LabelSize::Small)
                                                .color(Color::Muted)
                                                .truncate(),
                                        ),
                                )
                                .child(
                                    div().visible_on_hover(&group).child(
                                        Label::new(if batch_session.is_some() {
                                            "打开子代理"
                                        } else {
                                            "滚动到子代理"
                                        })
                                            .size(LabelSize::Small)
                                            .color(Color::Muted)
                                            .truncate(),
                                    ),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if let Some(session_id) = &batch_session {
                                        this.server_view.update(cx, |view, cx| {
                                            view.navigate_to_thread(session_id, None, window, cx);
                                        }).log_err();
                                        return;
                                    }
                                    this.list_state.scroll_to(ListOffset {
                                        item_ix: entry_ix,
                                        offset_in_item: px(0.0),
                                    });
                                    cx.notify();
                                }))
                        },
                    )),
                )
                .into_any(),
        )
    }

    pub(crate) fn render_main_agent_awaiting_permission(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let active_session_id = self.thread.read(cx).session_id().clone();
        let conversation = self.conversation.read(cx);
        let thread = self.thread.read(cx);
        let request =
            conversation.pending_permission_request_for_session(&active_session_id, cx)?;
        let (entry_ix, tool_call) = if let Some(request) = request.generic_request() {
            Self::permission_tool_call(thread, request)?
        } else {
            if self.is_subagent() {
                return None;
            }
            let tool_call_id =
                conversation.pending_tool_call_for_session(&active_session_id, cx)?;
            thread.tool_call(&tool_call_id)?
        };
        let pending_count = conversation
            .permission_requests
            .get(&active_session_id)?
            .iter()
            .filter_map(|id| thread.permission_request(*id))
            .filter(|request| {
                request.legacy_tool_call_id().is_some()
                    || request.generic_request().is_some_and(|request| {
                        Self::permission_tool_call(thread, request).is_some()
                    })
            })
            .count();

        let scroll_icon = if self.list_state.item_is_above_viewport(entry_ix)? {
            IconName::ArrowUp
        } else if self.list_state.item_is_below_viewport(entry_ix)? {
            IconName::ArrowDown
        } else {
            return None;
        };

        let focus_handle = self.focus_handle(cx);

        let card = self.render_any_tool_call(
            &active_session_id,
            entry_ix,
            tool_call,
            &focus_handle,
            ToolCallLayout::Floating,
            true,
            window,
            cx,
        );

        let label: SharedString = if pending_count > 1 {
            format!("等待确认 ({pending_count})").into()
        } else {
            "等待确认".into()
        };

        let header = h_flex()
            .p_1p5()
            .pl_2()
            .w_full()
            .gap_1p5()
            .justify_between()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                h_flex()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .w_2()
                            .justify_center()
                            .child(GeneratingSpinnerElement::new(SpinnerVariant::Sand)),
                    )
                    .child(Label::new(label).size(LabelSize::Small).color(Color::Muted)),
            )
            .child(
                Button::new("main-agent-permission-scroll-to", "滚动")
                    .label_size(LabelSize::Small)
                    .end_icon(
                        Icon::new(scroll_icon)
                            .size(IconSize::XSmall)
                            .color(Color::Default),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.list_state.scroll_to(ListOffset {
                            item_ix: entry_ix,
                            offset_in_item: px(0.0),
                        });
                        cx.notify();
                    })),
            );

        Some(v_flex().child(header).child(card).into_any())
    }

    fn render_message_queue_summary(
        &self,
        _window: &mut Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let queue_count = self.message_queue.len();
        let title: SharedString = if queue_count == 1 {
            "1 条已排队消息".into()
        } else {
            format!("{} 条已排队消息", queue_count).into()
        };

        h_flex()
            .min_h(px(30.))
            .px_1p5()
            .w_full()
            .gap_1()
            .justify_between()
            .when(self.queue_expanded, |this| {
                this.border_b_1()
                    .border_color(cx.theme().colors().border_variant)
            })
            .child(
                h_flex()
                    .id("queue_summary")
                    .gap_1()
                    .child(Disclosure::new("queue_disclosure", self.queue_expanded))
                    .child(Label::new(title).size(LabelSize::Small).color(Color::Muted))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.queue_expanded = !this.queue_expanded;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("clear_queue", "全部清除")
                    .label_size(LabelSize::Small)
                    .key_binding(
                        KeyBinding::for_action(&ClearMessageQueue, cx)
                            .map(|kb| kb.size(rems_from_px(12_f32))),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.clear_queue(cx);
                    })),
            )
            .into_any_element()
    }

    fn clear_queue(&mut self, cx: &mut Context<Self>) {
        self.message_queue.clear();
        self.sync_queue_flag_to_native_thread(cx);
        cx.notify();
    }

    fn render_plan_summary(
        &self,
        plan: &Plan,
        window: &mut Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let plan_expanded = self.plan_expanded;
        let plan_path = match &plan.content {
            PlanContent::Markdown { path, .. } => path.clone(),
            PlanContent::Items(_) => None,
        };

        let title = match &plan.content {
            PlanContent::Items(_) => self.render_plan_items_title(plan, window, cx),
            PlanContent::Markdown { markdown, .. } => {
                let heading = markdown_plan_heading_in_chunks(markdown.read(cx).source_chunks());
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .child(Label::new("计划").color(Color::Muted))
                    .when_some(heading, |this, heading| {
                        this.child(
                            Label::new(heading)
                                .color(Color::Muted)
                                .truncate(),
                        )
                    })
            }
        };

        h_flex()
            .id("plan_summary")
            .debug_selector(|| "plan_summary".into())
            .min_h(px(30.))
            .px_1p5()
            .w_full()
            .gap_1()
            .when(plan_expanded, |this| {
                this.border_b_1()
                    .border_color(cx.theme().colors().border_variant)
            })
            .child(Disclosure::new("plan_disclosure", plan_expanded))
            .child(title.flex_1())
            .when_some(plan_path, |this, path| {
                this.child(
                    IconButton::new("open-plan-file", IconName::ArrowUpRight)
                        .icon_size(IconSize::XSmall)
                        .shape(ui::IconButtonShape::Square)
                        .tooltip(Tooltip::text("打开计划文件"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_plan_file(path.clone(), window, cx);
                            cx.stop_propagation();
                        })),
                )
            })
            .child(
                IconButton::new("dismiss-plan", IconName::Close)
                    .icon_size(IconSize::XSmall)
                    .shape(ui::IconButtonShape::Square)
                    .tooltip(Tooltip::text("清除计划"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.thread.update(cx, |thread, cx| thread.clear_plan(cx));
                        cx.stop_propagation();
                    })),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.plan_expanded = !this.plan_expanded;
                cx.notify();
            }))
            .into_any_element()
    }

    fn open_plan_file(&self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let project_path = self
            .project
            .upgrade()
            .and_then(|project| project.read(cx).find_project_path(&path, cx));
        let Some(open_task) = self
            .workspace
            .update(cx, |workspace, cx| {
                if let Some(project_path) = project_path {
                    workspace.open_path(project_path, None, true, window, cx)
                } else {
                    workspace.open_abs_path(
                        path,
                        OpenOptions {
                            focus: Some(true),
                            ..Default::default()
                        },
                        window,
                        cx,
                    )
                }
            })
            .log_err()
        else {
            return;
        };
        open_task.detach_and_log_err(cx);
    }

    fn is_goal_running(&self, goal: &agent::Goal, cx: &App) -> bool {
        goal.is_active() && self.thread.read(cx).foreground_activity() != ForegroundActivity::Idle
    }

    /// The status label, icon and color shared by the goal's summary and body.
    fn goal_status_style(&self, goal: &agent::Goal, cx: &App) -> (&'static str, IconName, Color) {
        if self.is_goal_running(goal, cx) {
            ("运行中", IconName::Crosshair, Color::Accent)
        } else if goal.is_paused() || goal.is_active() {
            ("已暂停", IconName::Crosshair, Color::Muted)
        } else if goal.is_achieved() {
            (goal.status_label(), IconName::TodoComplete, Color::Success)
        } else {
            (goal.status_label(), IconName::Warning, Color::Warning)
        }
    }

    fn render_goal_summary(&self, goal: &agent::Goal, cx: &Context<Self>) -> impl IntoElement {
        let goal_expanded = self.goal_expanded;
        let running = self.is_goal_running(goal, cx);
        let explicitly_paused = goal.is_paused();
        let paused = explicitly_paused || (goal.is_active() && !running);
        let (status, icon_name, status_color) = self.goal_status_style(goal, cx);
        let condition = goal.condition().lines().next().unwrap_or_default().to_string();
        let turns_evaluated = goal.turns_evaluated();

        let icon = Icon::new(icon_name).size(IconSize::Small).color(status_color);
        let icon = if running {
            icon.with_compositor_opacity_animation(
                "goal_running_icon",
                Duration::from_secs(2),
                pulsating_between(0.4, 1.0),
            )
            .into_any_element()
        } else {
            icon.into_any_element()
        };

        h_flex()
            .id("goal_summary")
            .min_h(px(30.))
            .px_1p5()
            .w_full()
            .gap_1p5()
            .when(goal_expanded, |this| {
                this.border_b_1()
                    .border_color(cx.theme().colors().border_variant)
            })
            .child(Disclosure::new("goal_disclosure", goal_expanded))
            .child(icon)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(Label::new("目标").color(Color::Muted))
                    // The expanded body shows the full condition.
                    .when(!goal_expanded, |this| {
                        this.child(Label::new(condition).truncate())
                    }),
            )
            .when(turns_evaluated > 0, |this| {
                this.child(
                    Label::new(format!("已评估 {turns_evaluated} 轮"))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .child(
                h_flex()
                    .id("goal_status")
                    .flex_none()
                    .px_1p5()
                    .rounded_full()
                    .bg(status_color.color(cx).opacity(0.12))
                    .child(
                        Label::new(status)
                            .size(LabelSize::XSmall)
                            .color(status_color),
                    )
                    .when(paused, |this| {
                        let tip = if explicitly_paused {
                            "目标已暂停（保留进度）；点击恢复或发送 `/goal resume` 继续"
                        } else {
                            "已停止自动继续，目标仍然有效；发送新消息或点击恢复后可继续评估"
                        };
                        this.tooltip(Tooltip::text(tip))
                    }),
            )
            .when(running, |this| {
                this.child(
                    IconButton::new("goal-pause", IconName::Stop)
                        .icon_size(IconSize::XSmall)
                        .shape(ui::IconButtonShape::Square)
                        .tooltip(move |_window, cx| {
                            Tooltip::with_meta("暂停目标", None, "保留进度并在当前工具结束后停止", cx)
                        })
                        .on_click(cx.listener(|this, _, window, cx| {
                            if let Some(native_thread) = this.as_native_thread(cx) {
                                native_thread.update(cx, |thread, cx| {
                                    thread.pause_goal(cx);
                                });
                            } else {
                                this.send_goal_command("pause", window, cx);
                            }
                            cx.stop_propagation();
                        })),
                )
            })
            .when(paused, |this| {
                this.child(
                    IconButton::new("goal-resume", IconName::PlayFilled)
                        .icon_size(IconSize::XSmall)
                        .shape(ui::IconButtonShape::Square)
                        .tooltip(Tooltip::text("恢复目标并继续评估"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.send_goal_command("resume", window, cx);
                            cx.stop_propagation();
                        })),
                )
            })
            .child(
                IconButton::new("goal-clear", IconName::Close)
                    .icon_size(IconSize::XSmall)
                    .shape(ui::IconButtonShape::Square)
                    .tooltip(move |_window, cx| {
                        if running {
                            Tooltip::with_meta("清除目标", None, "立即清除目标并在当前工具结束后停止", cx)
                        } else {
                            Tooltip::simple("清除目标", cx)
                        }
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        if let Some(native_thread) = this.as_native_thread(cx) {
                            native_thread.update(cx, |thread, cx| {
                                thread.clear_goal_immediately(cx);
                            });
                        } else {
                            this.send_goal_command("clear", window, cx);
                        }
                        cx.stop_propagation();
                    })),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.goal_expanded = !this.goal_expanded;
                cx.notify();
            }))
    }

    fn render_goal_body(&self, goal: &agent::Goal, cx: &Context<Self>) -> AnyElement {
        let (_, _, status_color) = self.goal_status_style(goal, cx);
        let status_hsla = status_color.color(cx);
        let running_for = goal.elapsed().map(|elapsed| {
            let (minutes, seconds) = (elapsed.as_secs() / 60, elapsed.as_secs() % 60);
            if minutes > 0 {
                format!("已运行 {minutes} 分 {seconds} 秒")
            } else {
                format!("已运行 {seconds} 秒")
            }
        });
        let total_tokens = goal.total_tokens();
        let cost_label = if total_tokens > 0 {
            Some(match goal.total_cost_usd() {
                Some(cost) => format!("累计 {total_tokens} tokens（约 ${cost:.2}）"),
                None => format!("累计 {total_tokens} tokens"),
            })
        } else {
            None
        };

        v_flex()
            .px_2()
            .py_1p5()
            .gap_1p5()
            .bg(self.activity_bar_bg(cx))
            .child(
                div()
                    .id("goal_condition")
                    .max_h_24()
                    .overflow_y_scroll()
                    .pl_2()
                    .border_l_2()
                    .border_color(status_hsla.opacity(0.6))
                    .child(Label::new(goal.condition().to_string()).size(LabelSize::Small)),
            )
            .when(running_for.is_some() || cost_label.is_some(), |this| {
                this.child(
                    h_flex()
                        .gap_2()
                        .when_some(running_for, |this, running_for| {
                            this.child(
                                h_flex()
                                    .gap_1()
                                    .child(
                                        Icon::new(IconName::Clock)
                                            .size(IconSize::XSmall)
                                            .color(Color::Muted),
                                    )
                                    .child(
                                        Label::new(running_for)
                                            .size(LabelSize::Small)
                                            .color(Color::Muted),
                                    ),
                            )
                        })
                        .when_some(cost_label, |this, cost_label| {
                            this.child(
                                Label::new(cost_label)
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                        }),
                )
            })
            .when_some(goal.reason(), |this, reason| {
                this.child(
                    v_flex()
                        .p_1p5()
                        .gap_0p5()
                        .rounded_md()
                        .border_1()
                        .border_color(status_hsla.opacity(0.25))
                        .bg(status_hsla.opacity(0.06))
                        .child(
                            h_flex()
                                .gap_1()
                                .child(
                                    Icon::new(IconName::Sparkle)
                                        .size(IconSize::XSmall)
                                        .color(status_color),
                                )
                                .child(
                                    Label::new("最近评估")
                                        .size(LabelSize::XSmall)
                                        .color(Color::Muted),
                                ),
                        )
                        .child(Label::new(reason.to_string()).size(LabelSize::Small)),
                )
            })
            .into_any_element()
    }

    /// Sends `/goal <arguments>` through the same path as a typed message,
    /// queueing it while a turn generates, without touching the user's draft.
    fn send_goal_command(&mut self, arguments: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_loading_contents {
            return;
        }
        let content = vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
            format!("/{} {arguments}", agent::GOAL_COMMAND_NAME),
        ))];
        cx.emit(AcpThreadViewEvent::Interacted);
        if self.thread.read(cx).status() == ThreadStatus::Generating {
            self.add_to_queue(content, Vec::new(), window, cx);
            return;
        }
        self.thread_error.take();
        self.editing_message.take();
        self.message_queue.resume();
        self.send_content(Task::ready(Ok(Some((content, Vec::new())))), false, window, cx);
    }

    fn render_plan_items_title(&self, plan: &Plan, window: &mut Window, cx: &Context<Self>) -> Div {
        let plan_expanded = self.plan_expanded;
        let stats = plan.stats();
        let stopped = self.thread.read(cx).foreground_activity() == ForegroundActivity::Idle;

        if let Some(entry) = stats.in_progress_entry
            && !plan_expanded
            && !stopped
        {
            h_flex()
                .cursor_default()
                .relative()
                .w_full()
                .gap_1()
                .truncate()
                .child(Label::new("当前:").color(Color::Muted))
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().colors().text_muted)
                        .line_clamp(1)
                        .child(MarkdownElement::new(
                            entry.content.clone(),
                            plan_label_markdown_style(&entry.source.status, window, cx),
                        )),
                )
                .when(stats.pending > 0, |this| {
                    this.child(
                        h_flex()
                            .absolute()
                            .top_0()
                            .right_0()
                            .h_full()
                            .child(div().min_w_8().h_full().bg(linear_gradient(
                                90.,
                                linear_color_stop(self.activity_bar_bg(cx), 1.),
                                linear_color_stop(self.activity_bar_bg(cx).opacity(0.2), 0.),
                            )))
                            .child(div().pr_0p5().bg(self.activity_bar_bg(cx)).child(
                                Label::new(format!("剩余 {}", stats.pending)).color(Color::Muted),
                            )),
                    )
                })
        } else {
            let status_label = plan_summary_label(&stats, plan.entries().len());

            h_flex()
                .debug_selector(|| format!("plan-status-{status_label}"))
                .w_full()
                .gap_1()
                .justify_between()
                .child(Label::new("计划").color(Color::Muted))
                .child(Label::new(status_label).color(Color::Muted).mr_1())
        }
    }

    fn render_plan_body(&self, plan: &Plan, window: &mut Window, cx: &Context<Self>) -> AnyElement {
        match &plan.content {
            PlanContent::Items(entries) => self
                .render_plan_entries(entries, window, cx)
                .into_any_element(),
            PlanContent::Markdown { markdown, .. } => v_flex()
                .id("plan_markdown")
                .max_h_64()
                .overflow_y_scroll()
                .px_2()
                .py_1()
                .bg(self.activity_bar_bg(cx))
                .text_xs()
                .child(MarkdownElement::new(
                    markdown.clone(),
                    MarkdownStyle::themed(MarkdownFont::Agent, window, cx),
                ))
                .into_any_element(),
        }
    }

    fn render_plan_entries(
        &self,
        entries: &[acp_thread::PlanEntry],
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        // A to-do still in progress after the agent stopped was interrupted.
        let stopped = self.thread.read(cx).foreground_activity() == ForegroundActivity::Idle;
        v_flex()
            .id("plan_items_list")
            .max_h_40()
            .overflow_y_scroll()
            .child(
                v_flex().children(entries.iter().enumerate().flat_map(|(index, entry)| {
                    let entry_bg = self.activity_bar_bg(cx);
                    let tooltip_text: SharedString =
                        entry.content.read(cx).source_chunks().concat().into();
                    let status = match &entry.source.status {
                        acp_v2::PlanEntryStatus::InProgress if stopped => {
                            acp_v2::PlanEntryStatus::Cancelled
                        }
                        status => status.clone(),
                    };
                    let (icon_name, icon_color) = match &status {
                        acp_v2::PlanEntryStatus::InProgress => {
                            (IconName::TodoProgress, Color::Accent)
                        }
                        acp_v2::PlanEntryStatus::Completed => {
                            (IconName::TodoComplete, Color::Success)
                        }
                        acp_v2::PlanEntryStatus::Cancelled => (IconName::Close, Color::Muted),
                        _ => (IconName::TodoPending, Color::Muted),
                    };
                    let icon = Icon::new(icon_name).size(IconSize::Small).color(icon_color);
                    let icon = if matches!(status, acp_v2::PlanEntryStatus::InProgress) {
                        icon.with_rotate_animation(2).into_any_element()
                    } else {
                        icon.into_any_element()
                    };

                    Some(
                        h_flex()
                            .id(("plan_entry_row", index))
                            .debug_selector(|| format!("plan-entry-{index}-{icon_name:?}"))
                            .min_h(px(28.))
                            .px_2()
                            .gap_2()
                            .justify_between()
                            .relative()
                            .overflow_hidden()
                            .child(
                                h_flex()
                                    .id(("plan_entry", index))
                                    .gap_1p5()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(cx.theme().colors().text_muted)
                                    .child(icon)
                                    .child(MarkdownElement::new(
                                        entry.content.clone(),
                                        plan_label_markdown_style(&status, window, cx),
                                    )),
                            )
                            .child(div().absolute().top_0().right_0().h_full().w_8().bg(
                                linear_gradient(
                                    90.,
                                    linear_color_stop(entry_bg, 1.),
                                    linear_color_stop(entry_bg.opacity(0.), 0.),
                                ),
                            ))
                            .tooltip(Tooltip::text(tooltip_text)),
                    )
                })),
            )
            .into_any_element()
    }

    fn render_context_compaction(
        &self,
        entry_ix: usize,
        compaction: &acp_thread::ContextCompaction,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let is_compacting = compaction.is_in_progress();
        let summary = &compaction.summary;
        let error = compaction.error.clone();
        let has_details = summary.blocks().len() > 0 || error.is_some();
        let is_expanded = self
            .entry_view_state
            .read(cx)
            .is_compaction_expanded(entry_ix);
        let details = (is_expanded && has_details).then_some((summary, error));

        let id = format!("context-compaction-{entry_ix}");
        let header_label = match &compaction.status {
            acp_thread::ContextCompactionStatus::InProgress => "正在压缩上下文…",
            acp_thread::ContextCompactionStatus::Completed => "上下文已压缩",
            acp_thread::ContextCompactionStatus::Failed => "压缩失败",
            acp_thread::ContextCompactionStatus::Canceled => "压缩已取消",
            acp_thread::ContextCompactionStatus::Other(_) => "上下文压缩",
        };
        let chevron_end = if is_expanded {
            IconName::ChevronUp
        } else {
            IconName::ChevronDown
        };
        let header = h_flex()
            .gap_1()
            .w_full()
            .child(Divider::horizontal())
            .child(
                Button::new(id, header_label)
                    .label_size(LabelSize::Small)
                    .loading(is_compacting)
                    .disabled(!has_details)
                    .start_icon(
                        Icon::new(IconName::Compact)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .when(has_details, |this| {
                        this.end_icon(
                            Icon::new(chevron_end)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        )
                        .on_click(cx.listener(
                            move |this, _event: &ClickEvent, window, cx| {
                                this.toggle_compaction_expansion(entry_ix, window, cx);
                            },
                        ))
                    }),
            )
            .child(Divider::horizontal());

        div()
            .px_5()
            .w_full()
            .child(
                v_flex()
                    .pt_1p5()
                    .mb_1p5()
                    .gap_1p5()
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .rounded_sm()
                    .child(header)
                    .when_some(details, |this, (summary, error)| {
                        this.border_color(self.tool_card_border_color(cx))
                            .bg(Self::chat_surface_bg(cx))
                            .when(summary.blocks().len() > 0, |this| {
                                this.child(
                                    v_flex()
                                        .id(("compaction-summary", entry_ix))
                                        .p_2()
                                        .gap_2()
                                        .text_ui(cx)
                                        .children(summary.blocks().enumerate().map(
                                            |(content_ix, content)| {
                                                self.render_output_content_block(
                                                    entry_ix, content_ix, content, None, true,
                                                    window, cx,
                                                )
                                            },
                                        )),
                                )
                            })
                            .when_some(error, |this, error| {
                                let mut style =
                                    MarkdownStyle::themed(MarkdownFont::Agent, window, cx);
                                style.base_text_style.color = Color::Error.color(cx);
                                this.child(
                                    div()
                                        .id(("compaction-error", entry_ix))
                                        .p_2()
                                        .child(self.render_markdown(error, style, cx)),
                                )
                            })
                            .child(
                                h_flex()
                                    .border_t_1()
                                    .border_color(self.tool_card_border_color(cx))
                                    .child(
                                        IconButton::new(
                                            ("compaction-summary-collapse", entry_ix),
                                            IconName::ChevronUp,
                                        )
                                        .full_width()
                                        .on_click(
                                            cx.listener(
                                                move |this, _event: &ClickEvent, window, cx| {
                                                    this.entry_view_state.update(
                                                        cx,
                                                        |state, _cx| {
                                                            state.collapse_compaction(entry_ix);
                                                        },
                                                    );
                                                    this.refresh_thread_search(window, cx);
                                                    cx.notify();
                                                },
                                            ),
                                        ),
                                    ),
                            )
                    }),
            )
            .into_any()
    }

    pub(super) fn toggle_compaction_expansion(
        &mut self,
        entry_ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // If tail following is active and the entry is not yet expanded, we'll
        // want to anchor the list's scroll position, to prevent it from
        // automatically scrolling to the end of the compaction context element,
        // which would feel off, as we assume the user is trying to read it from
        // top to bottom.
        if self.list_state.is_following_tail()
            && !self
                .entry_view_state
                .read(cx)
                .is_compaction_expanded(entry_ix)
        {
            self.list_state.pause_following_tail();
        }

        self.entry_view_state.update(cx, |state, _cx| {
            state.toggle_compaction_expansion(entry_ix);
        });
        self.list_state.remeasure_items(entry_ix..entry_ix + 1);
        self.refresh_thread_search(window, cx);
        cx.notify();
    }

    fn render_edits_summary(
        &self,
        changed_files: &[action_log::ChangedFileSummary],
        expanded: bool,
        pending_edits: bool,
        cx: &Context<Self>,
    ) -> Div {
        const EDIT_NOT_READY_TOOLTIP_LABEL: &str = "等待文件编辑完成。";

        let focus_handle = self.focus_handle(cx);

        h_flex()
            .min_h(px(30.))
            .px_1p5()
            .justify_between()
            .flex_wrap()
            .when(expanded, |this| {
                this.border_b_1()
                    .border_color(cx.theme().colors().border_variant)
            })
            .child(
                h_flex()
                    .id("edits-container")
                    .cursor_pointer()
                    .gap_1()
                    .child(Disclosure::new("edits-disclosure", expanded))
                    .map(|this| {
                        if pending_edits {
                            this.child(ShimmerLabel {
                                id: "edit-label".into(),
                                text: format!(
                                    "正在编辑 {} {}…",
                                    changed_files.len(),
                                    if changed_files.len() == 1 {
                                        "file"
                                    } else {
                                        "files"
                                    }
                                )
                                .into(),
                                font_size: TextSize::Default.rems(cx),
                            })
                        } else {
                            let mut stats = DiffStats::default();
                            for file in changed_files {
                                stats.lines_added += file.diff_stats.lines_added;
                                stats.lines_removed += file.diff_stats.lines_removed;
                            }
                            let dot_divider = || {
                                Label::new("•")
                                    .size(LabelSize::Small)
                                    .color(Color::Disabled)
                            };

                            this.child(
                                Label::new("编辑")
                                    .size(LabelSize::Default)
                                    .color(Color::Muted),
                            )
                            .child(dot_divider())
                            .child(
                                Label::new(format!(
                                    "{} {}",
                                    changed_files.len(),
                                    if changed_files.len() == 1 {
                                        "file"
                                    } else {
                                        "files"
                                    }
                                ))
                                .size(LabelSize::Default)
                                .color(Color::Muted),
                            )
                            .child(dot_divider())
                            .child(
                                DiffStat::new(
                                    "total",
                                    stats.lines_added as usize,
                                    stats.lines_removed as usize,
                                )
                                .label_size(LabelSize::Default),
                            )
                        }
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.edits_expanded = !this.edits_expanded;
                        cx.notify();
                    })),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        IconButton::new("review-changes", IconName::ListTodo)
                            .icon_size(IconSize::Medium)
                            .tooltip({
                                let focus_handle = focus_handle.clone();
                                move |_window, cx| {
                                    Tooltip::for_action_in(
                                        "审查更改",
                                        &OpenAgentDiff,
                                        &focus_handle,
                                        cx,
                                    )
                                }
                            })
                            .on_click(cx.listener(|_, _, window, cx| {
                                window.dispatch_action(OpenAgentDiff.boxed_clone(), cx);
                            })),
                    )
                    .child(Divider::vertical().color(DividerColor::Border))
                    .child(
                        Button::new("reject-all-changes", "全部拒绝")
                            .label_size(LabelSize::Default)
                            .color(Color::Error)
                            .disabled(pending_edits)
                            .when(pending_edits, |this| {
                                this.tooltip(Tooltip::text(EDIT_NOT_READY_TOOLTIP_LABEL))
                            })
                            .key_binding(
                                KeyBinding::for_action_in(&RejectAll, &focus_handle, cx)
                                    .map(|kb| kb.size(rems_from_px(14_f32))),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.reject_all(&RejectAll, window, cx);
                            })),
                    )
                    .child(
                        Button::new("keep-all-changes", "全部保留")
                            .label_size(LabelSize::Default)
                            .color(Color::Success)
                            .disabled(pending_edits)
                            .when(pending_edits, |this| {
                                this.tooltip(Tooltip::text(EDIT_NOT_READY_TOOLTIP_LABEL))
                            })
                            .key_binding(
                                KeyBinding::for_action_in(&KeepAll, &focus_handle, cx)
                                    .map(|kb| kb.size(rems_from_px(14_f32))),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.keep_all(&KeepAll, window, cx);
                            })),
                    ),
            )
    }

    fn is_subagent_canceled_or_failed(&self, cx: &App) -> bool {
        let Some(parent_session_id) = self.parent_session_id.as_ref() else {
            return false;
        };

        // A subagent that reports its own state shows that. Otherwise, as for a native
        // subagent saved before it recorded outcomes, its outcome is its parent's tool call.
        let thread = self.thread.read(cx);
        if thread.subagent_association().is_some() && thread.has_received_session_state() {
            return SubagentCardState::from_acp_subagent(thread, None)
                .status
                .is_failed_or_canceled();
        }

        let my_session_id = thread.session_id().clone();

        self.server_view
            .upgrade()
            .and_then(|sv| sv.read(cx).thread_view(parent_session_id))
            .is_some_and(|parent_view| {
                parent_view
                    .read(cx)
                    .thread
                    .read(cx)
                    .tool_call_for_subagent(&my_session_id)
                    .is_some_and(|tool_call| {
                        let status = SubagentStatus::from_tool_call(tool_call, cx);
                        tool_call.batch_item_for_session(&my_session_id)
                            .map_or(status, |item| SubagentCardState::for_batch_item(item, Some(thread), status).status)
                            .is_failed_or_canceled()
                    })
            })
    }

    pub(crate) fn render_subagent_titlebar(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        if !self.is_subagent() {
            return None;
        }
        let thread = self.thread.clone();
        let is_done = thread.read(cx).status() == ThreadStatus::Idle;
        let is_canceled_or_failed = self.is_subagent_canceled_or_failed(cx);
        // An ACP subagent can only be cancelled when its parent advertises `cancel` for it.
        let can_stop = !is_done
            && thread
                .read(cx)
                .subagent_association()
                .is_none_or(|association| association.can_cancel);

        let max_content_width = AgentSettings::get_global(cx).max_content_width;

        let status_icon = if !is_done {
            SpinnerLabel::new()
                .size(LabelSize::Small)
                .into_any_element()
        } else if is_canceled_or_failed {
            Icon::new(IconName::Close)
                .size(IconSize::Small)
                .color(Color::Error)
                .into_any_element()
        } else {
            Icon::new(IconName::Check)
                .size(IconSize::Small)
                .color(Color::Success)
                .into_any_element()
        };

        Some(
            h_flex()
                .w_full()
                .h(Tab::container_height(cx))
                .border_b_1()
                .when(is_done && is_canceled_or_failed, |this| {
                    this.border_dashed()
                })
                .border_color(cx.theme().colors().border)
                .bg(cx.theme().colors().editor_background.opacity(0.2))
                .child(
                    h_flex()
                        .size_full()
                        .when_some(max_content_width, |this, max_w| this.max_w(max_w).mx_auto())
                        .pl_1p5()
                        .pr_1p5()
                        .flex_shrink_0()
                        .gap_1p5()
                        .child(h_flex().flex_none().w_4().justify_center().child(status_icon))
                        .child(div().flex_1().min_w_0().child(self.title_editor.clone()))
                        .when(can_stop, |this| {
                            this.child(
                                div()
                                    .debug_selector(|| "subagent-titlebar-stop".into())
                                    .child(
                                        IconButton::new("stop_subagent", IconName::Stop)
                                            .icon_size(IconSize::Small)
                                            .icon_color(Color::Error)
                                            .tooltip(Tooltip::text("停止子代理"))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.cancel_thread(&thread, cx).detach();
                                            })),
                                    ),
                            )
                        }),
                ),
        )
    }

    pub(crate) fn render_message_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.is_subagent() {
            return h_flex()
                .px_2()
                .py_1()
                .children(
                    self.config_options_view
                        .clone()
                        .filter(|view| view.read(cx).is_read_only()),
                )
                .into_any_element();
        }

        let target = team_input(self, cx);
        let team_label = target.as_ref().map(TeamInput::label);
        let focus_handle = self.message_editor.focus_handle(cx);
        let editor_bg_color = Self::chat_surface_bg(cx);
        let border_color = if focus_handle.contains_focused(window, cx) {
            Self::composer_focused_border_color(cx)
        } else {
            Self::composer_border_color(cx)
        };

        let editor_expanded = self.editor_expanded;
        let (expand_icon, expand_tooltip) = if editor_expanded {
            (IconName::Minimize, "最小化消息编辑器")
        } else {
            (IconName::Maximize, "展开消息编辑器")
        };

        let composer_max_width = Self::composer_max_width(cx);
        let has_messages = self.has_visible_conversation(cx);
        let fills_container = editor_expanded;
        let composer_is_read_only = self.message_editor.read(cx).editor().read(cx).read_only(cx);
        let discard_draft_button = (composer_is_read_only && !self.is_loading_contents).then(|| {
            div()
                .debug_selector(|| "discard-protected-draft".into())
                .child(
                    Button::new("discard-protected-draft", "丢弃草稿")
                        .label_size(LabelSize::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this._draft_resolve_task.take();
                            this.message_editor.update(cx, |editor, cx| {
                                editor.set_read_only(false, cx);
                                editor.set_message(Vec::new(), window, cx);
                            });
                            this.clear_thread_error(cx);
                        })),
                )
        });

        let view = cx.entity_id();
        let context_usage = self
            .context_usage_transition
            .update(
                self.context_usage.clone(),
                true,
                // The panel sits outside the list, so the list's retained rows stay valid.
                move |_, cx| cx.notify_presentation_only(view),
                window,
                cx,
            )
            .map(|(breakdown, cost_usd)| {
                let panel = super::context_usage_panel::ContextUsagePanel::new(
                    breakdown,
                    cost_usd,
                    cx.listener(|this, _, _, cx| {
                        this.context_usage = None;
                        cx.notify();
                    }),
                );
                self.context_usage_transition.render(panel, None, window)
            });
        let mcp_button_bounds = self
            .mcp_servers_panel
            .is_some()
            .then(|| Rc::new(Cell::new(None::<gpui::Bounds<Pixels>>)));
        let mcp_servers_panel = self
            .mcp_servers_panel_transition
            .update(
                self.mcp_servers_panel
                    .as_ref()
                    .map(|(panel, _)| panel.clone()),
                true,
                move |_, cx| cx.notify_presentation_only(view),
                window,
                cx,
            )
            .map(|panel| {
                let panel = div()
                    .when_some(mcp_button_bounds.clone(), |panel, button_bounds| {
                        panel.on_mouse_down_out(cx.listener(
                            move |this, event: &gpui::MouseDownEvent, _, cx| {
                                // If mouse-down closed the panel here, the button would reopen it.
                                if event.button == gpui::MouseButton::Left
                                    && button_bounds
                                        .get()
                                        .is_some_and(|bounds| bounds.contains(&event.position))
                                {
                                    return;
                                }
                                this.mcp_servers_panel = None;
                                cx.notify();
                            },
                        ))
                    })
                    .child(panel);
                self.mcp_servers_panel_transition.render(panel, None, window)
            });
        let quota_button = self.render_quota_trigger(window, cx);
        let mcp_button = div()
            .when_some(mcp_button_bounds, |button, button_bounds| {
                button.on_children_prepainted(move |bounds, _, _| {
                    button_bounds.set(bounds.first().copied());
                })
            })
            .child(self.render_mcp_button(cx));
        let team_button = self.render_team_button(has_messages, cx);

        h_flex()
            .px_4()
            .pb(px(10.))
            .justify_center()
            .on_action(cx.listener(Self::handle_message_editor_move_up))
            .map(|this| {
                if has_messages {
                    this.on_action(cx.listener(Self::expand_message_editor))
                        .when(editor_expanded, |this| this.h(vh(0.8, window)))
                } else {
                    this.pt_2()
                }
            })
            .child(
                // Same box as the thread rows, which inset their content equally on both sides.
                div()
                    .when_some(composer_max_width, |this, max_w| this.flex_basis(max_w))
                    .when(composer_max_width.is_none(), |this| this.w_full())
                    .flex_shrink_1()
                    .flex_grow_0()
                    .min_w_0()
                    .when(fills_container, |this| this.h_full())
                    .when(team_button.is_some(), |container| {
                        let composer_bounds = self.composer_bounds.clone();
                        let team_panel = self.team_panel.clone();
                        container.on_children_prepainted(move |bounds, window, _| {
                            let bounds = bounds.first().copied();
                            if composer_bounds.replace(bounds) != bounds && team_panel.is_deployed() {
                                window.request_animation_frame();
                            }
                        })
                    })
                    .child(
                        v_flex()
                            .relative()
                            .w_full()
                            .capture_action(cx.listener(Self::handle_message_editor_toggle_soft_wrap))
                            .min_w_0()
                            .when(fills_container, |this| this.h_full())
                            .children(
                                context_usage
                                    .into_iter()
                                    .chain(mcp_servers_panel)
                                    .map(|panel| {
                                    gpui::deferred(
                                        // Without messages the composer sits at the top of the
                                        // panel, so opening upward would be clipped.
                                        div()
                                            .absolute()
                                            .map(|this| {
                                                if has_messages {
                                                    this.bottom_full().mb_1()
                                                } else {
                                                    this.top_full().mt_1()
                                                }
                                            })
                                            .left_0()
                                            .right_0()
                                            .child(panel),
                                    )
                                },
                            ))
                            .rounded(px(10.))
                            .border_1()
                            .border_color(border_color)
                            .bg(editor_bg_color)
                            .px_3()
                            .pt_2()
                            .pb(px(10.))
                            .flex_shrink_1()
                            .flex_grow_0()
                            .justify_between()
                            .gap_4()
                            .child(
                                v_flex()
                                    .relative()
                                    .w_full()
                                    .min_h_0()
                                    .when(fills_container, |this| this.flex_1())
                                    .pt_1()
                                    .pr_2p5()
                                    .when_some(target, |column, target| {
                                        let hint = match target {
                                            TeamInput::Start => {
                                                let Some(root) = self.team_draft_root.as_deref() else { return column };
                                                return column.child(h_flex().gap_1()
                                                    .child(Label::new(if agent::collaboration::is_input_root(root) { "本次共享协作" } else { "本次协作项目" }).size(LabelSize::Small))
                                                    .child(collaboration_view::project_button(Some(root))
                                                        .on_click(cx.listener(|this, _, window, cx| {
                                                            this.open_team_projects(TeamProjectTarget::Draft, window, cx);
                                                        }))));
                                            }
                                            TeamInput::Configure => return column,
                                            TeamInput::SelectProject => "请选择本次协作的目标项目".to_owned(),
                                            TeamInput::Continue(number) => format!("继续协作 · 第 {number} 轮"),
                                            TeamInput::Blocked(_) if self.message_editor.read(cx).is_empty(cx) => return column,
                                            TeamInput::Blocked(reason) => reason.to_owned(),
                                            TeamInput::Update(run) => format!(
                                                "普通文字将发给所有协作成员 · 已接收 {} 条补充需求",
                                                run.snapshot().updates.len()
                                            ),
                                        };
                                        column.child(Label::new(hint).size(LabelSize::Small).color(Color::Accent))
                                    })
                                    .child(if has_messages && !editor_expanded {
                                        self.message_editor
                                            .clone()
                                            .cached_measured(
                                                gpui::StyleRefinement::default().flex_1(),
                                            )
                                            .into_any_element()
                                    } else {
                                        self.message_editor.clone().into_any_element()
                                    })
                                    .when(has_messages, |this| {
                                        this.child(
                                            h_flex()
                                                .absolute()
                                                .top_0()
                                                .right_0()
                                                .opacity(0.5)
                                                .hover(|s| s.opacity(1.0))
                                                .child(
                                                    IconButton::new("toggle-height", expand_icon)
                                                        .icon_size(IconSize::Small)
                                                        .icon_color(Color::Muted)
                                                        .tooltip({
                                                            move |_window, cx| {
                                                                Tooltip::for_action_in(
                                                                    expand_tooltip,
                                                                    &ExpandMessageEditor,
                                                                    &focus_handle,
                                                                    cx,
                                                                )
                                                            }
                                                        })
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.expand_message_editor(
                                                                    &ExpandMessageEditor,
                                                                    window,
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                ),
                                        )
                                    }),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .flex_none()
                                    .flex_wrap()
                                    .gap_1()
                                    .justify_between()
                                    .child(self.render_composer_selectors(cx).child(mcp_button)
                                        .children(team_button.map(|button| div().ml_1().child(button))))
                                    .child(
                                        h_flex()
                                            .flex_none()
                                            .max_w_full()
                                            .flex_wrap()
                                            .justify_end()
                                            .gap_1()
                                            .ml_auto()
                                            .children(self.render_activity_status_label(cx))
                                            .children(discard_draft_button)
                                            .children(self.render_usage_indicators(quota_button, cx))
                                            .children(self.render_thread_only_indicator(cx))
                                            .child(self.render_send_button(team_label, cx)),
                                    ),
                            ),
                    ),
            )
            .into_any()
    }

    /// Profile, mode, model and config selectors shared by the composer and the edit card.
    fn render_composer_selectors(&self, cx: &Context<Self>) -> Div {
        use acp_v2::SessionConfigOptionCategory::{Mode, Model, Speed, ThoughtLevel};
        use crate::ui::unavailable_composer_control;

        let config_view = self.config_options_view.as_ref().map(|view| view.read(cx));
        let selector = |category| config_view.and_then(|view| view.composer_selector(category, cx));
        let mode = selector(Mode)
            .or_else(|| self.profile_selector.clone().map(IntoElement::into_any_element))
            .or_else(|| self.mode_selector.clone().map(IntoElement::into_any_element))
            .unwrap_or_else(|| {
                unavailable_composer_control(
                    "composer-mode-unavailable",
                    "模式",
                    "此 Agent 未提供可切换的模式。",
                )
                .debug_selector(|| "composer-mode-unavailable".into())
                .into_any_element()
            });
        let model = selector(Model)
            .or_else(|| self.model_selector.clone().map(IntoElement::into_any_element))
            .unwrap_or_else(|| {
                unavailable_composer_control(
                    "composer-model-unavailable",
                    "模型",
                    "此 Agent 未提供可切换的模型。",
                )
                .debug_selector(|| "composer-model-unavailable".into())
                .into_any_element()
            });

        h_flex()
            .min_w_0()
            .flex_1()
            .flex_wrap()
            .gap_1()
            .child(if self.profile_selector.is_some() && self.parent_session_id.is_none() {
                div().relative().child(mode)
                    .child(div().absolute().left_0().top_0().child(
                        collaboration_view::project_picker(cx.weak_entity(), true)
                            .with_handle(self.team_project_menu.clone())
                            .anchor(gpui::Anchor::BottomLeft),
                    ))
                    .into_any_element()
            } else {
                mode
            })
            .child(model)
            .children(selector(ThoughtLevel))
            .children(selector(Speed))
            .children(self.config_options_view.clone())
    }

    fn render_edit_send_button(
        &self,
        entry_ix: usize,
        editor: Entity<MessageEditor>,
        cx: &Context<Self>,
    ) -> AnyElement {
        if self.is_loading_contents {
            return div()
                .id("loading-edited-message-content")
                .px_1()
                .tooltip(Tooltip::text("正在加载添加的上下文…"))
                .child(loading_contents_spinner(IconSize::default()))
                .into_any_element();
        }
        let blocker = self.history_resend_blocker(&editor, cx);
        let disabled = blocker.is_some() || self.send_pending() || editor.read(cx).is_empty(cx);
        h_flex()
            .id(("resend-message", entry_ix))
            .role(gpui::Role::Button)
            .aria_label("重新发送")
            .when_some(blocker, |button, reason| button.aria_description(reason))
            .size_6()
            .rounded_full()
            .justify_center()
            .bg(if disabled {
                cx.theme().colors().element_disabled
            } else {
                self.send_button_background(cx)
            })
            .child(
                Icon::new(IconName::ArrowUp)
                    .size(IconSize::Small)
                    .color(if disabled {
                        Color::Muted
                    } else {
                        Color::Custom(cx.theme().colors().editor_background)
                    }),
            )
            .tooltip(Tooltip::text(blocker.unwrap_or("编辑将从此点重新开始对话线程。")))
            .when(!disabled, |this| {
                this.hover(|style| style.opacity(0.85))
                    .active(|style| style.opacity(0.7))
                    .on_mouse_down(gpui::MouseButton::Left, |_, window, _| {
                        window.prevent_default()
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.regenerate(entry_ix, editor.clone(), window, cx);
                    }))
            })
            .into_any_element()
    }

    fn render_thread_only_indicator(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Some(thread) = self.as_native_thread(cx) else {
            return Some(crate::ui::unavailable_composer_control(
                "composer-thread-only-unavailable",
                "会话设置",
                "此 Agent 不支持在输入框中切换仅当前会话的设置。",
            )
            .into_any_element());
        };
        if !thread.read(cx).is_thread_only() {
            return None;
        }

        let can_reset = thread.read(cx).can_reset_to_defaults(cx)
            && self.mode_switch_blocker(cx).is_none();
        let owner = cx.weak_entity();
        let thread = thread.downgrade();
        let trigger = ButtonLike::new("thread-only-indicator")
            .width(px(24.))
            .aria_label("仅当前会话")
            .child(Indicator::dot().color(Color::Accent));
        Some(
            PopoverMenu::new("thread-only-menu")
                .trigger_with_tooltip(trigger, Tooltip::text("仅当前会话"))
                .anchor(gpui::Anchor::BottomRight)
                .offset(gpui::point(px(0.), px(-2.)))
                .menu(move |window, cx| {
                    let owner = owner.clone();
                    let thread = thread.clone();
                    Some(ContextMenu::build(window, cx, move |menu, _window, _cx| {
                        menu.custom_row(|_window, _cx| {
                            div()
                                .max_w_72()
                                .child(Label::new("仅当前会话"))
                                .child(
                                    Label::new(
                                        "当前会话中对模型、配置档案和其他选项的更改不会保存为默认设置。",
                                    )
                                    .color(Color::Muted),
                                )
                                .into_any_element()
                        })
                        .separator()
                        .when(can_reset, |menu| {
                            menu.entry(
                                "恢复默认设置",
                                Some(Box::new(ResetThreadToDefaults)),
                                move |window, cx| {
                                    owner.update(cx, |view, cx| {
                                        view.reset_thread_to_defaults(&ResetThreadToDefaults, window, cx);
                                    }).log_err();
                                },
                            )
                        })
                        .entry(
                            "保存为默认设置",
                            Some(Box::new(SaveThreadAsDefaults)),
                            move |_window, cx| {
                                thread
                                    .update(cx, |thread, cx| thread.save_as_defaults(cx))
                                    .ok();
                            },
                        )
                    }))
                })
                .into_any_element(),
        )
    }

    fn render_activity_status_label(&self, cx: &Context<Self>) -> Option<impl IntoElement> {
        let thread = self.thread.read(cx);
        let (id, label, tooltip): (_, SharedString, _) = match thread.foreground_activity() {
            ForegroundActivity::Unconfirmed => (
                "activity-unconfirmed",
                "活动未确认".into(),
                "会话已连接,但智能体尚未报告其活动。你可以手动发送;自动发送需等待确认为空闲状态。",
            ),
            ForegroundActivity::Unknown => (
                "activity-unknown",
                "活动未知".into(),
                "智能体目前无法判断是否正在工作。你可以手动发送;自动发送需等待确认为空闲状态。",
            ),
            ForegroundActivity::Idle => {
                let background_count = thread.background_work().map_or(0, <[_]>::len);
                if background_count == 0 {
                    return None;
                }
                (
                    "activity-background",
                    if background_count == 1 {
                        "1 task in background".into()
                    } else {
                        format!("{background_count} tasks in background").into()
                    },
                    "The agent finished responding, but work it started keeps running in the background, such as a dev server or a scheduled task.",
                )
            }
            ForegroundActivity::Running | ForegroundActivity::RequiresAction => return None,
        };
        Some(
            div()
                .id(id)
                .debug_selector(move || id.into())
                .child(Label::new(label).size(LabelSize::Small).color(Color::Muted))
                .tooltip(Tooltip::text(tooltip)),
        )
    }

    fn render_queue_steer_button(
        &self,
        entry_id: QueueEntryId,
        index: usize,
        is_next: bool,
        steer_on: bool,
        supports_steer: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        if !supports_steer {
            return crate::ui::unavailable_composer_control(
                ("steer-unavailable", index),
                "引导",
                "此 Agent 仅支持本轮结束后自动发送。",
            )
            .into_any_element();
        }
        let focus_handle = self.message_editor.focus_handle(cx);

        Button::new(("steer", index), "引导")
            .label_size(LabelSize::Small)
            .toggle_state(steer_on)
            .selected_style(ButtonStyle::Tinted(TintColor::Accent))
            .when(is_next, |this| {
                this.key_binding(
                    KeyBinding::for_action_in(&ToggleSteerFirstQueuedMessage, &focus_handle, cx)
                        .map(|kb| kb.size(rems_from_px(12_f32))),
                )
            })
            .tooltip(move |_window, cx| {
                Tooltip::with_meta(
                    "引导",
                    None,
                    "开启时在当前步骤完成后发送，点「立即发送」可将此消息提到队首。关闭时默认等本轮结束，点「立即发送」会打断当前回复。",
                    cx,
                )
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_queue_entry_steer(entry_id, cx);
            }))
            .into_any_element()
    }

    fn render_message_queue_entries(
        &self,
        _window: &mut Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let message_editor = self.message_editor.read(cx);
        let focus_handle = message_editor.focus_handle(cx);

        let can_fast_track = self.message_queue.can_fast_track();
        let supports_steer = self.as_native_thread(cx).is_some();

        v_flex()
            .id("message_queue_list")
            .max_h_40()
            .overflow_y_scroll()
            .children(self.message_queue.iter().enumerate().map(|(index, entry)| {
                let entry_id = entry.id;
                let editor = &entry.editor;
                let is_next = index == 0;
                let (icon_color, tooltip_text) = if is_next {
                    (Color::Accent, "队列中的下一个")
                } else {
                    (Color::Muted, "队列中")
                };

                let editor_focused = editor.focus_handle(cx).is_focused(_window);
                let keybinding_size = rems_from_px(12_f32);
                let steer_on = entry.steer;

                h_flex()
                    .group("queue_entry")
                    .w_full()
                    .flex_wrap()
                    .px_2()
                    .py_1()
                    .gap_1()
                    .hover(|s| s.bg(cx.theme().colors().element_hover))
                    .child(
                        div()
                            .id("next_in_queue")
                            .flex_none()
                            .child(
                                Icon::new(IconName::Circle)
                                    .size(IconSize::Small)
                                    .color(icon_color),
                            )
                            .tooltip(Tooltip::text(tooltip_text)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(rems_from_px(120_f32))
                            .child(editor.clone()),
                    )
                    .child(if editor_focused {
                        h_flex()
                            .gap_1()
                            .ml_auto()
                            .justify_end()
                            .child(
                                IconButton::new(("edit", index), IconName::Pencil)
                                    .icon_size(IconSize::Small)
                                    .tooltip(|_window, cx| {
                                        Tooltip::with_meta(
                                            "编辑已排队消息",
                                            None,
                                            "输入任意内容以编辑",
                                            cx,
                                        )
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.move_queued_message_to_main_editor(
                                            entry_id, None, None, window, cx,
                                        );
                                    })),
                            )
                            .child(self.render_queue_steer_button(
                                entry_id, index, is_next, steer_on, supports_steer, cx,
                            ))
                            .child(
                                Button::new(("send_now_focused", index), "立即发送")
                                    .label_size(LabelSize::Small)
                                    .style(ButtonStyle::Outlined)
                                    .key_binding(
                                        KeyBinding::for_action_in(
                                            &SendImmediately,
                                            &editor.focus_handle(cx),
                                            cx,
                                        )
                                        .map(|kb| kb.size(keybinding_size)),
                                    )
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.send_queued_message_now(entry_id, window, cx);
                                    })),
                            )
                    } else {
                        h_flex()
                            .when(!is_next, |this| this.visible_on_hover("queue_entry"))
                            .gap_1()
                            .ml_auto()
                            .justify_end()
                            .child(
                                IconButton::new(("delete", index), IconName::Trash)
                                    .icon_size(IconSize::Small)
                                    .tooltip({
                                        let focus_handle = focus_handle.clone();
                                        move |_window, cx| {
                                            if is_next {
                                                Tooltip::for_action_in(
                                                    "从队列中移除消息",
                                                    &RemoveFirstQueuedMessage,
                                                    &focus_handle,
                                                    cx,
                                                )
                                            } else {
                                                Tooltip::simple("从队列中移除消息", cx)
                                            }
                                        }
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.remove_from_queue(entry_id, cx);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                IconButton::new(("edit", index), IconName::Pencil)
                                    .icon_size(IconSize::Small)
                                    .tooltip({
                                        let focus_handle = focus_handle.clone();
                                        move |_window, cx| {
                                            if is_next {
                                                Tooltip::for_action_in(
                                                    "编辑",
                                                    &EditFirstQueuedMessage,
                                                    &focus_handle,
                                                    cx,
                                                )
                                            } else {
                                                Tooltip::simple("编辑", cx)
                                            }
                                        }
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.move_queued_message_to_main_editor(
                                            entry_id, None, None, window, cx,
                                        );
                                    })),
                            )
                            .child(self.render_queue_steer_button(
                                entry_id, index, is_next, steer_on, supports_steer, cx,
                            ))
                            .child(
                                Button::new(("send_now", index), "立即发送")
                                    .label_size(LabelSize::Small)
                                    .when(is_next, |this| this.style(ButtonStyle::Outlined))
                                    .when(is_next && message_editor.is_empty(cx), |this| {
                                        let action: Box<dyn gpui::Action> = if can_fast_track {
                                            Box::new(Chat)
                                        } else {
                                            Box::new(SendNextQueuedMessage)
                                        };

                                        this.key_binding(
                                            KeyBinding::for_action_in(
                                                action.as_ref(),
                                                &focus_handle,
                                                cx,
                                            )
                                            .map(|kb| kb.size(keybinding_size)),
                                        )
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.send_queued_message_now(entry_id, window, cx);
                                    })),
                            )
                    })
            }))
            .into_any_element()
    }

    fn render_usage_indicators(
        &self,
        quota_button: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let usage = self.thread.read(cx).token_usage();
        let usage_label = usage.filter(|usage| usage.max_tokens == 0).map(|usage| {
            div()
                .id("composer-usage-limit-unknown")
                .tooltip(Tooltip::text("此 Agent 未报告上下文用量上限。"))
                .child(Label::new(format!("已用 {}", usage.used_tokens)).size(LabelSize::Small))
                .into_any_element()
        });
        let ring_usage = usage.filter(|usage| usage.max_tokens > 0);
        if quota_button.is_none() && ring_usage.is_none() {
            return usage_label;
        }

        let indicators = h_flex()
            .flex_none()
            .gap_1()
            .children(usage_label)
            .children(quota_button);
        let ring_size = px(16.0);
        let ring_slot = h_flex().size(ring_size).mt_px().mr(px(10.));
        let Some(usage) = ring_usage else {
            return Some(indicators.child(ring_slot).into_any_element());
        };

        let progress_color = |ratio: f32| -> Hsla {
            if ratio >= 0.85 {
                cx.theme().status().warning
            } else {
                cx.theme().colors().text_muted
            }
        };

        let progress_ratio = usage.used_tokens as f32 / usage.max_tokens as f32;
        let ring = ring_slot
            .id("circular_progress_tokens")
            .role(gpui::Role::Button)
            .aria_label(format!(
                "上下文用量：{} / {}",
                usage.used_tokens, usage.max_tokens,
            ))
            .tab_index(0)
            .cursor_pointer()
            .on_click(cx.listener(|this, _, _, cx| this.toggle_context_usage(cx)))
            .child(
                CircularProgress::new(
                    usage.used_tokens as f32,
                    usage.max_tokens as f32,
                    ring_size,
                    cx,
                )
                .stroke_width(px(2.))
                .progress_color(progress_color(progress_ratio)),
            );
        Some(indicators.child(ring).into_any_element())
    }

    fn render_quota_trigger(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let source = self.active_quota_source(cx)?;
        let expanded = self.quota_panel.is_deployed();
        let (trigger, tooltip) = QuotaPanel::trigger(&source, expanded, cx)?;
        let owner = cx.weak_entity();
        // Hidden conversations can outlive their composer, so tie the timer to the meter.
        window.with_id(("quota-watch", cx.entity_id()), |window| {
            let key = match &source {
                QuotaSource::Antigravity(_) => ElementId::from("antigravity"),
                QuotaSource::ChatGpt(quota) => ElementId::View(quota.entity_id()),
            };
            window.use_keyed_state(key, cx, |window, cx| {
                QuotaWatch::new(owner.clone(), &self.thread, &source, window, cx)
            });
        });
        Some(
            div()
                .mr_1p5()
                .child(
                    PopoverMenu::new("subscription-quota")
                        .with_handle(self.quota_panel.clone())
                        .anchor(gpui::Anchor::BottomRight)
                        .attach(gpui::Anchor::TopRight)
                        .offset(gpui::point(px(0.), px(-6.)))
                        .animated(true)
                        .trigger_with_tooltip(trigger, Tooltip::text(tooltip))
                        .menu(move |window, cx| {
                            owner.upgrade()?.update(cx, |this, cx| {
                                this.context_usage = None;
                                this.mcp_servers_panel = None;
                                this.close_team_panel(cx);
                                this.dismiss_composer_pickers(window, cx);
                                cx.notify();
                            });
                            Some(cx.new(|cx| QuotaPanel::new(owner.clone(), cx)))
                        }),
                )
                .into_any_element(),
        )
    }

    fn antigravity_effort_levels(model: &str, cx: &App) -> Vec<LanguageModelEffortLevel> {
        let Some(option) = AntigravityModelCatalog::try_global(cx)
            .and_then(|catalog| catalog.thought_level_option(model))
        else {
            return Vec::new();
        };
        let acp_v2::SessionConfigKind::Select(select) = &option.kind else {
            return Vec::new();
        };
        AntigravityModelCatalog::choices(option)
            .into_iter()
            .map(|choice| LanguageModelEffortLevel {
                name: choice.name.clone().into(),
                value: choice.value.0.to_string().into(),
                is_default: choice.value == select.current_value,
                supports_disabling_thinking: None,
            })
            .collect()
    }

    /// `model_id` with the options it would run with, for choosing it in `draft`.
    pub(crate) fn model_choice(
        &self,
        model_id: acp_thread::AgentModelId,
        draft: &Entity<ModelDraft>,
        cx: &App,
    ) -> Option<ModelChoice> {
        let options = self.resolve_model_options(&model_id, Some(draft), cx)?;
        Some(ModelChoice {
            model_id,
            effort: options.effort,
            speed: options.speed,
            context_window: options.context_window,
        })
    }

    /// Moves the model chosen in `draft`, if any, to this thread and saves it as
    /// the default, as choosing it in the composer would.
    pub(crate) fn apply_model_draft(
        &mut self,
        draft: &Entity<ModelDraft>,
        cx: &mut Context<Self>,
    ) {
        let Some(choice) = draft.update(cx, |draft, cx| {
            let choice = draft.choice().cloned();
            draft.set_choice(None, cx);
            choice
        }) else {
            return;
        };
        let Some(thread) = self.as_native_thread(cx) else {
            return;
        };
        let Some(options) = self.resolve_model_options(&choice.model_id, None, cx) else {
            return;
        };
        let ModelChoice {
            model_id,
            effort,
            speed,
            context_window,
        } = choice;
        thread.update(cx, |thread, cx| {
            if let Some(model) = options.model {
                thread.set_model(model, cx);
            } else if let Some(model) = parse_antigravity_model_id(model_id.as_str()) {
                thread.set_antigravity_model(model.to_owned(), cx);
            }
            thread.set_thinking_effort(effort.clone(), cx);
            thread.set_context_window(context_window, cx);
            if let Some(speed) = speed {
                thread.set_speed(Some(speed), cx);
            }
            thread.save_default_model(cx);
            thread.save_model_options(cx, move |model| {
                model.effort = effort.clone();
                model.speed = speed;
                model.context_window = context_window;
            });
        });
    }

    /// Effort, speed and context window that apply to `model_id`: the draft's
    /// choice, the thread's live values for the active model, otherwise the
    /// saved selection.
    fn resolve_model_options(
        &self,
        model_id: &acp_thread::AgentModelId,
        draft: Option<&Entity<ModelDraft>>,
        cx: &App,
    ) -> Option<ResolvedModelOptions> {
        let thread = self.as_native_thread(cx)?;
        let thread = thread.read(cx);
        let chosen = draft
            .and_then(|draft| draft.read(cx).choice())
            .filter(|choice| &choice.model_id == model_id);
        if let Some(model) = parse_antigravity_model_id(model_id.as_str()) {
            let settings = AgentSettings::get_global(cx);
            let is_active = thread.antigravity_model() == Some(model);
            let context_window = if let Some(choice) = chosen {
                choice.context_window
            } else if is_active {
                thread.context_window()
            } else {
                settings.antigravity_context_windows.get(model).copied()
            };
            let levels = Self::antigravity_effort_levels(model, cx);
            let selected = chosen
                .and_then(|choice| choice.effort.as_ref())
                .or_else(|| thread.thinking_effort().filter(|_| is_active))
                .or_else(|| settings.model_efforts.get(model_id.as_str()));
            let effort = levels
                .iter()
                .find(|level| selected.is_some_and(|value| value == level.value.as_ref()))
                .or_else(|| levels.iter().find(|level| level.is_default))
                .or_else(|| levels.first())
                .map(|level| level.value.to_string());
            return Some(ResolvedModelOptions {
                model: None,
                levels,
                effort,
                speed: None,
                context_window,
            });
        }
        let model = LanguageModelRegistry::read_global(cx)
            .available_models(cx)
            .find(|model| {
                model_id.as_ref() == format!("{}/{}", model.provider_id().0, model.id().0)
            })?;
        let levels = if model.supports_thinking() {
            model.supported_effort_levels()
        } else {
            Vec::new()
        };
        let is_active = thread
            .model()
            .is_some_and(|active| active.is_same_as(&model));
        let selection = AgentSettings::get_global(cx).selection_for_model(&model);
        let (effort, speed, context_window) = if let Some(choice) = chosen {
            (choice.effort.clone(), choice.speed, choice.context_window)
        } else if is_active {
            (
                thread.thinking_effort().cloned(),
                thread.speed(),
                thread.context_window(),
            )
        } else {
            (selection.effort, selection.speed, selection.context_window)
        };
        let effort = effort.or_else(|| {
            levels
                .iter()
                .find(|level| level.is_default)
                .or_else(|| levels.first())
                .map(|level| level.value.to_string())
        });
        let context_window = context_window.filter(|window| *window != model.max_token_count());
        Some(ResolvedModelOptions {
            model: Some(model),
            levels,
            effort,
            speed,
            context_window,
        })
    }

    /// Muted suffix shown after a model name, e.g. `352K High`.
    fn model_options_summary(
        &self,
        model_id: &acp_thread::AgentModelId,
        draft: Option<&Entity<ModelDraft>>,
        cx: &App,
    ) -> Option<SharedString> {
        let options = self.resolve_model_options(model_id, draft, cx)?;
        let context = options
            .context_window
            .or_else(|| options.model.as_ref().map(|model| model.max_token_count()))
            .map(format_context_tokens)
            .unwrap_or_else(|| "自动".into());
        let effort = options.effort.and_then(|effort| {
            options
                .levels
                .into_iter()
                .find(|level| level.value.as_ref() == effort.as_str())
                .map(|level| level.name)
        });
        Some(match effort {
            Some(effort) => format!("{context} {effort}").into(),
            None => context.into(),
        })
    }

    fn model_effort(
        &self,
        model_id: &acp_thread::AgentModelId,
        draft: Option<&Entity<ModelDraft>>,
        cx: &App,
    ) -> Option<(Vec<LanguageModelEffortLevel>, Option<String>)> {
        let options = self.resolve_model_options(model_id, draft, cx)?;
        Some((options.levels, options.effort))
    }

    /// Effort slider row shown at the bottom of the model picker.
    fn render_model_effort(
        &mut self,
        model_id: &acp_thread::AgentModelId,
        draft: &Option<Entity<ModelDraft>>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (levels, effort) = self.model_effort(model_id, draft.as_ref(), cx)?;
        if levels.is_empty() {
            return None;
        }
        let selected_ix = effort.and_then(|effort| {
            levels
                .iter()
                .position(|level| level.value.as_ref() == effort.as_str())
        });
        let model_id = model_id.clone();
        let draft = draft.clone();
        let on_select = cx.listener(move |this, effort: &SharedString, window, cx| {
            this.update_model_option(
                model_id.clone(),
                &draft,
                ModelOptionChange::Effort(effort.clone()),
                window,
                cx,
            );
        });
        Some(
            effort_slider(
                levels,
                selected_ix,
                LabelSize::Custom(rems_from_px(15.4_f32)),
                on_select,
                cx,
            )
            .into_any_element(),
        )
    }

    fn render_model_options(
        &mut self,
        model_id: &acp_thread::AgentModelId,
        draft: &Option<Entity<ModelDraft>>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let ResolvedModelOptions {
            model,
            speed,
            context_window,
            ..
        } = self.resolve_model_options(model_id, draft.as_ref(), cx)?;
        let context_options =
            context_window_options(model.as_ref().map(|model| model.max_token_count()));

        let mut tab_index = 0_isize;
        let mut content = v_flex().p_1().gap_0p5().child(
            div()
                .px(ui::DynamicSpacing::Base04.rems(cx))
                .py_1()
                .child(
                    Label::new(if model.is_some() { "上下文" } else { "上下文（本地）" })
                        .size(LabelSize::Custom(rems_from_px(15.4_f32)))
                        .color(Color::Muted),
                ),
        );
        for (window, label) in context_options {
            let model_id = model_id.clone();
            let draft = draft.clone();
            content = content.child(model_option_row(
                (
                    ElementId::from("model-context"),
                    SharedString::from(window.unwrap_or(0).to_string()),
                ),
                label,
                window == context_window,
                tab_index,
                cx.listener(move |this, _: &(), window_handle, cx| {
                    this.update_model_option(
                        model_id.clone(),
                        &draft,
                        ModelOptionChange::ContextWindow(window),
                        window_handle,
                        cx,
                    );
                }),
            ));
            tab_index += 1;
        }
        let Some(model) = model else {
            return Some(content.into_any_element());
        };
        let is_fast = matches!(speed, Some(Speed::Fast));
        if model.supports_ultrafast_mode {
            content = content.child(ModelSelectorHeader::new("响应速度", true));
            for (choice, label) in [
                (Speed::Standard, "标准"),
                (Speed::Fast, "Fast"),
                (Speed::Ultrafast, "Ultrafast"),
            ] {
                if !model.supports_speed(choice) {
                    continue;
                }
                let model_id = model_id.clone();
                let draft = draft.clone();
                content = content.child(model_option_row(
                    (ElementId::from("model-speed"), SharedString::from(label)),
                    label.into(),
                    speed.unwrap_or_default() == choice,
                    tab_index,
                    cx.listener(move |this, _: &(), window, cx| {
                        this.update_model_option(
                            model_id.clone(),
                            &draft,
                            ModelOptionChange::Speed(choice),
                            window,
                            cx,
                        );
                    }),
                ));
                tab_index += 1;
            }
        } else if model.supports_fast_mode() {
            let model_id = model_id.clone();
            let draft = draft.clone();
            content = content.child(ModelSelectorHeader::new("选项", true)).child(
                ui::Switch::new(
                    "model-fast-mode",
                    if is_fast {
                        ToggleState::Selected
                    } else {
                        ToggleState::Unselected
                    },
                )
                .label("Fast")
                .label_color(Color::Muted)
                .label_position(ui::SwitchLabelPosition::Start)
                .full_width(true)
                .tab_index(tab_index)
                .on_click(cx.listener(move |this, state, window, cx| {
                    cx.stop_propagation();
                    let speed = if *state == ToggleState::Selected {
                        Speed::Fast
                    } else {
                        Speed::Standard
                    };
                    this.update_model_option(
                        model_id.clone(),
                        &draft,
                        ModelOptionChange::Speed(speed),
                        window,
                        cx,
                    );
                })),
            );
            if !is_fast
                && let Some((_, _, confirmation)) =
                    self.pending_fast_mode_confirmation_for_model(&model, cx)
            {
                content = content.child(
                    v_flex()
                        .gap_1()
                        .child(
                            Label::new(confirmation.title)
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .child(
                            Label::new(confirmation.message)
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                );
            }
        }
        Some(content.into_any_element())
    }

    fn update_model_option(
        &mut self,
        model_id: acp_thread::AgentModelId,
        draft: &Option<Entity<ModelDraft>>,
        change: ModelOptionChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.modifiers().secondary(cx)
            && let Some(thread) = self.as_native_thread(cx)
        {
            thread.update(cx, |thread, cx| thread.mark_thread_only(cx));
        }
        if let Some(draft) = draft {
            let Some(mut choice) = self.model_choice(model_id, draft, cx) else {
                return;
            };
            match change {
                ModelOptionChange::Effort(effort) => {
                    choice.effort = Some(effort.to_string());
                    if let Some(thread) = self.as_native_thread(cx)
                        && !thread.read(cx).is_thread_only()
                        && !thread.read(cx).is_subagent()
                        && let Some((provider, model)) = choice
                            .model_id
                            .as_ref()
                            .split_once('/')
                            .map(|(provider, model)| (provider.to_string(), model.to_string()))
                    {
                        let fs = thread.read(cx).project().read(cx).fs().clone();
                        update_settings_file(fs, cx, move |settings, _| {
                            settings
                                .agent
                                .get_or_insert_default()
                                .remember_model_effort(&provider, &model, effort.to_string());
                        });
                    }
                }
                ModelOptionChange::Speed(speed) => choice.speed = Some(speed),
                ModelOptionChange::ContextWindow(window) => choice.context_window = window,
            }
            draft.update(cx, |draft, cx| draft.set_choice(Some(choice), cx));
            return;
        }
        let update = move |this: &mut Self, cx: &mut Context<Self>| match change {
            ModelOptionChange::Effort(effort) => this.set_native_thinking_effort(effort, cx),
            ModelOptionChange::Speed(speed) => this.apply_fast_mode_speed(speed, cx),
            ModelOptionChange::ContextWindow(window) => this.set_native_context_window(window, cx),
        };
        let is_active = self.as_native_thread(cx).is_some_and(|thread| {
            thread.read(cx).selected_model_id().as_ref() == Some(&model_id)
        });
        if is_active {
            update(self, cx);
            window.refresh();
            return;
        }
        let Some(selector) = self
            .thread
            .read(cx)
            .connection()
            .model_selector(&self.session_id)
        else {
            return;
        };
        let selection = selector.select_model(model_id.clone(), cx);
        cx.spawn_in(window, async move |this, cx| {
            selection.await?;
            this.update_in(cx, |this, window, cx| {
                update(this, cx);
                if let Some(model_selector) = &this.model_selector {
                    model_selector.update(cx, |model_selector, cx| {
                        model_selector.show_selected_model(&model_id, cx)
                    });
                }
                window.refresh();
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }


    fn pending_fast_mode_confirmation(
        &self,
        cx: &App,
    ) -> Option<(
        LanguageModelProviderId,
        LanguageModelId,
        FastModeConfirmation,
    )> {
        let thread = self.as_native_thread(cx)?.read(cx);
        let model = thread.model()?;
        self.pending_fast_mode_confirmation_for_model(&model, cx)
    }

    fn pending_fast_mode_confirmation_for_model(
        &self,
        model: &LanguageModel,
        cx: &App,
    ) -> Option<(
        LanguageModelProviderId,
        LanguageModelId,
        FastModeConfirmation,
    )> {
        let provider_id = model.provider_id();
        let model_id = model.id();
        let confirmation = LanguageModelRegistry::read_global(cx)
            .provider(&provider_id)
            .and_then(|provider| provider.fast_mode_confirmation(cx))?;
        if fast_mode_warning_dismissed(&provider_id, &model_id, cx) {
            return None;
        }
        Some((provider_id, model_id, confirmation))
    }

    /// Same per-mode palette as the mode trigger pill in `profile_selector::mode_trigger`.
    fn send_button_background(&self, cx: &App) -> Hsla {
        if self.team_selected(cx) { return cx.theme().colors().text_accent; }
        match self.current_mode_id(cx).as_deref() {
            Some("plan") => cx.theme().status().warning,
            Some("write" | "agent") => cx.theme().colors().text_muted,
            _ => cx.theme().colors().text_accent,
        }
    }

    fn render_send_button(&self, team_label: Option<&'static str>, cx: &mut Context<Self>) -> AnyElement {
        let focus_handle = self.message_editor.focus_handle(cx);
        let action = self.composer_send_action(cx);
        let is_unconfirmed = self.thread.read(cx).status() == ThreadStatus::Unconfirmed;
        let needs_review = self.external_source_prompt_needs_review;

        if action == ComposerSendAction::Pending {
            let label = if self.is_stopping_generation {
                "正在等待 Agent 停止…"
            } else {
                "正在准备发送…"
            };
            div()
                .id("loading-message-content")
                .aria_label(label)
                .px_1()
                .tooltip(Tooltip::text(label))
                .child(loading_contents_spinner(IconSize::default()))
                .into_any_element()
        } else if action == ComposerSendAction::Stop {
            h_flex()
                .id("stop-generation")
                .role(gpui::Role::Button)
                .aria_label("停止生成")
                .tab_index(0)
                .size_6()
                .rounded_full()
                .justify_center()
                .bg(cx.theme().status().error_background)
                .hover(|style| style.bg(cx.theme().status().error_border))
                .focus_visible(|style| {
                    style
                        .border_1()
                        .border_color(cx.theme().colors().border_focused)
                })
                .child(
                    Icon::new(IconName::Stop)
                        .size(IconSize::Small)
                        .color(Color::Error),
                )
                .tooltip(move |_window, cx| {
                    Tooltip::for_action(
                        if is_unconfirmed {
                            "请求停止 (活动未确认)"
                        } else {
                            "停止生成"
                        },
                        &editor::actions::Cancel,
                        cx,
                    )
                })
                .on_mouse_down(gpui::MouseButton::Left, |_, window, _| {
                    window.prevent_default()
                })
                .on_click(cx.listener(|this, _event, _, cx| {
                    cx.stop_propagation();
                    this.cancel_generation(cx);
                }))
                .into_any_element()
        } else {
            let queues = team_label.is_none() && action == ComposerSendAction::Queue;
            let send_icon = if queues {
                IconName::QueueMessage
            } else {
                IconName::ArrowUp
            };
            let disabled = needs_review || !matches!(action, ComposerSendAction::Send | ComposerSendAction::Queue);
            let enabled_bg = self.send_button_background(cx);
            h_flex()
                .id("send-message")
                .role(gpui::Role::Button)
                .aria_label(team_label.unwrap_or(if queues { "排队并发送" } else { "发送消息" }))
                .when(action == ComposerSendAction::Protected, |button| {
                    button.aria_description("此草稿包含当前会话不支持的内容。")
                })
                .tab_index(0)
                .tab_stop(!disabled)
                .size_6()
                .rounded_full()
                .justify_center()
                .bg(if disabled {
                    cx.theme().colors().element_disabled
                } else {
                    enabled_bg
                })
                .child(
                    Icon::new(send_icon)
                        .size(IconSize::Small)
                        .color(if disabled {
                            Color::Muted
                        } else {
                            Color::Custom(cx.theme().colors().editor_background)
                        }),
                )
                .when(!disabled, |this| {
                    this.hover(|style| style.opacity(0.85))
                        .active(|style| style.opacity(0.7))
                        .focus_visible(|style| {
                            style
                                .border_1()
                                .border_color(cx.theme().colors().border_focused)
                        })
                        .on_mouse_down(gpui::MouseButton::Left, |_, window, _| {
                            window.prevent_default()
                        })
                        .on_click(cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.send(window, cx);
                        }))
                })
                .tooltip(move |_window, cx| {
                    if action == ComposerSendAction::Protected {
                        Tooltip::simple("此草稿包含当前会话不支持的内容。", cx)
                    } else if let Some(label) = team_label {
                        Tooltip::for_action(label, &Chat, cx)
                    } else if action == ComposerSendAction::Empty {
                        Tooltip::for_action("输入以发送", &Chat, cx)
                    } else if queues {
                        let focus_handle = focus_handle.clone();

                        Tooltip::element(move |_window, cx| {
                            v_flex()
                                .gap_1()
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .justify_between()
                                        .child(Label::new("排队并发送"))
                                        .child(KeyBinding::for_action_in(&Chat, &focus_handle, cx)),
                                )
                                .child(
                                    h_flex()
                                        .pt_1()
                                        .gap_2()
                                        .justify_between()
                                        .border_t_1()
                                        .border_color(cx.theme().colors().border_variant)
                                        .child(Label::new("立即发送"))
                                        .child(KeyBinding::for_action_in(
                                            &SendImmediately,
                                            &focus_handle,
                                            cx,
                                        )),
                                )
                                .into_any_element()
                        })(_window, cx)
                    } else {
                        Tooltip::for_action("发送消息", &Chat, cx)
                    }
                })
                .into_any_element()
        }
    }

    fn render_team_button(&self, has_messages: bool, cx: &Context<Self>) -> Option<AnyElement> {
        if let Some(progress) = collaboration_view::active_summary(&self.session_id.0, cx) {
            return Some(Button::new("team-progress", progress)
                .tab_index(0_isize)
                .color(Color::Accent)
                .tooltip(Tooltip::text("查看协作看板"))
                .on_click(cx.listener(|this, _, window, cx| this.open_team(window, cx)))
                .into_any_element());
        }

        let count = collaboration_view::member_count(self, cx)?;
        let label = if count == 0 { "设置".to_owned() } else { format!("{count} 人") };
        let unavailable = self.team_unavailable_reason(cx).map(SharedString::from);
        let projfs_notice = collaboration_view::projfs_notice_tooltip(self, cx);
        let button = ButtonLike::new("team-settings")
            .tab_index(0_isize)
            .aria_label(format!("协作设置，{label}"))
            .aria_expanded(self.team_panel.is_deployed())
            .disabled(unavailable.is_some())
            .when_some(unavailable.clone(), |button, reason| button.aria_description(reason))
            .child(h_flex().gap_1()
                .child(collaboration_view::member_dots(count, cx))
                .child(Label::new(label).color(Color::Accent))
                .when_some(projfs_notice, |row, (_, color)| {
                    row.child(Icon::new(IconName::Warning).size(IconSize::XSmall).color(color))
                })
                .child(Icon::new(IconName::ChevronDown).size(IconSize::XSmall).color(Color::Muted)));
        let owner = cx.weak_entity();
        let tooltip = unavailable
            .or_else(|| projfs_notice.map(|(text, _)| SharedString::from(text)))
            .unwrap_or_else(|| "协作设置".into());
        Some(PopoverMenu::new("team-settings-menu")
            .with_handle(self.team_panel.clone())
            .attachment_bounds(self.composer_bounds.clone())
            .anchor(if has_messages { gpui::Anchor::BottomLeft } else { gpui::Anchor::TopLeft })
            .offset(gpui::point(px(0.), if has_messages { px(-2.) } else { px(2.) }))
            .animated(true)
            .trigger_with_tooltip(button, Tooltip::text(tooltip))
            .menu(move |window, cx| {
                owner.update(cx, |this, cx| this.team_settings_menu(window, cx)).log_err().flatten()
            })
            .into_any_element())
    }

    fn render_mcp_button(&self, cx: &mut Context<Self>) -> IconButton {
        let panel_is_open = self.mcp_servers_panel.is_some();
        let button_size = rems_from_px(24.);
        IconButton::new("toggle-mcp-servers", IconName::Plug)
            .size(ButtonSize::None)
            .width(button_size)
            .height(button_size.into())
            .icon_size(IconSize::Custom(rems_from_px(18.)))
            .style(if panel_is_open {
                ButtonStyle::Filled
            } else {
                ButtonStyle::Subtle
            })
            .icon_color(Color::Muted)
            .selected_icon_color(Color::Accent)
            .toggle_state(panel_is_open)
            .aria_label("管理 MCP 服务器")
            .aria_expanded(panel_is_open)
            .tooltip(Tooltip::text("管理 MCP 服务器"))
            .on_click(cx.listener(|this, _, window, cx| this.toggle_mcp_servers_panel(window, cx)))
    }
}

impl ThreadView {
    /// Space kept between the newest row and the message editor, like Cursor's gap above its input.
    /// Capped by the window height so short windows keep room for the conversation.
    pub(crate) fn conversation_bottom_gap(window: &Window) -> Pixels {
        px(160.).min(window.viewport_size().height * 0.2)
    }

    fn render_entries(&mut self, window: &Window, cx: &mut Context<Self>) -> List {
        let max_content_width = AgentSettings::get_global(cx).max_content_width;
        let centered_container = move |content: AnyElement| {
            // Equal side padding keeps content clear of the scrollbar and symmetric on the left.
            h_flex().w_full().px_4().justify_center().child(
                div()
                    .when_some(max_content_width, |this, max_w| this.max_w(max_w))
                    .w_full()
                    .child(content),
            )
        };

        list(
            self.list_state.rows().clone(),
            cx.processor(move |this, row: usize, window, cx| {
                let (index, part) = this.list_state.row_entry(row);
                // Restored tool calls build their diff and terminal views once their row shows.
                if this.entry_view_state.read(cx).has_deferred_views(index)
                    && this.is_step_shown(index, window, cx)
                {
                    this.materialize_tool_call_views(index, window, cx);
                }
                let entries = this.thread.read(cx).entries();
                if let Some(entry) = entries.get(index) {
                    let rendered = this.render_entry(index, part, entries.len(), entry, window, cx);
                    centered_container(rendered.into_any_element()).into_any_element()
                } else if this.generating_indicator_in_list
                    && let Some((_, turn)) = this.turn_layouts.last_key_value()
                {
                    let rendered = v_flex()
                        .when(turn.header_at.is_none(), |this_element| {
                            this_element.child(
                                div()
                                    .px_5()
                                    .py_0p5()
                                    .child(this.render_turn_header(turn, window, cx)),
                            )
                        })
                        .child(this.render_generating());
                    centered_container(rendered.into_any_element()).into_any_element()
                } else {
                    Empty.into_any()
                }
            }),
        )
        .retain_rows()
        .composited_scroll()
        .with_sizing_behavior(gpui::ListSizingBehavior::Auto)
        .with_scroll_line_height(px(gpui::WHEEL_PIXELS_PER_LINE))
        .flex_grow_1()
        // The expanded editor leaves the list too little height to spare any of it.
        .when(!self.editor_expanded, |list| {
            list.pb(Self::conversation_bottom_gap(window))
        })
    }

    /// The prompt of the turn under the top of the viewport, pinned there once its own card
    /// has scrolled up to the pinned slot, like Cursor's sticky prompt. The pinned card copies
    /// the sent card's layout in `render_entry` so the prompt does not shift when it takes over.
    /// An edit started here stays here, with the scroll position left alone.
    fn render_sticky_user_message(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        // Spacing scales with the rem size, which follows the UI font size, so the offsets
        // below are in rems like the `pt_3`/`pt_8`/`py_2` they mirror.
        let rem = window.rem_size();
        // The first prompt's row padding (`pt_3`), so the first prompt never moves.
        let pinned_top = rem * 0.75;
        let font_size = theme_settings::ThemeSettings::get_global(cx).agent_ui_font_size(cx);
        // `pt_3`, the card's `py_2p5` and border, and its one line.
        let sticky_card_bottom = pinned_top + rem * 1.25 + px(2.) + font_size * 1.5;

        let entries = self.thread.read(cx).entries();
        // Its row shows plain text meanwhile, so typing can't autoscroll the list to it.
        let pinned_edit = self.editing_message.filter(|_| self.edit_in_sticky);
        let ix = match pinned_edit {
            Some(ix) => ix,
            None => {
                let scroll_top = self.list_state.logical_scroll_top();
                let end = (scroll_top.item_ix + 1).min(entries.len());
                let (&start, _) = self.turn_layouts.range(..=end).next_back()?;
                let ix = start.checked_sub(1)?;
                // The row's top padding in `render_entry`: `pt_8` after the first prompt,
                // else `pt_3`. Until then the row's own card is at or below the pinned spot.
                let row_padding = if self.first_user_message != Some(ix) {
                    rem * 2.
                } else {
                    pinned_top
                };
                if ix == scroll_top.item_ix {
                    if scroll_top.offset_in_item <= row_padding - pinned_top {
                        return None;
                    }
                    // Wait until a taller card (with images or wrapped lines) scrolls past the
                    // single-line sticky card's bottom so its lower half doesn't peek out underneath.
                    if let Some(item_bounds) = self.list_state.bounds_for_item(ix) {
                        let card_bottom = item_bounds.bottom()
                            - self.list_state.viewport_bounds().top()
                            - rem * 0.5;
                        if card_bottom >= sticky_card_bottom {
                            return None;
                        }
                    }
                }
                ix
            }
        };
        let editor = self
            .entry_view_state
            .read(cx)
            .entry(ix)
            .and_then(|entry| entry.message_editor())
            .cloned();
        let message = entries.get(ix).and_then(|entry| entry.user_message())?;

        let card = v_flex()
            .id(("sticky-user-message", ix))
            .mx(-Self::prompt_card_outset(window, cx))
            .px_3()
            .rounded(px(10.))
            .border_1()
            .border_color(Self::card_border_color(cx))
            .bg(Self::chat_surface_bg(cx));
        // The edit card of `render_entry`, keeping the pinned card's plain border like Cursor.
        let card = if pinned_edit.is_some()
            && let Some(editor) = editor.as_ref()
        {
            card.track_focus(&self.editing_card_focus)
                .pt_3()
                .pb_2()
                .text_xs()
                .child(editor.clone().into_any_element())
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .pt_3()
                        .gap_1()
                        .justify_between()
                        .child(self.render_composer_selectors(cx))
                        .child(
                            h_flex()
                                .flex_none()
                                .ml_auto()
                                .child(self.render_edit_send_button(ix, editor.clone(), cx)),
                        ),
                )
        } else {
            // This draws with every list frame, so only the text that fits on its truncated
            // line is read instead of the whole prompt.
            const MAX_STICKY_PROMPT_CHARS: usize = 1024;
            let parts = if let Some(editor) = editor.as_ref() {
                editor.read(cx).prompt_preview(MAX_STICKY_PROMPT_CHARS, cx)
            } else {
                let path_style = self
                    .project
                    .upgrade()
                    .map_or_else(util::paths::PathStyle::local, |project| {
                        project.read(cx).path_style(cx)
                    });
                prompt_preview_from_source_blocks(
                    message.content.source_blocks(),
                    MAX_STICKY_PROMPT_CHARS,
                    path_style,
                    cx,
                )
            };
            let last_part = parts.len().checked_sub(1)?;
            let preview = Self::prompt_text_container(cx)
                .h_flex()
                .overflow_hidden()
                .children(
                    parts.into_iter().enumerate().map(|(index, part)| match part {
                        PromptPreviewPart::Text(text) => div()
                            .min_w_0()
                            .max_w_full()
                            .when(index != last_part, |this| this.flex_none())
                            .truncate()
                            .child(text)
                            .into_any_element(),
                        PromptPreviewPart::Mention(mention) => div()
                            .flex_none()
                            .child(MentionCrease::new(
                                ("sticky-mention", index),
                                mention.icon_path,
                                mention.label,
                            ))
                            .into_any_element(),
                    }),
                );
            card.py_2p5()
                .cursor_text()
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.edit_pinned_user_message(ix, window, cx)
                }))
                .child(preview)
        };

        // Include `pb_1` below the sticky card.
        let band_height = sticky_card_bottom + rem * 0.25;
        // Like CSS sticky inside its turn: the next prompt's row pushes the pinned one out.
        // A prompt being edited stays put.
        let push = self
            .turn_layouts
            .range(ix + 2..)
            .next()
            .filter(|_| pinned_edit.is_none())
            .and_then(|(&start, _)| self.list_state.bounds_for_item(start - 1))
            .map_or(Pixels::ZERO, |next| {
                let next_top = next.top() - self.list_state.viewport_bounds().top();
                (band_height - next_top).max(Pixels::ZERO)
            });
        let max_content_width = AgentSettings::get_global(cx).max_content_width;
        let background = cx.theme().colors().editor_background;
        Some(
            v_flex()
                .absolute()
                .top(-push)
                .left_0()
                .w_full()
                .child(
                    h_flex()
                        .w_full()
                        .px_4()
                        .pt_3()
                        .pb_1()
                        .justify_center()
                        .bg(background)
                        .occlude()
                        .child(
                            div()
                                .when_some(max_content_width, |this, max_w| this.max_w(max_w))
                                .w_full()
                                .px_5()
                                .child(card),
                        ),
                )
                // The conversation fades out under the pinned prompt, as in Cursor.
                .child(div().w_full().h_6().bg(linear_gradient(
                    180.,
                    linear_color_stop(background, 0.),
                    linear_color_stop(background.opacity(0.), 1.),
                )))
                .into_any_element(),
        )
    }

    /// Materializes a historical prompt's `MessageEditor` on demand and enters edit mode.
    fn start_editing_user_message(
        &mut self,
        ix: usize,
        edit_in_sticky: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_edit_user_message(ix, cx) {
            return;
        }
        let thread = self.thread.clone();
        let Some(editor) = self
            .entry_view_state
            .update(cx, |state, cx| {
                state.ensure_user_message_editor(ix, &thread, window, cx)
            })
        else {
            return;
        };
        if self.editing_message != Some(ix) {
            self.leave_editing_message(cx);
        }
        self.editing_message = Some(ix);
        self.edit_in_sticky = edit_in_sticky;
        editor.focus_handle(cx).focus(window, cx);
        self.remeasure_edited_rows([ix], cx);
    }

    /// Edits the pinned prompt in place, without scrolling to its row.
    fn edit_pinned_user_message(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.start_editing_user_message(ix, true, window, cx);
    }

    /// Covers the rows after the message being edited, in the column `render_entries` centers
    /// them in. Drawn over the list rather than in each of those rows, so starting or ending an
    /// edit leaves them to replay instead of rebuilding every one of them.
    fn render_editing_backdrop(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let editing_index = self.editing_message?;
        if self.is_subagent() {
            return None;
        }
        let last_index = self.thread.read(cx).entries().len().checked_sub(1)?;
        let viewport = self.list_state.viewport_bounds();
        let top = if self.list_state.item_is_above_viewport(editing_index)? {
            viewport.top()
        } else {
            self.list_state.bounds_for_item(editing_index)?.bottom()
        };
        // Rows below the laid-out ones have no bounds.
        let bottom = self
            .list_state
            .bounds_for_item(last_index)
            .map_or(viewport.bottom(), |bounds| {
                bounds.bottom().min(viewport.bottom())
            });
        if bottom <= top {
            return None;
        }
        let max_content_width = AgentSettings::get_global(cx).max_content_width;
        Some(
            h_flex()
                .absolute()
                .top(top - viewport.top())
                .left_0()
                .w_full()
                .h(bottom - top)
                .px_4()
                .justify_center()
                .child(
                    div()
                        .id("editing-backdrop")
                        .when_some(max_content_width, |this, max_w| this.max_w(max_w))
                        .size_full()
                        // Transparent: editing leaves the conversation readable, as Cursor does;
                        // clicking it still ends the edit, but keeps the draft like any other
                        // focus loss.
                        .block_mouse_except_scroll()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.leave_editing_message(cx);
                            // The backdrop takes no focus, so the edited editor would otherwise
                            // stay focused outside edit mode and clicking it couldn't resume
                            // the edit.
                            this.message_editor.focus_handle(cx).focus(window, cx);
                        })),
                )
                .into_any_element(),
        )
    }

    /// Renders a historical user message without allocating a `MessageEditor` or Markdown `Buffer`.
    fn render_lightweight_user_message(
        &self,
        entry_ix: usize,
        message: &acp_thread::UserMessage,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let has_search_highlights = self.thread_search_visible
            && message
                .content
                .markdowns()
                .next()
                .is_some();
        if has_search_highlights {
            return Self::prompt_text_container(cx)
                .child(self.render_message_content(
                    entry_ix,
                    0,
                    &message.content,
                    false,
                    false,
                    EntryPart::WHOLE,
                    window,
                    cx,
                ))
                .into_any_element();
        }

        let path_style = self
            .project
            .upgrade()
            .map_or_else(util::paths::PathStyle::local, |project| {
                project.read(cx).path_style(cx)
            });
        let decoded_images: Vec<Arc<gpui::Image>> = message
            .content
            .blocks()
            .filter_map(|block| block.image().map(|(image, _)| image.clone()))
            .collect();
        let mut remaining_decoded_images = decoded_images.len();
        let image_attachments: Vec<AnyElement> = decoded_images
            .into_iter()
            .enumerate()
            .map(|(image_index, image)| {
                self.render_lightweight_image_attachment(entry_ix, image_index, image, cx)
            })
            .collect();
        let source_blocks = message.content.source_blocks();
        let source_is_representable = source_blocks
            .iter()
            .all(acp_thread::content::can_convert_to_v1);
        let mut rows = Vec::new();
        let mut children: Vec<AnyElement> = Vec::new();
        let mut mention_ix = 0usize;
        let inline_row = |parts: Vec<AnyElement>| {
            h_flex()
                .min_w_0()
                .flex_wrap()
                .children(parts)
                .into_any_element()
        };
        let text_span = |text: String| div().min_w_0().max_w_full().child(text).into_any_element();

        for block in source_blocks {
            match block {
                acp_v2::ContentBlock::Text(text) if !text.text.is_empty() => {
                    let mut text = text.text.clone();
                    text::LineEnding::normalize(&mut text);
                    if source_blocks.len() == 1 {
                        rows.push(text_span(text));
                        continue;
                    }
                    let Some((first, rest)) = text.split_once('\n') else {
                        children.push(text_span(text));
                        continue;
                    };

                    // Only the first and last lines can share a row with a mention. Keep
                    // the intervening text together even for large pasted code blocks.
                    children.push(text_span(first.to_owned()));
                    rows.push(inline_row(std::mem::take(&mut children)));
                    let last = if let Some((middle, last)) = rest.rsplit_once('\n') {
                        rows.push(text_span(middle.to_owned()));
                        last
                    } else {
                        rest
                    };
                    children.push(text_span(last.to_owned()));
                }
                acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource {
                    resource: acp_v2::EmbeddedResourceResource::TextResourceContents(resource),
                    ..
                }) => {
                    if let Ok(mention_uri) = MentionUri::parse(&resource.uri, path_style) {
                        let ix = mention_ix;
                        mention_ix += 1;
                        children.push(
                            div()
                                .flex_none()
                                .child(
                                    MentionCrease::new(
                                        ("lightweight-user-mention", entry_ix * 1024 + ix),
                                        mention_uri.icon_path(cx),
                                        mention_uri.name(),
                                    )
                                    .mention_uri(Some(mention_uri))
                                    .workspace(Some(self.workspace.clone())),
                                )
                                .into_any_element(),
                        );
                    }
                }
                acp_v2::ContentBlock::ResourceLink(resource) => {
                    if let Ok(mention_uri) = MentionUri::parse(&resource.uri, path_style) {
                        let ix = mention_ix;
                        mention_ix += 1;
                        children.push(
                            div()
                                .flex_none()
                                .child(
                                    MentionCrease::new(
                                        ("lightweight-user-mention", entry_ix * 1024 + ix),
                                        mention_uri.icon_path(cx),
                                        mention_uri.name(),
                                    )
                                    .mention_uri(Some(mention_uri))
                                    .workspace(Some(self.workspace.clone())),
                                )
                                .into_any_element(),
                        );
                    }
                }
                acp_v2::ContentBlock::Image(image) => {
                    if remaining_decoded_images > 0 {
                        remaining_decoded_images -= 1;
                    } else {
                        let mention_uri = image
                            .uri
                            .as_deref()
                            .and_then(|uri| MentionUri::parse(uri, path_style).ok())
                            .unwrap_or_else(|| MentionUri::PastedImage {
                                name: "图片".to_string(),
                            });
                        let ix = mention_ix;
                        mention_ix += 1;
                        children.push(
                            div()
                                .flex_none()
                                .child(MentionCrease::new(
                                    ("lightweight-user-mention", entry_ix * 1024 + ix),
                                    mention_uri.icon_path(cx),
                                    mention_uri.name(),
                                ))
                                .into_any_element(),
                        );
                    }
                }
                _ => {}
            }
        }
        if !children.is_empty() {
            rows.push(inline_row(children));
        }
        if !source_is_representable {
            rows.push(
                div()
                    .w_full()
                    .min_w_0()
                    .text_color(cx.theme().colors().text_muted)
                    .child("[不支持的消息内容 — 此消息无法编辑或重新发送]")
                    .into_any_element(),
            );
        }

        let has_body = !rows.is_empty();
        let body = Self::prompt_text_container(cx).v_flex().children(rows);
        if image_attachments.is_empty() {
            return body.into_any_element();
        }

        v_flex()
            .child(
                h_flex()
                    .flex_none()
                    .flex_wrap()
                    .gap_1p5()
                    .when(has_body, |this| this.pb_2())
                    .children(image_attachments),
            )
            .when(has_body, |this| this.child(body))
            .into_any_element()
    }

    fn render_lightweight_image_attachment(
        &self,
        entry_ix: usize,
        image_index: usize,
        image: Arc<gpui::Image>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let attachment_id = entry_ix * 1024 + image_index;
        let menu_image = image.clone();
        let attachment = div()
            .id(("lightweight-image-attachment", attachment_id))
            .flex_none()
            .size(px(32.))
            .rounded_md()
            .border_1()
            .border_color(cx.theme().colors().border_variant)
            .bg(cx.theme().colors().element_background)
            .overflow_hidden()
            .cursor_pointer()
            .on_click(cx.listener({
                let image = image.clone();
                move |this, _, window, cx| {
                    // Prevent clicking the thumbnail from entering message edit mode.
                    cx.stop_propagation();
                    preview_image_in_workspace(&this.workspace, image.clone(), window, cx);
                }
            }))
            .child(gpui::img(image).size_full().object_fit(ObjectFit::Cover));

        right_click_menu::<ContextMenu>(("lightweight-image-attachment-menu", attachment_id))
            .trigger(move |_, _, _| attachment)
            .menu(move |window, cx| {
                let image = menu_image.clone();
                ContextMenu::build(window, cx, move |menu, _, _| {
                    menu.entry("复制图片", None, move |_, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_image(&image));
                    })
                })
            })
            .into_any_element()
    }

    /// Matches the message editor's font and inset when the editor itself isn't drawn.
    fn prompt_text_container(cx: &App) -> Div {
        let theme_settings = theme_settings::ThemeSettings::get_global(cx);
        let font = theme_settings.agent_ui_font.clone();
        let font_size = theme_settings.agent_ui_font_size(cx);
        div()
            .pl(Self::prompt_text_offset(cx))
            .font(font)
            .text_size(font_size)
            .line_height(font_size * 1.5)
            .text_color(cx.theme().colors().text)
    }

    /// The message editor offsets its text by the font's descent (its gutter margin).
    fn prompt_text_offset(cx: &App) -> Pixels {
        let theme_settings = theme_settings::ThemeSettings::get_global(cx);
        let font_size = theme_settings.agent_ui_font_size(cx);
        -cx.text_system().descent(
            cx.text_system().resolve_font(&theme_settings.agent_ui_font),
            font_size,
        )
    }

    /// How far a prompt card reaches past the assistant's text column on each side, so the
    /// prompt's first character lines up with the assistant's text, as in Cursor: the card's
    /// `px_3` padding, its border, and the editor's text offset.
    fn prompt_card_outset(window: &Window, cx: &App) -> Pixels {
        window.rem_size() * 0.75 + px(1.) + Self::prompt_text_offset(cx)
    }

    /// Renders `part` of an entry; only a long assistant message has more than one.
    fn render_entry(
        &self,
        entry_ix: usize,
        part: EntryPart,
        total_entries: usize,
        entry: &AgentThreadEntry,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let is_thread_bottom = entry_ix + 1 == total_entries;
        let is_indented = entry.is_indented();
        let is_first_indented = is_indented
            && self
                .thread
                .read(cx)
                .entries()
                .get(entry_ix.saturating_sub(1))
                .is_none_or(|entry| !entry.is_indented());

        let mut assistant_message_is_blank = false;

        let turn = self.turn_layout_for_entry(entry_ix);

        let plan_position = turn.and_then(TurnLayout::plan_position);
        let render_plans = |turn: &TurnLayout| {
            let entries = self.thread.read(cx).entries();
            let view_state = self.entry_view_state.read(cx);
            v_flex()
                .w_full()
                .children(turn.plan_entries.iter().filter_map(|&plan_entry| {
                    let AgentThreadEntry::ToolCall(call) = entries.get(plan_entry)? else {
                        return None;
                    };
                    let focus_handle = view_state
                        .entry(plan_entry)
                        .and_then(|entry| entry.focus_handle(cx));
                    Some(
                        div()
                            .when_some(focus_handle, |this, handle| this.track_focus(&handle))
                            .child(self.render_plan_card(call, false, cx)),
                    )
                }))
        };

        // Assistant chunks place their own headers; other steps take theirs above the row.
        let step_view = turn
            .filter(|_| !matches!(entry, AgentThreadEntry::AssistantMessage(_)))
            .map(|turn| self.step_headers(turn, (entry_ix, 0), window, cx));
        let turn_fold = turn
            .filter(|turn| step_view.is_some() && Self::folds_with_turn(turn, (entry_ix, 0)))
            .map(|turn| {
                let estimated_height = self.turn_fold_estimate(turn, [(entry_ix, 0)], window, cx);
                self.place_in_turn_fold(turn, (entry_ix, part.index), estimated_height, window, cx)
            });
        let builds_step = !turn.is_some_and(|turn| turn.plan_entries.contains(&entry_ix))
            && turn_fold.is_none_or(|row| row.fold.builds_content)
            && step_view
                .as_ref()
                .is_none_or(|step| step.view.builds_content());

        let primary = match &entry {
            AgentThreadEntry::UserMessage(message)
                if crate::plan_view::plan_build_request(message).is_some() =>
            {
                self.render_plan_build_message(entry_ix, message, cx)
            }
            AgentThreadEntry::UserMessage(message) => {
                if message.content.source_blocks().is_empty() {
                    return Empty.into_any_element();
                }
                let editor = self
                    .entry_view_state
                    .read(cx)
                    .entry(entry_ix)
                    .and_then(|entry| entry.message_editor())
                    .cloned();

                // Edited in the pinned card instead; drawing the editor here too would let
                // its autoscroll pull the list back to this row.
                let edited_in_sticky =
                    self.edit_in_sticky && self.editing_message == Some(entry_ix);
                let editing =
                    editor.is_some() && self.editing_message == Some(entry_ix) && !edited_in_sticky;
                let editor_focus = editor
                    .as_ref()
                    .is_some_and(|editor| editor.focus_handle(cx).is_focused(window));
                let card_focused = editing && self.editing_card_focus.contains_focused(window, cx);
                let focus_border = Self::card_emphasized_border_color(cx);
                let hover_border = Self::card_emphasized_border_color(cx);
                // Drop shadows render as a dark halo on transparent windows.
                let opaque_window = cx.theme().window_background_appearance()
                    == gpui::WindowBackgroundAppearance::Opaque;
                let is_subagent = self.is_subagent();
                let can_edit = self.thread.read(cx).can_edit_user_message(message, cx);
                let source_is_representable = message
                    .content
                    .source_blocks()
                    .iter()
                    .all(acp_thread::content::can_convert_to_v1);
                let is_editable = can_edit && source_is_representable;
                let agent_name = if is_subagent {
                    "subagents".into()
                } else {
                    self.agent_id.clone()
                };

                let as_heading = !is_indented;
                let is_first_prompt = self.first_user_message == Some(entry_ix);
                let surface_bg = Self::chat_surface_bg(cx);
                let card_border = Self::card_border_color(cx);
                let card_hover_key = self.hover_key("user-message-card", entry_ix);
                let card_hovered = self.is_hovered(&card_hover_key);
                let reveal_on_hover = is_editable && !editing;

                v_flex()
                    .id(("user_message", entry_ix))
                    .map(|this| {
                        if is_first_indented {
                            this.pt_0p5()
                        } else if as_heading && !is_first_prompt {
                            // Whitespace, not a rule, separates turns.
                            this.pt_8()
                        } else if as_heading {
                            this.pt_3()
                        } else {
                            this.pt_2()
                        }
                    })
                    .map(|this| if as_heading { this.pb_2() } else { this.pb_3() })
                    // Matches the assistant rows' `px_5`; the card reaches out past it.
                    .px_5()
                    .gap_1p5()
                    .w_full()
                    .child(
                        div()
                            .relative()
                            .mx(-Self::prompt_card_outset(window, cx))
                            .child(
                                v_flex()
                                    .id(("user-message-card", entry_ix))
                                    .when(editing, |this| this.track_focus(&self.editing_card_focus))
                                    .on_hover(self.track_hover(card_hover_key, window, cx))
                                    .when(editor.is_none() && is_editable, |this| {
                                        this.cursor_text().on_click(cx.listener(
                                            move |this, _, window, cx| {
                                                this.start_editing_user_message(
                                                    entry_ix, false, window, cx,
                                                );
                                            },
                                        ))
                                    })
                                    .map(|this| {
                                        if editing && is_editable {
                                            this.pt_3().pb_2()
                                        } else {
                                            this.py_2p5()
                                        }
                                    })
                                    .px_3()
                                    .rounded(px(10.))
                                    .border_1()
                                    .bg(surface_bg)
                                    .border_color(card_border)
                                    .when(is_indented, |this| {
                                        this.when(opaque_window, |this| this.shadow_sm())
                                    })
                                    .map(|this| {
                                        if !is_editable {
                                            if is_subagent {
                                                return this.border_dashed();
                                            }
                                            return this;
                                        }
                                        if card_focused {
                                            return this.border_color(focus_border);
                                        }
                                        if editing {
                                            return this.border_dashed();
                                        }
                                        this
                                    })
                                    .text_xs()
                                    .map(|this| {
                                        if let Some(editor) = editor.as_ref() {
                                            if edited_in_sticky {
                                                this.child(
                                                    Self::prompt_text_container(cx)
                                                        .child(editor.read(cx).text(cx)),
                                                )
                                            } else {
                                                this.child(editor.clone().into_any_element())
                                            }
                                        } else {
                                            this.child(self.render_lightweight_user_message(
                                                entry_ix,
                                                message,
                                                window,
                                                cx,
                                            ))
                                        }
                                    })
                                    .when_some(
                                        (editing && is_editable).then_some(editor).flatten(),
                                        |this, editor| {
                                            this.child(
                                                h_flex()
                                                    .w_full()
                                                    .min_w_0()
                                                    .pt_3()
                                                    .gap_1()
                                                    .justify_between()
                                                    .child(self.render_composer_selectors(cx))
                                                    .child(
                                                        h_flex().flex_none().ml_auto().child(
                                                            self.render_edit_send_button(
                                                                entry_ix,
                                                                editor,
                                                                cx,
                                                            ),
                                                        ),
                                                    ),
                                            )
                                        },
                                    )
                                    // A spring instead of a `.hover()` style, so the card reveal
                                    // eases in and out rather than snapping.
                                    .with_spring(
                                        ("user-message-card-hover", entry_ix),
                                        spring_to(
                                            HOVER_SPRING,
                                            if card_hovered { 1. } else { 0. },
                                        ),
                                        move |card, progress| {
                                            let progress = progress.clamp(0., 1.);
                                            card.when(reveal_on_hover, |card| {
                                                card.border_color(gpui::Interpolate::interpolate(
                                                    card_border,
                                                    hover_border,
                                                    progress,
                                                ))
                                            })
                                        },
                                    )
                            )
                            .when(editor_focus && !is_editable, |this| {
                                    this.child(
                                        h_flex()
                                            .absolute()
                                            .top_neg_3p5()
                                            .right_3()
                                            .gap_1()
                                            .rounded_md()
                                            .border_1()
                                            .border_color(cx.theme().colors().border_variant)
                                            .bg(Self::chat_surface_bg(cx))
                                            .overflow_hidden()
                                            .border_dashed()
                                            .child(IconButton::new("non_editable", IconName::PencilUnavailable)
                                                .icon_size(IconSize::Small)
                                                .icon_color(Color::Muted)
                                                .style(ButtonStyle::Transparent)
                                                .tooltip(Tooltip::element({
                                                    let agent_name = agent_name.clone();
                                                    move |_, _| {
                                                        v_flex()
                                                            .gap_1()
                                                            .child(Label::new("不可用编辑"))
                                                            .child(
                                                                div().max_w_64().child(
                                                                    Label::new(if source_is_representable {
                                                                        format!(
                                                                            "{} 尚不支持编辑之前的消息。",
                                                                            agent_name
                                                                        )
                                                                    } else {
                                                                        "此消息包含不支持的内容,无法编辑或重新发送。".to_string()
                                                                    })
                                                                    .size(LabelSize::Small)
                                                                    .color(Color::Muted),
                                                                ),
                                                            )
                                                            .into_any_element()
                                                    }
                                                }))),
                                    )
                            }),
                    )
                    .into_any()
            }
            AgentThreadEntry::AssistantMessage(AssistantMessage {
                chunks,
                indented: _,
                is_subagent_output: _,
            }) => {
                let mut is_blank = true;
                let is_last = entry_ix + 1 == total_entries;
                let is_streaming_entry =
                    is_last && matches!(self.thread.read(cx).status(), ThreadStatus::Generating);
                let last_chunk_ix = chunks.len().saturating_sub(1);

                let mut steps = Vec::new();
                let mut turn_header = None;
                for (chunk_ix, chunk) in chunks.iter().enumerate() {
                    let block = match chunk {
                        AssistantMessageChunk::Message { block, .. }
                        | AssistantMessageChunk::Thought { block, .. } => block,
                    };
                    if !block.visible_content(cx) {
                        continue;
                    }
                    is_blank = false;
                    if !part.has_chunk(chunk_ix) {
                        continue;
                    }
                    let step = match turn {
                        Some(turn) => self.step_headers(turn, (entry_ix, chunk_ix), window, cx),
                        None => StepHeaders {
                            turn_header: None,
                            headers: Vec::new(),
                            view: StepView::Shown,
                        },
                    };
                    // A chunk split across rows has its headers above its first row.
                    let headers = if part.begins_chunk(chunk_ix) {
                        turn_header = turn_header.or(step.turn_header);
                        step.headers
                    } else {
                        Vec::new()
                    };
                    steps.push((chunk_ix, chunk, step.view, headers));
                }

                assistant_message_is_blank = is_blank;
                let folds_with_turn = |chunk_ix: usize| {
                    turn.is_some_and(|turn| Self::folds_with_turn(turn, (entry_ix, chunk_ix)))
                };
                let turn_fold = turn.and_then(|turn| {
                    let mut process = steps
                        .iter()
                        .map(|(chunk_ix, ..)| (entry_ix, *chunk_ix))
                        .filter(|pos| Self::folds_with_turn(turn, *pos))
                        .peekable();
                    if process.peek().is_none() {
                        self.leave_turn_fold(turn, (entry_ix, part.index));
                        return None;
                    }
                    let estimated_height = self.turn_fold_estimate(turn, process, window, cx);
                    Some(self.place_in_turn_fold(
                        turn,
                        (entry_ix, part.index),
                        estimated_height,
                        window,
                        cx,
                    ))
                });

                let render_chunk = |chunk_ix: usize,
                                    chunk: &AssistantMessageChunk,
                                    is_entering: bool| {
                    let piece = match chunk {
                        AssistantMessageChunk::Message { block, .. } => div()
                            .id(("assistant-message-chunk", chunk_ix))
                            .child(self.render_message_content(
                                entry_ix,
                                chunk_ix,
                                block,
                                false,
                                is_entering,
                                part,
                                window,
                                cx,
                            ))
                            .into_any_element(),
                        AssistantMessageChunk::Thought { block, .. } => self.render_thinking_block(
                            entry_ix,
                            chunk_ix,
                            block,
                            is_streaming_entry && chunk_ix == last_chunk_ix,
                            window,
                            cx,
                        ),
                    };
                    // Markdown animates its own text as it streams in, since it has nothing to
                    // show until it parses.
                    let enters_with_text = match chunk {
                        AssistantMessageChunk::Message { block, .. } => {
                            block.blocks().all(|block| block.markdown().is_some())
                        }
                        AssistantMessageChunk::Thought { .. } => false,
                    };
                    // The rows continuing a chunk come into view with its first.
                    if is_entering && !enters_with_text && part.begins_chunk(chunk_ix) {
                        fade_on_mount(turn_enter_id("step", (entry_ix, chunk_ix)), piece)
                            .into_any_element()
                    } else {
                        piece
                    }
                };
                // The rows of a split message meet without padding between them.
                let render_row = |pieces: Vec<AnyElement>, has_gap: bool| {
                    v_flex()
                        .px_5()
                        .when(part.is_first(), |this| this.pt_1p5())
                        .when(part.is_last(), |this| this.pb_1p5())
                        .when(is_thread_bottom && part.is_last(), |this| {
                            if is_streaming_entry {
                                this.pb_0p5()
                            } else {
                                this.pb_4()
                            }
                        })
                        .w_full()
                        .text_ui(cx)
                        .child(
                            v_flex()
                                .w_full()
                                .when(has_gap, |this| this.gap_3())
                                .children(pieces),
                        )
                        .when_some(
                            part.is_first()
                                .then(|| {
                                    self.entry_view_state
                                        .read(cx)
                                        .entry(entry_ix)
                                        .and_then(|entry| entry.focus_handle(cx))
                                })
                                .flatten(),
                            |this, handle| this.track_focus(&handle),
                        )
                        .into_any()
                };

                // Spacing lives on the pieces, so a folded step takes its spacing with it.
                let push_pieces =
                    |steps: Vec<(usize, &AssistantMessageChunk, StepView, Vec<AnyElement>)>,
                     pieces: &mut Vec<AnyElement>,
                     has_leading_piece: &mut bool| {
                        for (chunk_ix, chunk, view, headers) in steps {
                            for header in headers {
                                pieces.push(spaced_piece(header, *has_leading_piece));
                                *has_leading_piece = true;
                            }
                            if plan_position == Some((entry_ix, chunk_ix))
                                && part.begins_chunk(chunk_ix)
                                && let Some(turn) = turn
                            {
                                pieces.push(spaced_piece(
                                    render_plans(turn).into_any_element(),
                                    *has_leading_piece,
                                ));
                                *has_leading_piece = true;
                            }
                            match view {
                                StepView::Shown | StepView::Entering => {
                                    pieces.push(spaced_piece(
                                        render_chunk(chunk_ix, chunk, view.is_entering()),
                                        *has_leading_piece,
                                    ));
                                    *has_leading_piece = true;
                                }
                                StepView::Grouped(step) => {
                                    let has_leading_piece = *has_leading_piece;
                                    pieces.push(self.render_grouped_step(
                                        (entry_ix, chunk_ix),
                                        step,
                                        window,
                                        cx,
                                        || {
                                            div()
                                                .w_full()
                                                .map(|this| {
                                                    if has_leading_piece {
                                                        this.pt_3()
                                                    } else {
                                                        this.pb_3()
                                                    }
                                                })
                                                .child(render_chunk(
                                                    chunk_ix,
                                                    chunk,
                                                    step.entering,
                                                ))
                                                .into_any_element()
                                        },
                                    ));
                                }
                            }
                        }
                    };
                // A row of nothing but grouped steps folds whole, so its padding folds with it.
                let render_steps =
                    |steps: Vec<(usize, &AssistantMessageChunk, StepView, Vec<AnyElement>)>| {
                        let folds_whole_row = steps.iter().all(|(_, _, view, headers)| {
                            headers.is_empty() && matches!(view, StepView::Grouped(_))
                        });
                        let row_step =
                            steps.first().and_then(|(chunk_ix, _, view, _)| match view {
                                StepView::Grouped(step) if folds_whole_row => {
                                    Some((*chunk_ix, *step))
                                }
                                _ => None,
                            });

                        if let Some((chunk_ix, step)) = row_step {
                            self.render_grouped_step((entry_ix, chunk_ix), step, window, cx, || {
                                let pieces = steps
                                    .into_iter()
                                    .map(|(chunk_ix, chunk, view, _)| {
                                        render_chunk(chunk_ix, chunk, view.is_entering())
                                    })
                                    .collect();
                                render_row(pieces, true)
                            })
                        } else {
                            let mut pieces = Vec::new();
                            push_pieces(steps, &mut pieces, &mut false);
                            if pieces.is_empty() {
                                Empty.into_any()
                            } else {
                                render_row(pieces, false)
                            }
                        }
                    };

                match turn_fold {
                    None => render_steps(steps),
                    // The turn folds the whole row, its padding included.
                    Some(row)
                        if turn_header.is_none()
                            && steps.iter().all(|(chunk_ix, ..)| folds_with_turn(*chunk_ix)) =>
                    {
                        self.render_turn_fold_row(row, window, cx, || render_steps(steps))
                    }
                    // The work header and the final answer stay while the process between them
                    // folds, along with the spacing that only shows next to it.
                    Some(row) => {
                        let has_turn_header = turn_header.is_some();
                        let (process, final_answer): (Vec<_>, Vec<_>) = steps
                            .into_iter()
                            .partition(|(chunk_ix, ..)| folds_with_turn(*chunk_ix));
                        let has_final_answer = !final_answer.is_empty();
                        let mut pieces = turn_header
                            .map(|header| spaced_piece(header, false))
                            .into_iter()
                            .collect::<Vec<_>>();
                        pieces.push(self.render_turn_fold_row(row, window, cx, || {
                            let mut process_pieces = Vec::new();
                            let mut has_leading_piece = has_turn_header;
                            push_pieces(process, &mut process_pieces, &mut has_leading_piece);
                            v_flex()
                                .w_full()
                                .children(process_pieces)
                                .when(
                                    has_leading_piece && !has_turn_header && has_final_answer,
                                    |this| this.pb_3(),
                                )
                                .into_any_element()
                        }));
                        let mut has_leading_piece = has_turn_header;
                        push_pieces(final_answer, &mut pieces, &mut has_leading_piece);
                        render_row(pieces, false)
                    }
                }
            }
            AgentThreadEntry::ToolCall(_) if !builds_step => Empty.into_any(),
            AgentThreadEntry::ToolCall(tool_call) => {
                // A canceled tool call that produced visible output is still worth
                // showing, but one that was canceled before producing anything just
                // renders as a useless "已取消" card — hide those entirely.
                if !tool_call_has_visible_content(tool_call, cx) {
                    return Empty.into_any();
                }

                let is_inline = self.is_inline_tool_call(tool_call, cx);
                let is_live_turn = turn.is_some_and(|turn| turn.is_live);
                let rendered = self.render_any_tool_call(
                    self.thread.read(cx).session_id(),
                    entry_ix,
                    tool_call,
                    &self.focus_handle(cx),
                    if is_inline {
                        ToolCallLayout::Embedded
                    } else {
                        ToolCallLayout::Standalone
                    },
                    is_live_turn,
                    window,
                    cx,
                );
                let rendered = if let Some(handle) = self
                    .entry_view_state
                    .read(cx)
                    .entry(entry_ix)
                    .and_then(|entry| entry.focus_handle(cx))
                {
                    rendered.track_focus(&handle).into_any()
                } else {
                    rendered.into_any()
                };
                if is_inline {
                    div()
                        .ml_5()
                        .mr_5()
                        .py_0p5()
                        .child(div().pb(px(1.)).child(rendered))
                        .into_any_element()
                } else {
                    rendered
                }
            }
            AgentThreadEntry::Elicitation(elicitation_id) => {
                let thread = self.thread.read(cx);
                if self.transcript_only(cx) && let Some((_, request)) = thread.elicitation(elicitation_id) {
                    div().px_5().py_1().child(Label::new(request.request.message.clone())).into_any()
                } else if let Some((_, elicitation)) = thread.elicitation(elicitation_id)
                    && should_render_elicitation(elicitation)
                    && !is_docked_elicitation(elicitation)
                {
                    let elicitation =
                        self.render_elicitation(entry_ix, elicitation, cx.weak_entity(), cx);

                    if let Some(handle) = self
                        .entry_view_state
                        .read(cx)
                        .entry(entry_ix)
                        .and_then(|entry| entry.focus_handle(cx))
                    {
                        elicitation.track_focus(&handle).into_any()
                    } else {
                        elicitation.into_any()
                    }
                } else {
                    Empty.into_any()
                }
            }
            AgentThreadEntry::ContextCompaction(compaction) => {
                self.render_context_compaction(entry_ix, compaction, window, cx)
            }
            AgentThreadEntry::SessionMessage(message) => {
                let session_message =
                    match acp_subagent_card(self.thread.read(cx), entry_ix, message, cx) {
                        Some(card) => self.render_acp_subagent_card(entry_ix, &card, window, cx),
                        None => self.render_session_message(entry_ix, message, window, cx),
                    };
                if let Some(handle) = self
                    .entry_view_state
                    .read(cx)
                    .entry(entry_ix)
                    .and_then(|entry| entry.focus_handle(cx))
                {
                    session_message.track_focus(&handle).into_any()
                } else {
                    session_message.into_any()
                }
            }
        };

        // Assistant chunks animate their own content; prompts must remain visible in the pinned
        // slot. Keep the turn and group headers outside the entrance so a tool waiting for its
        // label cannot hide or collapse the summary above it.
        let enter = if matches!(
            entry,
            AgentThreadEntry::AssistantMessage(_) | AgentThreadEntry::UserMessage(_)
        ) || (!builds_step && matches!(entry, AgentThreadEntry::ToolCall(_)))
        {
            None
        } else {
            self.entry_enter_progress(entry_ix, Some(entry), window, cx)
        };
        let primary = match enter {
            Some((enter_progress, natural_height)) => {
                let rising = div()
                    .w_full()
                    .relative()
                    .top(ENTRANCE_RISE * (1. - enter_progress))
                    .opacity(enter_progress)
                    .child(primary);
                // Reserve space gradually rather than pushing the rows above up in one frame
                // while the list follows the tail.
                if matches!(entry, AgentThreadEntry::ToolCall(_)) {
                    v_flex()
                        .w_full()
                        .overflow_hidden()
                        .h(natural_height.get() * enter_progress)
                        .on_children_prepainted(move |bounds, _, _| {
                            if let Some(bounds) = bounds.first() {
                                natural_height.set(bounds.size.height);
                            }
                        })
                        .child(div().w_full().flex_none().child(rising))
                        .into_any_element()
                } else {
                    rising.into_any_element()
                }
            }
            None => primary,
        };

        let primary = match step_view {
            Some(StepHeaders {
                turn_header,
                headers,
                view,
            }) => {
                let step = if view == StepView::Shown && headers.is_empty() {
                    primary
                } else {
                    v_flex()
                        .w_full()
                        .children(
                            headers
                                .into_iter()
                                .map(|header| div().px_5().py_0p5().child(header)),
                        )
                        .map(|this| match view {
                            StepView::Shown | StepView::Entering => this.child(primary),
                            StepView::Grouped(step) => this.child(self.render_grouped_step(
                                (entry_ix, 0),
                                step,
                                window,
                                cx,
                                || primary,
                            )),
                        })
                        .into_any_element()
                };
                let step = match turn_fold {
                    Some(row) => self.render_turn_fold_row(row, window, cx, || step),
                    None => step,
                };
                match turn_header {
                    // The work header stays while the step under it folds.
                    Some(turn_header) => v_flex()
                        .w_full()
                        .child(div().px_5().py_0p5().child(turn_header))
                        .child(step)
                        .into_any_element(),
                    None => step,
                }
            }
            None => primary,
        };

        let is_subagent_output = self.is_subagent()
            && part.is_first()
            && matches!(entry, AgentThreadEntry::AssistantMessage(msg) if msg.is_subagent_output);

        let primary = if is_subagent_output {
            v_flex()
                .w_full()
                .child(
                    h_flex()
                        .id("subagent_output")
                        .px_5()
                        .py_1()
                        .gap_2()
                        .child(Divider::horizontal())
                        .child(
                            h_flex()
                                .gap_1()
                                .child(
                                    Icon::new(IconName::ForwardArrowUp)
                                        .color(Color::Muted)
                                        .size(IconSize::Small),
                                )
                                .child(
                                    Label::new("子代理输出")
                                        .size(LabelSize::Custom(self.tool_name_font_size()))
                                        .color(Color::Muted),
                                ),
                        )
                        .child(Divider::horizontal())
                        .tooltip(Tooltip::text(
                            "此行下方的所有内容都是从此子代理发送到主代理的输出。",
                        )),
                )
                .child(primary)
                .into_any_element()
        } else {
            primary
        };

        let thread = self.thread.clone();

        let primary = if plan_position == Some((entry_ix, 0))
            && let Some(turn) = turn.filter(|turn| turn.final_answer.is_none())
        {
            v_flex()
                .w_full()
                .child(primary)
                .child(render_plans(turn).px_5())
                .into_any_element()
        } else {
            primary
        };

        let primary = if is_indented {
            let line_top = if is_first_indented && part.is_first() {
                rems_from_px(-12.0_f32)
            } else {
                rems_from_px(0.0_f32)
            };

            div()
                .relative()
                .w_full()
                .pl_5()
                .bg(cx.theme().colors().editor_background.opacity(0.2))
                .child(
                    div()
                        .absolute()
                        .left(rems_from_px(18.0_f32))
                        .top(line_top)
                        .bottom_0()
                        .w_px()
                        .bg(cx.theme().colors().border.opacity(0.6)),
                )
                .child(primary)
                .into_any_element()
        } else {
            primary
        };

        let is_generating = matches!(thread.read(cx).status(), ThreadStatus::Generating);

        let is_turn_end = Self::entry_is_finalized_turn_end(thread.read(cx).entries(), entry_ix)
            .unwrap_or(!is_generating);

        // A split message shows the turn's controls below its last row.
        let primary = if is_turn_end && !assistant_message_is_blank && part.is_last() {
            let user_message_index = {
                let thread = thread.read(cx);
                thread
                    .entries()
                    .iter()
                    .take(entry_ix)
                    .rposition(|entry| thread.is_user_authored_scroll_target(entry))
            };

            let is_thread_bottom = entry_ix + 1 == total_entries;
            // Earlier turns only reveal their actions while hovered; the latest turn keeps them visible.
            let hover_key = (!is_thread_bottom).then(|| self.hover_key("turn-end", entry_ix));
            let reveal = hover_key.as_ref().map(|key| self.is_hovered(key));

            v_flex()
                .id(("turn-end", entry_ix))
                .w_full()
                .when_some(hover_key, |this, key| {
                    this.on_hover(self.track_hover(key, window, cx))
                })
                .child(primary)
                .child(self.render_thread_controls(
                    &thread,
                    entry_ix,
                    ThreadControlsPosition::TurnEnd {
                        user_message_index,
                        is_thread_bottom,
                    },
                    reveal,
                    window,
                    cx,
                ))
                .into_any_element()
        } else {
            primary
        };

        if entry_ix + 1 == total_entries && !matches!(entry, AgentThreadEntry::AssistantMessage(_))
        {
            v_flex()
                .w_full()
                .child(primary)
                .child(self.render_thread_controls(
                    &thread,
                    entry_ix,
                    ThreadControlsPosition::ThreadBottom,
                    None,
                    window,
                    cx,
                ))
                .into_any_element()
        } else {
            primary
        }
    }

    fn render_elicitation(
        &self,
        entry_ix: usize,
        elicitation: &Elicitation,
        owner: WeakEntity<Self>,
        cx: &App,
    ) -> Div {
        ElicitationCard::new(
            entry_ix,
            elicitation,
            self.agent_display_name.clone(),
            self.elicitation_form_states.get(&elicitation.id),
            Self::elicitation_card_handlers(owner),
        )
        .form_source(
            self.is_subagent()
                .then(|| subagent_label(self.thread.read(cx))),
        )
        .render(cx)
    }

    fn render_docked_elicitation(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let requests = &self.conversation.read(cx).elicitation_requests;
        let local = requests
            .get(&self.session_id)
            .and_then(|ids| self.render_session_form(ids, cx.weak_entity(), cx));
        if local.is_some() || self.is_subagent() || requests.is_empty() {
            return local;
        }

        // Collaboration transcripts are read-only. Keep the form state and callbacks on
        // the requesting view even when the root composer displays its questions.
        let server = self.server_view.upgrade()?;
        requests.iter().find_map(|(session_id, ids)| {
            if session_id == &self.session_id {
                return None;
            }
            let owner = server.read(cx).thread_view(session_id)?;
            owner.read(cx).render_session_form(ids, owner.downgrade(), cx)
        })
    }

    fn render_session_form(
        &self,
        ids: &[ElicitationEntryId],
        owner: WeakEntity<Self>,
        cx: &App,
    ) -> Option<AnyElement> {
        let thread = self.thread.read(cx);
        let (entry_ix, elicitation) = ids
            .iter()
            .filter_map(|id| thread.elicitation(id))
            .find(|(_, elicitation)| is_docked_elicitation(elicitation))?;

        let card = self.render_elicitation(entry_ix, elicitation, owner, cx);
        let card = match self
            .entry_view_state
            .read(cx)
            .entry(entry_ix)
            .and_then(|entry| entry.focus_handle(cx))
        {
            Some(handle) => card.track_focus(&handle).into_any_element(),
            None => card.into_any_element(),
        };
        Some(elicitation_tray(&elicitation.id, card, cx))
    }

    fn elicitation_card_handlers(view: WeakEntity<Self>) -> ElicitationCardHandlers {
        ElicitationCardHandlers::new(
            {
                let view = view.clone();
                move |elicitation_id, window, cx| {
                    view.update(cx, |this, cx| {
                        this.submit_elicitation(elicitation_id, window, cx);
                    })
                    .log_err();
                }
            },
            {
                let view = view.clone();
                move |elicitation_id, window, cx| {
                    view.update(cx, |this, cx| {
                        this.decline_elicitation(elicitation_id, window, cx);
                    })
                    .log_err();
                }
            },
            {
                let view = view.clone();
                move |elicitation_id, window, cx| {
                    view.update(cx, |this, cx| {
                        this.cancel_elicitation(elicitation_id, window, cx);
                    })
                    .log_err();
                }
            },
            {
                let view = view.clone();
                move |elicitation_id, window, cx| {
                    view.update(cx, |this, cx| {
                        this.dismiss_url_elicitation(elicitation_id, window, cx);
                    })
                    .log_err();
                }
            },
            move |_elicitation_id, url, _window, cx| cx.open_url(&url),
            {
                let view = view.clone();
                move |elicitation_id, field_name, value, cx| {
                    view.update(cx, |this, cx| {
                        if let Some(form) = this.elicitation_form_states.get_mut(&elicitation_id) {
                            form.set_boolean(&field_name, value);
                            cx.notify();
                        }
                    })
                    .log_err();
                }
            },
            {
                let view = view.clone();
                move |elicitation_id, field_name, value, cx| {
                    view.update(cx, |this, cx| {
                        if let Some(form) = this.elicitation_form_states.get_mut(&elicitation_id) {
                            form.set_single_select(&field_name, value, cx);
                            cx.notify();
                        }
                    })
                    .log_err();
                }
            },
            move |elicitation_id, field_name, value, selected, cx| {
                view.update(cx, |this, cx| {
                    if let Some(form) = this.elicitation_form_states.get_mut(&elicitation_id) {
                        form.set_multi_select(&field_name, value, selected);
                        cx.notify();
                    }
                })
                .log_err();
            },
        )
    }

    /// A turn ends when no further assistant output (message or tool call)
    /// follows before the next user message, and it's finalized once a user
    /// message follows it.
    fn entry_is_finalized_turn_end(entries: &[AgentThreadEntry], entry_ix: usize) -> Option<bool> {
        if !matches!(
            entries.get(entry_ix),
            Some(AgentThreadEntry::AssistantMessage(_))
        ) {
            return Some(false);
        }

        for entry in &entries[entry_ix + 1..] {
            match entry {
                AgentThreadEntry::UserMessage(_) => return Some(true),
                AgentThreadEntry::AssistantMessage(_) | AgentThreadEntry::ToolCall(_) => {
                    return Some(false);
                }
                _ => {}
            }
        }

        None
    }

    fn render_thread_controls(
        &self,
        thread: &Entity<AcpThread>,
        entry_ix: usize,
        position: ThreadControlsPosition,
        reveal: Option<bool>,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let (user_message_index, is_thread_bottom) = match position {
            ThreadControlsPosition::TurnEnd {
                user_message_index,
                is_thread_bottom,
            } => (user_message_index, is_thread_bottom),
            ThreadControlsPosition::ThreadBottom => (None, true),
        };

        let is_generating = matches!(thread.read(cx).status(), ThreadStatus::Generating);
        let needs_confirmation = thread.read(cx).is_waiting_for_confirmation()
            || self.has_pending_request_elicitation(cx);

        if is_thread_bottom && (is_generating || needs_confirmation) {
            return Empty.into_any_element();
        }

        // Not `Some(entry_ix)` for turn ends: a turn that only has thoughts would copy nothing
        // but still show the copied state. The search stops at `entry_ix` when it has text.
        let copy_response_button =
            Self::agent_message_copy_index(thread.read(cx).entries(), entry_ix, cx).map(
                |response_index| {
                    let thread = thread.clone();
                    CopyButton::new(("copy_agent_response", entry_ix), "")
                        .icon_size(IconSize::Small)
                        .tooltip_label("复制此 Agent 响应")
                        .custom_on_click(move |_, cx| {
                            let entries = thread.read(cx).entries();
                            if let Some(text) =
                                Self::get_agent_message_content(entries, response_index, cx)
                            {
                                cx.write_to_clipboard(ClipboardItem::new_string(text));
                            }
                        })
                },
            );

        let fork_button = if self.as_native_thread(cx).is_some() && !self.is_subagent() {
            let next_user_message_id = thread
                .read(cx)
                .entries()
                .iter()
                .skip(entry_ix + 1)
                .find_map(|entry| match entry {
                    AgentThreadEntry::UserMessage(message) => Some(message.client_id.clone()),
                    _ => None,
                });
            // Without a following user message the fork copies the whole thread.
            let fork_point = match next_user_message_id {
                Some(client_id) => client_id.map(Some),
                None => Some(None),
            };
            fork_point.map(|before_user_message_id| {
                IconButton::new(("fork_thread", entry_ix), IconName::Fork)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Muted)
                    .tooltip(Tooltip::text("派生对话"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.fork_thread(before_user_message_id.clone(), window, cx);
                    }))
            })
        } else {
            None
        };

        let scroll_to_recent_user_prompt = IconButton::new(
            ("scroll_to_recent_user_prompt", entry_ix),
            IconName::UserArrowUp,
        )
        .icon_size(IconSize::Small)
        .icon_color(Color::Muted)
        .tooltip(Tooltip::text("滚动到用户消息"))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.scroll_to_user_message_index(user_message_index, cx);
        }));

        let scroll_to_top = is_thread_bottom.then(|| {
            IconButton::new(("scroll_to_top", entry_ix), IconName::ArrowUp)
                .icon_size(IconSize::Small)
                .icon_color(Color::Muted)
                .tooltip(Tooltip::text("滚动到顶部"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.scroll_to_top(cx);
                }))
        });

        let controls_hover_key = self.hover_key("turn-controls", entry_ix);
        let controls_hovered = self.is_hovered(&controls_hover_key);
        let target_opacity = if reveal == Some(false) {
            0.
        } else if controls_hovered {
            1.
        } else {
            0.4
        };

        h_flex()
            .id(("turn-controls", entry_ix))
            .on_hover(self.track_hover(controls_hover_key, window, cx))
            .w_full()
            .py_1p5()
            .px_4()
            .justify_end()
            .when_some(fork_button, |this, button| this.child(button))
            .when_some(copy_response_button, |this, button| this.child(button))
            .child(scroll_to_recent_user_prompt)
            .when_some(scroll_to_top, |this, button| this.child(button))
            .with_spring(
                ("turn-controls-opacity", entry_ix),
                spring_to(HOVER_SPRING, target_opacity),
                |controls, opacity| {
                    controls
                        .opacity(opacity.clamp(0., 1.))
                        .when(opacity <= 0.001, |controls| controls.invisible())
                },
            )
            .into_any_element()
    }

    fn fork_thread(
        &mut self,
        before_user_message_id: Option<acp_thread::ClientUserMessageId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(native_thread) = self.as_native_thread(cx) else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx) else {
            return;
        };
        panel.update(cx, |panel, cx| {
            panel.fork_native_thread(native_thread, before_user_message_id, window, cx);
        });
    }

    fn render_request_elicitations(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        let server_view = self.server_view.clone();
        let handlers_view = server_view.clone();
        server_view
            .read_with(cx, |server_view, cx| {
                let Some(connection) = server_view.request_elicitation_connection() else {
                    return Vec::new();
                };
                server_view.render_request_elicitations(&connection, handlers_view, cx)
            })
            .unwrap_or_default()
    }

    pub(crate) fn scroll_to_user_message_index(
        &mut self,
        user_message_index: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let thread = self.thread.read(cx);
        let entries = thread.entries();
        if entries.is_empty() {
            return;
        }

        // Scroll to the provided user message, or fall back to the most recent one.
        // (Fallback: if no user message exists, scroll to the bottom.)
        if let Some(ix) = user_message_index.or_else(|| {
            entries
                .iter()
                .rposition(|entry| thread.is_user_authored_scroll_target(entry))
        }) {
            self.list_state.scroll_to(ListOffset {
                item_ix: ix,
                offset_in_item: px(0.0),
            });
            cx.notify();
        } else {
            self.scroll_to_end(cx);
        }
    }

    pub fn scroll_to_end(&mut self, cx: &mut Context<Self>) {
        self.list_state.scroll_to_end();
        cx.notify();
    }

    pub(crate) fn scroll_to_entry(&mut self, entry_ix: usize, cx: &mut Context<Self>) {
        self.list_state.scroll_to(ListOffset {
            item_ix: entry_ix,
            offset_in_item: px(0.),
        });
        cx.notify();
    }

    pub(crate) fn scroll_to_top(&mut self, cx: &mut Context<Self>) {
        self.list_state.scroll_to(ListOffset::default());
        cx.notify();
    }

    fn scroll_output_page_up(
        &mut self,
        _: &ScrollOutputPageUp,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let page_height = self.list_state.viewport_bounds().size.height;
        self.list_state.scroll_by(-page_height * 0.9);
        cx.notify();
    }

    fn scroll_output_page_down(
        &mut self,
        _: &ScrollOutputPageDown,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let page_height = self.list_state.viewport_bounds().size.height;
        self.list_state.scroll_by(page_height * 0.9);
        cx.notify();
    }

    fn scroll_output_line_up(
        &mut self,
        _: &ScrollOutputLineUp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.list_state.scroll_by(-window.line_height() * 3.);
        cx.notify();
    }

    fn scroll_output_line_down(
        &mut self,
        _: &ScrollOutputLineDown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.list_state.scroll_by(window.line_height() * 3.);
        cx.notify();
    }

    fn scroll_output_to_top(
        &mut self,
        _: &ScrollOutputToTop,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.scroll_to_top(cx);
    }

    fn scroll_output_to_bottom(
        &mut self,
        _: &ScrollOutputToBottom,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.scroll_to_end(cx);
    }

    fn scroll_output_to_previous_message(
        &mut self,
        _: &ScrollOutputToPreviousMessage,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let thread = self.thread.read(cx);
        let entries = thread.entries();
        let current_ix = self.list_state.logical_scroll_top().item_ix;
        if let Some(target_ix) = (0..current_ix).rev().find(|&i| {
            entries
                .get(i)
                .is_some_and(|entry| thread.is_user_authored_scroll_target(entry))
        }) {
            self.list_state.scroll_to(ListOffset {
                item_ix: target_ix,
                offset_in_item: px(0.),
            });
            cx.notify();
        }
    }

    fn scroll_output_to_next_message(
        &mut self,
        _: &ScrollOutputToNextMessage,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let thread = self.thread.read(cx);
        let entries = thread.entries();
        let current_ix = self.list_state.logical_scroll_top().item_ix;
        if let Some(target_ix) = (current_ix + 1..entries.len()).find(|&i| {
            entries
                .get(i)
                .is_some_and(|entry| thread.is_user_authored_scroll_target(entry))
        }) {
            self.list_state.scroll_to(ListOffset {
                item_ix: target_ix,
                offset_in_item: px(0.),
            });
            cx.notify();
        }
    }

    fn refresh_thread_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.thread_search_visible {
            return;
        }
        if let Some(bar) = self.thread_search_bar.clone() {
            bar.update(cx, |bar, cx| bar.update_matches(window, cx));
        }
    }

    /// Releases materialized diff views, idle historical user-message editors,
    /// Markdown rendering caches, and transient buffers when this thread is hidden or parked.
    pub(crate) fn release_transient_caches(&mut self, cx: &mut Context<Self>) {
        let thread = self.thread.clone();
        let editing_message = self.editing_message;
        self.entry_view_state.update(cx, |state, cx| {
            state.release_all_finalized_diff_views(&thread, cx);
            state.release_idle_user_message_editors(editing_message);
        });
        self.thread.update(cx, |thread, cx| {
            thread.release_markdown_caches(cx);
            thread.clear_transient_buffers();
        });
    }

    /// Hides the thread search bar, clears its highlights, and returns focus to
    /// the message editor. Returns `true` if the search bar was visible.
    pub(crate) fn close_thread_search(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.thread_search_visible {
            return false;
        }

        if let Some(bar) = self.thread_search_bar.clone() {
            bar.update(cx, |bar, cx| bar.clear_highlights(cx));
        }

        self.thread_search_visible = false;
        // Search opens every folded turn and step group; closing folds them again.
        self.list_state
            .remeasure_items(0..self.list_state.item_count());
        self.message_editor.focus_handle(cx).focus(window, cx);
        cx.notify();
        true
    }

    pub(crate) fn toggle_search(
        &mut self,
        _: &crate::ToggleSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let search_bar = if let Some(search_bar) = self.thread_search_bar.clone() {
            search_bar
        } else {
            let thread = self.thread.clone();
            let view = cx.entity().downgrade();
            let on_activate =
                Arc::new(move |entry_ix: usize, _window: &mut Window, cx: &mut App| {
                    // Avoid re-entering `ThreadView` when search navigation is forwarded
                    // from a `ThreadView` action handler.
                    let view = view.clone();
                    cx.defer(move |cx| {
                        view.update(cx, |this, cx| {
                            // The match is revealed by the row of the entry showing it.
                            let part = this.part_with_autoscroll_target(entry_ix, cx);
                            this.list_state.scroll_to_part(entry_ix, part.unwrap_or(0));
                            cx.notify();
                        })
                        .ok();
                    });
                });
            let search_bar = cx.new(|cx| {
                ThreadSearchBar::new(
                    thread,
                    self.entry_view_state.clone(),
                    on_activate,
                    window,
                    cx,
                )
            });
            self._subscriptions.push(cx.subscribe_in(
                &search_bar,
                window,
                |this, _bar, event, window, cx| {
                    if matches!(event, ThreadSearchBarEvent::Dismissed) {
                        this.thread_search_visible = false;
                        this.list_state
                            .remeasure_items(0..this.list_state.item_count());
                        this.message_editor.focus_handle(cx).focus(window, cx);
                        cx.notify();
                    }
                },
            ));
            self.thread_search_bar = Some(search_bar.clone());
            search_bar
        };

        // Re-focus an open bar unless it already owns focus.
        let search_bar_focused = search_bar.focus_handle(cx).contains_focused(window, cx);

        if self.thread_search_visible && search_bar_focused {
            search_bar.update(cx, |bar, cx| bar.clear_highlights(cx));
            self.thread_search_visible = false;
            self.message_editor.focus_handle(cx).focus(window, cx);
            cx.notify();
        } else {
            self.thread_search_visible = true;
            // Search reads the patch editors of every expanded tool call, rendered or not.
            self.materialize_deferred_tool_calls(window, cx);
            search_bar.update(cx, |bar, cx| bar.focus_and_refresh(window, cx));
            cx.notify();
        }
        // Search opens every folded turn and step group; closing folds them again.
        self.list_state
            .remeasure_items(0..self.list_state.item_count());
    }

    pub fn open_thread_as_markdown(
        &self,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let thread = self.thread.read(cx);
        let thread_title = thread
            .title()
            .unwrap_or_else(|| DEFAULT_THREAD_TITLE.into())
            .to_string();
        let markdown = thread.to_markdown(cx);

        open_markdown_in_workspace(thread_title, markdown, workspace, window, cx)
    }

    pub(crate) fn sync_editor_mode(&mut self, cx: &mut Context<Self>) {
        let has_messages = self.has_visible_conversation(cx);

        if !has_messages {
            self.editor_expanded = false;
        }

        let mode = if self.editor_expanded {
            EditorMode::Full {
                scale_ui_elements_with_buffer_font_size: false,
                show_active_line_background: false,
                sizing_behavior: SizingBehavior::ExcludeOverscrollMargin,
            }
        } else {
            // A new thread starts with a taller composer; once the conversation
            // has content, it collapses to a single line and grows with input.
            let settings = AgentSettings::get_global(cx);
            EditorMode::AutoHeight {
                min_lines: if has_messages {
                    1
                } else {
                    settings.message_editor_min_lines
                },
                max_lines: Some(settings.set_message_editor_max_lines()),
            }
        };
        self.message_editor.update(cx, |editor, cx| {
            editor.set_mode(mode, cx);
        });
    }

    fn hover_key(&self, kind: &str, ix: usize) -> SharedString {
        // The session id keeps keys distinct when a subagent's rows render inside the parent's view.
        format!("{}:{kind}:{ix}", self.session_id.0).into()
    }

    fn is_hovered(&self, key: &SharedString) -> bool {
        self.hovered.contains(key)
    }

    fn track_hover(
        &self,
        key: SharedString,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl Fn(&bool, &mut Window, &mut App) + 'static {
        // Only the row that renders `key` reads it; notifying the view would rebuild every row.
        let row = window.list_row_invalidator();
        cx.listener(move |this, hovered: &bool, _, cx| {
            let changed = if *hovered {
                this.hovered.insert(key.clone())
            } else {
                this.hovered.remove(&key)
            };
            if changed {
                match &row {
                    Some(row) => row.invalidate(cx),
                    None => cx.notify(),
                }
            }
        })
    }

    /// Content that grows and fades in when opened and shrinks and fades out when closed,
    /// instead of appearing and disappearing in a single frame. See [`Self::collapse`].
    fn animated_collapse(
        &self,
        key: SharedString,
        is_open: bool,
        snap_open: bool,
        window: &Window,
        cx: &App,
        content: impl FnOnce() -> AnyElement,
    ) -> AnyElement {
        let (element, frame) = self.collapse(key, is_open, snap_open, None, window, cx, content);
        if frame.animating {
            window.request_animation_frame_for_presentation();
        }
        element
    }

    /// Content that grows and fades in when opened and shrinks and fades out when closed, as of
    /// the frame being drawn. Its caller requests the frames that animate it.
    ///
    /// `content` is only built while open or animating closed. Its natural height is measured
    /// each paint so the next close can animate from it. With `snap_open`, opening shows the
    /// content at once instead of growing it in.
    ///
    /// With a `fold`, the rows of a step group share one moving edge: rows above it are whole,
    /// rows below it have no height, and only the row it crosses is clipped. These rows don't fade:
    /// the edge crosses a row in a frame or two, so a fade would flash each one out in turn.
    fn collapse(
        &self,
        key: SharedString,
        is_open: bool,
        snap_open: bool,
        fold: Option<FoldPlacement>,
        window: &Window,
        cx: &App,
        content: impl FnOnce() -> AnyElement,
    ) -> (AnyElement, CollapseFrame) {
        let state = self.collapse_state(key.clone(), is_open);
        let mut snapshot = state.get();
        let placement = fold.unwrap_or(FoldPlacement {
            height_above: px(0.),
            total_height: snapshot.height,
            finish: None,
            builds_content: is_open || snapshot.animating,
        });
        let content = placement.builds_content.then(content);
        let container = v_flex()
            .w_full()
            .when(content.is_some(), |container| {
                container.on_children_prepainted({
                    let state = state.clone();
                    move |bounds, _, _| {
                        if let Some(bounds) = bounds.first() {
                            let mut snapshot = state.get();
                            if snapshot.height != bounds.size.height {
                                snapshot.height = bounds.size.height;
                                state.set(snapshot);
                            }
                        }
                    }
                })
            })
            .id(ElementId::Name(key));

        snapshot.advance_frame(
            snap_open,
            placement.total_height,
            window.frame_time(),
            cx.reduce_motion(),
            placement.finish,
        );
        state.set(snapshot);
        let shape = snapshot.shape(placement, snapshot.rounded_edge(window.scale_factor()));
        let frame = CollapseFrame {
            shape,
            // The fold may already be done, and this row still has its content to build.
            animating: snapshot.animating || (is_open && content.is_none()),
        };

        let progress = snapshot.progress;
        if !is_open && progress <= 0.001 {
            return (container.into_any_element(), frame);
        }
        let height = shape.height;
        let Some(content) = content else {
            return (container.h(height).into_any_element(), frame);
        };
        let content = div().w_full().flex_none().child(content);
        if (is_open && progress >= 0.999) || (placement.finish.is_some() && progress == 1.) {
            return (container.child(content).into_any_element(), frame);
        }
        let opacity = if fold.is_some() {
            shape.opacity
        } else if snapshot.height > px(0.) {
            height / snapshot.height
        } else {
            progress
        };
        let element = container
            .overflow_hidden()
            .h(height)
            .opacity(opacity)
            .child(content)
            .into_any_element();
        (element, frame)
    }

    /// The state behind a [`Self::collapse`], which starts animating when `is_open` flips.
    fn collapse_state(&self, key: SharedString, is_open: bool) -> Rc<Cell<CollapseState>> {
        let state = self
            .collapse_states
            .borrow_mut()
            .entry(key)
            .or_insert_with(|| {
                Rc::new(Cell::new(CollapseState {
                    is_open,
                    animating: false,
                    height: px(0.),
                    edge: px(0.),
                    progress: if is_open { 1. } else { 0. },
                    from: 0.,
                    started_at: None,
                }))
            })
            .clone();
        let mut snapshot = state.get();
        if snapshot.is_open != is_open {
            snapshot.is_open = is_open;
            snapshot.animating = true;
            snapshot.from = snapshot.progress;
            snapshot.started_at = None;
            state.set(snapshot);
        }
        state
    }

    fn fold_key((entry_ix, chunk_ix): StepPos) -> SharedString {
        format!("step-{entry_ix}-{chunk_ix}").into()
    }

    fn place_in_fold(
        &self,
        pos: StepPos,
        group: &StepGroup,
        is_open: bool,
        snap_open: bool,
        window: &Window,
    ) -> FoldPlacement {
        let state = self.collapse_state(Self::fold_key(pos), is_open);
        let row = state.get();
        let mut folds = self.step_group_folds.borrow_mut();
        let fold = folds.entry(group.start).or_default();
        fold.end = group.end;
        // Most steps are one-line tool rows. Rows are built, and so measured, just before the edge
        // reaches them, which keeps a first open from building the whole group at once.
        let estimated_height = window.line_height() + px(4.);
        let step = fold.rows.entry(pos).or_insert_with(|| FoldStep {
            state: state.clone(),
            snap_open,
            estimated_height,
            shown: None,
        });
        step.state = state;
        step.snap_open = snap_open;
        step.estimated_height = estimated_height;
        fold.placement(
            group.start,
            pos,
            row,
            snap_open,
            window.viewport_size().height,
        )
    }

    fn settle_closed_group_rows(&self, start: StepPos, end: StepPos, from_entry: usize) {
        if from_entry > end.0 {
            return;
        }
        if let Some(fold) = self.step_group_folds.borrow().get(&start) {
            for (_, row) in fold.rows.range(start.max((from_entry, 0))..=end) {
                let mut snapshot = row.state.get();
                snapshot.is_open = false;
                snapshot.animating = false;
                snapshot.progress = 0.;
                snapshot.edge = px(0.);
                row.state.set(snapshot);
            }
        }
    }

    /// Reads the list, so this can't run while rows render.
    fn limit_fold_to_viewport(&self, group_start: StepPos) {
        let viewport = self.list_state.viewport_bounds();
        let height_limit = self
            .list_state
            .bounds_for_item(group_start.0)
            .map(|row| (viewport.bottom() - row.top()).max(px(0.)));
        self.step_group_folds
            .borrow_mut()
            .entry(group_start)
            .or_default()
            .height_limit = height_limit;
    }

    /// Folds a step with its group. A group's rows start animating in the same frame, so they
    /// agree on where the shared edge is without any further coordination.
    ///
    /// A retained row isn't built again each frame of the fold: [`Self::advance_fold`] rebuilds it
    /// only in the frames that change what it shows.
    fn render_grouped_step(
        &self,
        pos: StepPos,
        step: GroupedStep,
        window: &Window,
        cx: &Context<Self>,
        content: impl FnOnce() -> AnyElement,
    ) -> AnyElement {
        let (element, frame) = self.collapse(
            Self::fold_key(pos),
            step.is_open,
            step.snap_open,
            Some(step.fold),
            window,
            cx,
            content,
        );
        if let Some(fold) = self.step_group_folds.borrow_mut().get_mut(&step.group)
            && fold.record_frame(pos, &frame, window)
        {
            Self::advance_fold_next_frame(step.group, window, cx.weak_entity());
        }
        element
    }

    fn advance_fold_next_frame(group: StepPos, window: &Window, this: WeakEntity<Self>) {
        window.on_next_frame(move |window, cx| {
            this.update(cx, |this, cx| this.advance_fold(group, window, cx))
                .ok();
        });
    }

    /// Advances every step of a moving fold to the frame about to be drawn, and rebuilds only the
    /// retained rows whose part of it changes: the rows the edge crosses, rows it nears that are
    /// built to be measured, and rows that settle into a different height. Rows wholly past the
    /// edge show the same in every frame and stay retained. Building every row of the group each
    /// frame made folding a large group the slowest frames the list drew.
    fn advance_fold(&self, group: StepPos, window: &Window, cx: &mut Context<Self>) {
        let mut folds = self.step_group_folds.borrow_mut();
        let Some(fold) = folds.get_mut(&group) else {
            return;
        };
        let rebuilds = fold.advance(group, window, cx.reduce_motion(), None);
        let advancing = fold.advancing;
        drop(folds);
        for (_, row, _) in rebuilds {
            row.invalidate(cx);
        }
        if advancing {
            Self::advance_fold_next_frame(group, window, cx.weak_entity());
        }
    }

    fn turn_fold_key((entry_ix, part_ix): TurnRow) -> SharedString {
        format!("turn-fold-{entry_ix}-{part_ix}").into()
    }

    /// Whether the step at `pos` folds away with its turn's process under the work header.
    fn folds_with_turn(turn: &TurnLayout, pos: StepPos) -> bool {
        turn.header_at.is_some() && turn.is_process(pos)
    }

    /// The height a row of a folding turn takes until it is built: none when it shows only steps
    /// that their closed groups fold away, else that of a one-line step.
    fn turn_fold_estimate(
        &self,
        turn: &TurnLayout,
        steps: impl IntoIterator<Item = StepPos>,
        window: &Window,
        cx: &App,
    ) -> Pixels {
        let folded_by_group = |pos: StepPos| {
            turn.group_at(pos).is_some_and(|group| {
                group.start != pos && !self.is_step_group_open(turn, group, cx)
            })
        };
        if steps.into_iter().all(folded_by_group) {
            px(0.)
        } else {
            window.line_height() + px(4.)
        }
    }

    /// Where `row` of `turn`'s process sits in the turn's fold.
    fn place_in_turn_fold(
        &self,
        turn: &TurnLayout,
        row: TurnRow,
        estimated_height: Pixels,
        window: &Window,
        cx: &App,
    ) -> TurnFoldRow {
        let mut folds = self.turn_folds.borrow_mut();
        let turn_fold = folds.entry(turn.range.start).or_default();
        let is_open = self.is_turn_open(turn, cx);
        let snap_open = self.thread_search_visible;
        let state = self.collapse_state(Self::turn_fold_key(row), is_open);
        if turn_fold.target != Some(is_open) {
            turn_fold.finish = None;
            let mut snapshot = state.get();
            if snapshot.animating {
                snapshot.animating = false;
                snapshot.progress = if is_open { 1. } else { 0. };
                state.set(snapshot);
            }
        }
        let snapshot = state.get();
        let fold = &mut turn_fold.fold;
        // The final answer's entry can begin with the last steps of the process.
        let last_entry = turn
            .final_answer
            .map_or(turn.range.end.saturating_sub(1), |(entry_ix, _)| entry_ix);
        fold.end = (last_entry, usize::MAX);
        let step = fold.rows.entry(row).or_insert_with(|| FoldStep {
            state: state.clone(),
            snap_open,
            estimated_height,
            shown: None,
        });
        step.state = state;
        step.snap_open = snap_open;
        step.estimated_height = estimated_height;
        let mut placement = fold.placement(
            (turn.range.start, 0),
            row,
            snapshot,
            snap_open,
            window.viewport_size().height,
        );
        if snapshot.animating
            && !is_open
            && let Some(finish) = &mut turn_fold.finish
        {
            placement.finish = Some(finish.layout_frame(window, placement.total_height));
        }
        TurnFoldRow {
            turn: turn.range.start,
            row,
            is_open,
            snap_open,
            fold: placement,
        }
    }

    /// Takes a row out of its turn's fold once it shows none of the turn's process. A live turn
    /// places its final answer in the fold, as nothing is final until it ends; left there, the
    /// answer's height would count toward how far the fold's edge travels.
    fn leave_turn_fold(&self, turn: &TurnLayout, row: TurnRow) {
        let left = self
            .turn_folds
            .borrow_mut()
            .get_mut(&turn.range.start)
            .is_some_and(|turn_fold| turn_fold.fold.rows.remove(&row).is_some());
        if left {
            self.collapse_states
                .borrow_mut()
                .remove(&Self::turn_fold_key(row));
        }
    }

    /// Folds a row of a turn's process with the turn, as [`Self::render_grouped_step`] folds a
    /// step with its group.
    fn render_turn_fold_row(
        &self,
        row: TurnFoldRow,
        window: &Window,
        cx: &Context<Self>,
        content: impl FnOnce() -> AnyElement,
    ) -> AnyElement {
        let (element, frame) = self.collapse(
            Self::turn_fold_key(row.row),
            row.is_open,
            row.snap_open,
            Some(row.fold),
            window,
            cx,
            content,
        );
        if let Some(turn_fold) = self.turn_folds.borrow_mut().get_mut(&row.turn)
            && turn_fold.fold.record_frame(row.row, &frame, window)
        {
            Self::advance_turn_fold_next_frame(row.turn, window, cx.weak_entity());
        }
        element
    }

    fn advance_turn_fold_next_frame(turn: usize, window: &Window, this: WeakEntity<Self>) {
        window.on_next_frame(move |window, cx| {
            this.update(cx, |this, cx| this.advance_turn_fold(turn, window, cx))
                .ok();
        });
    }

    /// Advances a moving turn fold like [`Self::advance_fold`], but remeasures the rows whose
    /// content the edge newly reaches instead of rebuilding them in place. When the fold settles
    /// open, every row past the viewport that the edge never reached shows at once; unmeasured,
    /// the list builds them over the following frames instead of all in one.
    fn advance_turn_fold(&self, turn: usize, window: &Window, cx: &mut Context<Self>) {
        let mut folds = self.turn_folds.borrow_mut();
        let Some(turn_fold) = folds.get_mut(&turn) else {
            return;
        };
        let rebuilds = turn_fold.fold.advance(
            (turn, 0),
            window,
            cx.reduce_motion(),
            turn_fold.finish.as_mut(),
        );
        let advancing = turn_fold.fold.advancing;
        if !advancing {
            turn_fold.finish = None;
        }
        drop(folds);
        let mut remeasured = false;
        for ((entry_ix, _), row, shown) in rebuilds {
            if shown.builds_content {
                row.invalidate(cx);
            } else {
                self.list_state.remeasure_items(entry_ix..entry_ix + 1);
                remeasured = true;
            }
        }
        if remeasured {
            self.list_state.request_redraw(cx.entity_id(), cx);
        }
        if advancing {
            Self::advance_turn_fold_next_frame(turn, window, cx.weak_entity());
        }
    }

    /// Has the process of the turn starting at `turn_start` move away from `was_open` under a
    /// moving edge, once the change that toggles it rebuilds the turn's rows. The edge spans only
    /// rows visible in the viewport; rows above or below the viewport settle at once so the
    /// animation never wastes time offscreen or jumps when the turn finishes. Reads the list, so
    /// this can't run while rows render.
    fn start_turn_fold(
        &self,
        turn_start: usize,
        header_entry: usize,
        entries: std::ops::Range<usize>,
        was_open: bool,
        finish: Option<TurnFinish>,
    ) {
        let viewport = self.list_state.viewport_bounds();
        let height_limit = self
            .list_state
            .bounds_for_item(header_entry)
            .map(|row| (viewport.bottom() - row.top()).max(px(0.)))
            .or_else(|| (viewport.size.height > px(0.)).then_some(viewport.size.height));
        {
            let mut folds = self.turn_folds.borrow_mut();
            let turn_fold = folds.entry(turn_start).or_default();
            turn_fold.target = Some(!was_open);
            turn_fold.finish = None;
            turn_fold.fold.height_limit = height_limit;
            if was_open {
                let mut total_visible_height = px(0.);
                let mut visible_rows = Vec::new();
                for (&(entry_ix, part_ix), step) in &turn_fold.fold.rows {
                    if !entries.contains(&entry_ix) {
                        continue;
                    }
                    let mut snapshot = step.state.get();
                    if !self.list_state.part_is_visible(entry_ix, part_ix) {
                        snapshot.is_open = false;
                        snapshot.animating = false;
                        snapshot.progress = 0.;
                        snapshot.edge = px(0.);
                        step.state.set(snapshot);
                    } else if snapshot.is_open {
                        total_visible_height += step.height();
                        visible_rows.push((entry_ix, part_ix));
                    }
                }
                if !visible_rows.is_empty() && finish.is_some() {
                    // A partially visible row still occupies its full height in the list. Clamping
                    // it to the viewport would discard the clipped part on the first moving frame.
                    turn_fold.fold.height_limit = Some(total_visible_height);
                    turn_fold.finish = finish;
                }
                let start_edge = match turn_fold.fold.height_limit {
                    Some(limit) => total_visible_height.min(limit),
                    None => total_visible_height,
                };
                for row_pos in visible_rows {
                    if let Some(step) = turn_fold.fold.rows.get(&row_pos) {
                        let mut snapshot = step.state.get();
                        // Flip all visible rows into the closing state together before layout so
                        // `extent()` sees their measured heights and initial edge from frame 0.
                        snapshot.is_open = false;
                        snapshot.animating = true;
                        snapshot.from = snapshot.progress;
                        snapshot.edge = start_edge * snapshot.progress;
                        snapshot.started_at = None;
                        step.state.set(snapshot);
                    }
                }
            }
        }
    }

    /// Starts a smooth closing animation when the latest live turn finishes with a final answer
    /// and its process steps are about to fold under the work header.
    fn start_latest_turn_finish_fold(&self, current: &TurnLayout, cx: &Context<Self>) {
        if cx.reduce_motion() || current.final_answer.is_none() || self.is_turn_open(current, cx) {
            return;
        }
        let turn_start = current.range.start;
        let Some((header_entry, _)) = current.header_at else {
            return;
        };
        // Remove the final-answer rows from the turn fold before computing the closing extent:
        // while live, those rows were part of the fold, and keeping their height would inflate the
        // moving edge and cause a visible pause before process rows begin to shrink.
        if let Some((final_entry, final_chunk)) = current.final_answer {
            let mut folds = self.turn_folds.borrow_mut();
            if let Some(turn_fold) = folds.get_mut(&turn_start) {
                let starts = self.list_state.part_starts(final_entry);
                let final_rows: Vec<TurnRow> = turn_fold
                    .fold
                    .rows
                    .keys()
                    .copied()
                    .filter(|&(entry_ix, part_ix)| {
                        entry_ix > final_entry
                            || (entry_ix == final_entry
                                && starts
                                    .get(part_ix.saturating_sub(1))
                                    .is_some_and(|start| part_ix > 0 && start.chunk >= final_chunk))
                            || (entry_ix == final_entry && final_chunk == 0)
                    })
                    .collect();
                let mut collapse_states = self.collapse_states.borrow_mut();
                for row in final_rows {
                    turn_fold.fold.rows.remove(&row);
                    collapse_states.remove(&Self::turn_fold_key(row));
                }
            }
        }
        self.start_turn_fold(
            turn_start,
            header_entry,
            current.range.clone(),
            true,
            Some(TurnFinish::default()),
        );
    }

    pub(crate) fn mark_entry_entered(&mut self, entry_ix: usize) {
        let now = Instant::now();
        self.entry_enter_times.retain(|(_, entered_at, enter, _)| {
            let started_at = match enter.get() {
                EntryEnter::Started(started_at) => started_at,
                EntryEnter::Settled => return false,
                EntryEnter::Pending | EntryEnter::Drawn(_) => *entered_at,
            };
            now.saturating_duration_since(started_at) < Duration::from_secs(1)
        });
        self.entry_enter_times.push((
            entry_ix,
            now,
            Cell::new(EntryEnter::Pending),
            Rc::new(Cell::new(px(0.))),
        ));
    }

    /// Eased 0..=1 progress of an entry's fade-and-rise entrance and the cell its natural height
    /// is measured into; `None` once settled.
    fn entry_enter_progress(
        &self,
        entry_ix: usize,
        entry: Option<&AgentThreadEntry>,
        window: &Window,
        cx: &App,
    ) -> Option<(f32, Rc<Cell<Pixels>>)> {
        if cx.reduce_motion() {
            return None;
        }
        let (_, _, enter, natural_height) = self
            .entry_enter_times
            .iter()
            .find(|(ix, ..)| *ix == entry_ix)?;
        if let Some(AgentThreadEntry::ToolCall(call)) = entry
            && (matches!(call.status(), ToolCallStatus::WaitingForConfirmation)
                || self.has_tool_permission(call, cx))
        {
            // An entering row starts with a zero-height clip, which also masks its buttons.
            enter.set(EntryEnter::Settled);
            return None;
        }
        let natural_height = natural_height.clone();
        // Sampled at the frame's vsync, so each displayed frame advances the entrance evenly.
        let frame_time = window.frame_time();
        let started_at = match enter.get() {
            EntryEnter::Settled => return None,
            EntryEnter::Started(started_at) => started_at,
            // A tool call's title parses in the background; entering before it shows would let
            // the title pop in after the entrance has played.
            EntryEnter::Pending | EntryEnter::Drawn(_)
                if matches!(entry, Some(AgentThreadEntry::ToolCall(tool_call))
                    if tool_call.label.read(cx).has_pending_render()) =>
            {
                return Some((0., natural_height));
            }
            EntryEnter::Pending => {
                enter.set(EntryEnter::Drawn(window.draw_count()));
                window.request_animation_frame_for_presentation();
                return Some((0., natural_height));
            }
            // The frame that first draws the entry also builds its views and can outlast the
            // whole entrance, which then ends before a frame shows it moving. Starting on the
            // vsync of the frame after it keeps the curve's frames on screen.
            EntryEnter::Drawn(draw_count) if draw_count == window.draw_count() => {
                window.request_animation_frame_for_presentation();
                return Some((0., natural_height));
            }
            EntryEnter::Drawn(_) => {
                enter.set(EntryEnter::Started(frame_time));
                frame_time
            }
        };
        let t = frame_time
            .saturating_duration_since(started_at)
            .as_secs_f32()
            / ENTRANCE_DURATION.as_secs_f32();
        if t >= 1. {
            return None;
        }
        window.request_animation_frame_for_presentation();
        Some((ease_out_cubic(t), natural_height))
    }

    /// Ensures the list item count includes (or excludes) an extra item for the generating indicator.
    /// Returns whether the indicator was added or removed.
    pub(crate) fn sync_generating_indicator(&mut self, cx: &App) -> bool {
        let thread = self.thread.read(cx);

        let is_generating =
            matches!(thread.status(), ThreadStatus::Generating) && !thread.is_compacting();

        if is_generating && !self.generating_indicator_in_list {
            let entries_count = self.thread.read(cx).entries().len();
            self.list_state.splice(entries_count..entries_count, 1);
            self.generating_indicator_in_list = true;
            true
        } else if !is_generating && self.generating_indicator_in_list {
            let entries_count = self.thread.read(cx).entries().len();
            self.list_state.splice(entries_count..entries_count + 1, 0);
            self.generating_indicator_in_list = false;
            true
        } else {
            false
        }
    }

    fn render_generating(&self) -> impl IntoElement {
        h_flex()
            .id("generating-spinner")
            .pt_5()
            .pb_2()
            .px_5()
            .gap_2()
            .min_w_0()
            .child(div().flex_1().min_w_0().child(self.tail_activity.clone()))
            .into_any_element()
    }

    /// Returns the entries whose thinking block opened or closed; notifying the view instead
    /// would rebuild every retained row.
    pub(crate) fn auto_expand_streaming_thought(&mut self, cx: &mut Context<Self>) -> Vec<usize> {
        let thread = self.thread.clone();
        self.entry_view_state.update(cx, |state, cx| {
            let thread = thread.read(cx);
            if thread.status() != ThreadStatus::Generating {
                return Vec::new();
            }
            state.auto_expand_streaming_thought(thread, cx)
        })
    }

    pub(crate) fn clear_auto_expand_tracking(&mut self, cx: &mut Context<Self>) {
        self.entry_view_state.update(cx, |state, _cx| {
            state.clear_auto_expand_tracking();
        });
    }

    fn toggle_thinking_block_expansion(
        &mut self,
        key: (usize, usize),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.list_state.hold_scroll_position();
        self.entry_view_state.update(cx, |state, cx| {
            state.toggle_thinking_block_expansion(key, cx);
        });
        self.refresh_thread_search(window, cx);
        // Only this row changes, so the rest of the list stays retained.
        self.list_state.remeasure_items(key.0..key.0 + 1);
        let view = cx.entity_id();
        cx.notify_presentation_only(view);
    }

    /// Renders the content blocks of chunk `chunk_ix` that `part` of its entry shows.
    fn render_message_content(
        &self,
        entry_ix: usize,
        chunk_ix: usize,
        content: &acp_thread::MessageContent,
        is_thought: bool,
        is_entering: bool,
        part: EntryPart,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        v_flex().w_full().gap_3().children(
            content
                .blocks()
                .enumerate()
                .filter(|(_, block)| block.visible_content(cx))
                .filter_map(|(block_ix, block)| {
                    let range = part.block_range(chunk_ix, block_ix)?;
                    let is_part = range != WHOLE_BLOCK;
                    let content = if is_part && let Some(markdown) = block.markdown() {
                        self.render_markdown(
                            markdown.clone(),
                            Self::prose_markdown_style(window, cx),
                            cx,
                        )
                        .root_blocks_in(range.clone())
                        .cache_text_layouts()
                        .animate_streamed_text(is_entering)
                        .into_any()
                    } else if is_thought && let Some(markdown) = block.markdown() {
                        let mut style = Self::prose_markdown_style(window, cx);
                        style.paragraph_spacing -= px(2.);
                        style.base_text_style.font_size =
                            (style.base_text_style.font_size.to_pixels(window.rem_size()) * 0.9)
                                .into();
                        style.container_style.text.font_size =
                            Some(style.base_text_style.font_size);
                        self.render_markdown(markdown.clone(), style, cx)
                            .virtualize_blocks()
                            .into_any()
                    } else if let Some(markdown) = block.markdown() {
                        self.render_markdown(
                            markdown.clone(),
                            Self::prose_markdown_style(window, cx),
                            cx,
                        )
                        .virtualize_blocks()
                        .animate_streamed_text(is_entering)
                        .into_any()
                    } else {
                        self.render_output_content_block(
                            entry_ix, block_ix, block, None, false, window, cx,
                        )
                    };
                    // Rows have no ids of their own, so each part of the block takes one apart.
                    let id = if is_part {
                        ("message-content-part", range.start)
                    } else {
                        ("message-content-block", block_ix)
                    };
                    Some(
                        div()
                            .id(id)
                            .debug_selector(move || {
                                format!("message-content-{entry_ix}-{chunk_ix}-{block_ix}")
                            })
                            .child(self.render_message_context_menu(
                                entry_ix,
                                block.markdown().cloned(),
                                content,
                                cx,
                            )),
                    )
                }),
        )
    }

    fn turn_layout_for_entry(&self, entry_ix: usize) -> Option<&TurnLayout> {
        let (_, turn) = self.turn_layouts.range(..=entry_ix).next_back()?;
        turn.range.contains(&entry_ix).then_some(turn)
    }

    fn tool_layout(&self, call: &ToolCall, cx: &App) -> ToolLayout {
        if tool_call_has_visible_content(call, cx) {
            ToolLayout::new(call, self.is_inline_tool_call(call, cx))
        } else {
            ToolLayout::Hidden
        }
    }

    fn compute_turn_layout(
        &mut self,
        range: std::ops::Range<usize>,
        prefix: Option<&TurnLayout>,
        cx: &App,
    ) -> TurnLayout {
        let thread = self.thread.read(cx);
        TurnLayout::compute(
            thread.entries(),
            range,
            prefix,
            matches!(thread.status(), ThreadStatus::Generating),
            |index, call| {
                let layout = self.tool_layout(call, cx);
                if let Some(state) = self.entry_markdowns.get_mut(&index) {
                    state.tool_layout = Some(layout);
                }
                layout
            },
            cx,
        )
    }

    fn is_turn_open(&self, turn: &TurnLayout, cx: &App) -> bool {
        self.thread_search_visible
            || self
                .entry_view_state
                .read(cx)
                .turn_open_override(turn.range.start)
                // A turn that ended without a final answer (e.g. stopped mid-way) would otherwise show only its header.
                .unwrap_or(turn.is_live || turn.final_answer.is_none())
    }

    /// Whether the row of a step that isn't a turn start shows it, rather than folding it away.
    fn is_step_shown(&self, entry_ix: usize, window: &Window, cx: &Context<Self>) -> bool {
        let pos = (entry_ix, 0);
        self.turn_layout_for_entry(entry_ix).is_some_and(|turn| {
            // The turn's fold builds a step once its moving edge nears it.
            let in_turn = !Self::folds_with_turn(turn, pos) || {
                let estimated_height = self.turn_fold_estimate(turn, [pos], window, cx);
                self.place_in_turn_fold(turn, (entry_ix, 0), estimated_height, window, cx)
                    .fold
                    .builds_content
            };
            in_turn
                && turn
                    .group_at(pos)
                    .is_none_or(|group| self.is_step_group_open(turn, group, cx))
        })
    }

    fn entry_measurement_ready(&self, index: usize, cx: &App) -> bool {
        let Some(entry) = self.thread.read(cx).entries().get(index) else {
            return true;
        };
        if !entry.has_pending_markdown_render(cx) {
            return true;
        }
        // A folded tool's label and output cannot change the height of the group summary.
        matches!(entry, AgentThreadEntry::ToolCall(_))
            && self.turn_layout_for_entry(index).is_some_and(|turn| {
                turn.group_at((index, 0))
                    .is_some_and(|group| !self.is_step_group_open(turn, group, cx))
            })
    }

    fn is_step_group_open(&self, turn: &TurnLayout, group: &StepGroup, cx: &App) -> bool {
        // The live group stays folded to its "收集信息中" summary unless a step in it needs the user.
        self.thread_search_visible
            || (turn.is_live_group(group)
                && (self.thread.read(cx).is_waiting_for_confirmation()
                    || self.has_pending_request_elicitation(cx)))
            || self
                .entry_view_state
                .read(cx)
                .is_step_group_expanded(group.start)
    }

    /// Headers that open at `pos`, and how the step itself shows under its group. Steps show as if
    /// their turn were open, for the turn's fold to clip.
    fn step_headers(
        &self,
        turn: &TurnLayout,
        pos: StepPos,
        window: &Window,
        cx: &Context<Self>,
    ) -> StepHeaders {
        let turn_header =
            (turn.header_at == Some(pos)).then(|| self.render_turn_header(turn, window, cx));
        let mut headers = Vec::new();
        let is_latest = turn.latest_step() == Some(pos);
        let view = if let Some(group) = turn.group_at(pos) {
            if group.start == pos {
                headers.push(self.render_step_group_header(turn, group, window, cx));
            }
            let is_open = self.is_step_group_open(turn, group, cx);
            let snap_open = self.thread_search_visible || turn.is_live_group(group);
            StepView::Grouped(GroupedStep {
                group: group.start,
                is_open,
                snap_open,
                entering: is_latest,
                fold: self.place_in_fold(pos, group, is_open, snap_open, window),
            })
        } else if is_latest {
            StepView::Entering
        } else {
            StepView::Shown
        };
        StepHeaders {
            turn_header,
            headers,
            view,
        }
    }

    /// Cursor's "Worked for 46s" row: folds a turn's process steps away from its final answer.
    fn render_turn_header(
        &self,
        turn: &TurnLayout,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let turn_start = turn.range.start;
        let is_open = self.is_turn_open(turn, cx);
        let hover_key = self.hover_key("turn-header", turn_start);
        let chevron_visible = is_open || self.is_hovered(&hover_key);
        let duration = if turn.is_live {
            Some(
                self.turn_fields
                    .turn_started_at
                    .map_or(Duration::ZERO, |started_at| started_at.elapsed()),
            )
        } else {
            self.turn_fields
                .last_turn_duration
                .filter(|_| turn.is_latest)
                .or_else(|| {
                    let key = self.turn_duration_key(turn_start.checked_sub(1)?, cx)?;
                    let mut durations = self.turn_durations.borrow_mut();
                    *durations.entry(key.clone()).or_insert_with(|| {
                        KeyValueStore::global(cx)
                            .scoped("agent_turn_durations")
                            .read(&key)
                            .log_err()
                            .flatten()
                            .and_then(|value| serde_json::from_str(&value).log_err())
                    })
                })
        };
        let done_text: SharedString = match duration {
            Some(duration) => format!("工作 {}", duration_alt_display(duration)).into(),
            None => format!("已执行 {} 步", turn.tool_count).into(),
        };
        let range = turn.range.clone();
        let is_latest = turn.is_latest;
        let header_entry = turn.header_at.map(|(entry_ix, _)| entry_ix);
        let font_size =
            theme_settings::ThemeSettings::get_global(cx).agent_ui_font_size(cx) + px(0.4);

        h_flex()
            .id(("turn-header", turn_start))
            .on_hover(self.track_hover(hover_key, window, cx))
            .w_full()
            .h(window.line_height() - px(2.))
            .gap_1()
            .child(status_label(
                ("turn-header-label", turn_start),
                done_text.clone(),
                done_text,
                turn.is_live,
                rems(font_size / window.rem_size()),
                cx,
            ))
            .child(fade_in_when(
                ("turn-header-chevron", turn_start),
                chevron_visible,
                rotating_disclosure(
                    ("turn-header-rotation", turn_start),
                    is_open,
                    Disclosure::new(("turn-header-disclosure", turn_start), is_open),
                ),
            ))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _event: &ClickEvent, _window, cx| {
                this.list_state.hold_scroll_position();
                if let Some(header_entry) = header_entry {
                    this.start_turn_fold(turn_start, header_entry, range.clone(), is_open, None);
                }
                this.entry_view_state.update(cx, |state, _cx| {
                    state.set_turn_open(turn_start, !is_open);
                });
                // A live turn without steps shows its header in the generating row instead.
                let generating_row = usize::from(is_latest && this.generating_indicator_in_list);
                this.list_state.remeasure_items(range.start..range.end + generating_row);
                // Only the turn's rows change; notifying the view would rebuild every retained
                // row of the thread in the same frame.
                let view = cx.entity_id();
                cx.notify_presentation_only(view);
            }))
            .into_any_element()
    }

    /// Cursor's "Explored 2 files, 1 search" row over consecutive thoughts and read-only tools.
    fn render_step_group_header(
        &self,
        turn: &TurnLayout,
        group: &StepGroup,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let start = group.start;
        let id = SharedString::from(format!("step-group-{}-{}", start.0, start.1));
        let is_live = turn.is_live_group(group);
        let is_open = self.is_step_group_open(turn, group, cx);
        let hover_key = self.hover_key(&format!("step-group-{}", start.1), start.0);
        let chevron_visible = is_open || self.is_hovered(&hover_key);
        let detail = [
            (group.files, "个文件"),
            (group.searches, "次搜索"),
            (group.others, "次调用"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, unit)| format!("{count} {unit}"))
        .join("，");
        let colors = cx.theme().colors();
        let detail_color = colors.text_placeholder.blend(colors.text.opacity(0.4));
        let font_size = rems(
            theme_settings::ThemeSettings::get_global(cx).agent_ui_font_size(cx)
                / window.rem_size(),
        );
        let end = group.end;
        let rows = start.0..end.0 + 1;
        let is_live_turn = turn.is_live;
        // A folded group first appears with its first tool, even when it starts with a thought.
        let entrance = group
            .first_tool
            .filter(|_| is_live_turn && !is_open)
            .and_then(|index| self.entry_enter_progress(index, None, window, cx));
        let height = window.line_height() - px(2.);
        let header = h_flex()
            .id(id.clone())
            .on_hover(self.track_hover(hover_key, window, cx))
            .w_full()
            .min_w_0()
            .h(height)
            .gap_1()
            .child(status_label(
                SharedString::from(format!("{id}-label")),
                "收集信息中".into(),
                "已收集信息".into(),
                is_live || (is_live_turn && group.running),
                font_size,
                cx,
            ))
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(font_size)
                    .text_color(detail_color)
                    .child(detail),
            )
            .child(fade_in_when(
                SharedString::from(format!("{id}-chevron")),
                chevron_visible,
                rotating_disclosure(
                    SharedString::from(format!("{id}-rotation")),
                    is_open,
                    Disclosure::new(SharedString::from(format!("{id}-disclosure")), is_open),
                ),
            ))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _event: &ClickEvent, _window, cx| {
                this.list_state.hold_scroll_position();
                this.entry_view_state.update(cx, |state, _cx| {
                    state.toggle_step_group_expansion(start);
                });
                if is_open && is_live_turn {
                    // Streamed updates remeasure the entire group while its fold is moving.
                    this.settle_closed_group_rows(start, end, rows.start);
                    this.list_state.remeasure_items(rows.clone());
                } else {
                    this.limit_fold_to_viewport(start);
                    // Only the group's visible rows animate, so the rest of the list stays retained.
                    let first_row_below = rows
                        .clone()
                        .find(|ix| this.list_state.item_is_below_viewport(*ix) == Some(true))
                        .unwrap_or(rows.end);
                    this.list_state.remeasure_items(rows.start..first_row_below);
                    if is_open {
                        this.settle_closed_group_rows(start, end, first_row_below);
                    }
                }
                let view = cx.entity_id();
                cx.notify_presentation_only(view);
            }));
        if let Some((progress, _)) = entrance {
            div()
                .h(height * progress)
                .overflow_hidden()
                .child(
                    header
                        .flex_none()
                        .relative()
                        .top(ENTRANCE_RISE * (1. - progress))
                        .opacity(progress),
                )
                .into_any_element()
        } else {
            header.into_any_element()
        }
    }

    fn sync_plan_markdowns(&self, cx: &mut Context<Self>) {
        let markdowns = self
            .thread
            .read(cx)
            .plan()
            .map(|plan| {
                plan.entries()
                    .iter()
                    .map(|entry| entry.content.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let parent: gpui::AnyWeakEntity = cx.weak_entity().into();
        for markdown in markdowns {
            markdown.update(cx, |markdown, _cx| {
                markdown.set_render_parent(parent.clone(), None);
            });
        }
    }

    fn sync_truncated_turns(&mut self, cx: &Context<Self>) {
        // Truncation cancels permissions before EntriesRemoved reaches the view.
        let len = self.thread.read(cx).entries().len();
        if self
            .turn_layouts
            .last_key_value()
            .is_some_and(|(_, turn)| turn.range.end > len)
        {
            self.sync_turn_layouts(cx);
        }
    }

    pub(super) fn sync_turn_layouts(&mut self, cx: &Context<Self>) {
        self.turn_layouts.clear();
        let thread = self.thread.read(cx);
        self.permission_tool_entries = Self::pending_tool_entries(thread);
        let entries = thread.entries();
        self.first_user_message = None;
        let mut start = 0;
        for (index, entry) in entries.iter().enumerate() {
            if matches!(entry, AgentThreadEntry::UserMessage(_)) {
                self.first_user_message.get_or_insert(index);
            }
            if is_turn_start(entry) {
                let turn = self.compute_turn_layout(start..index, None, cx);
                self.turn_layouts.insert(start, turn);
                start = index + 1;
            }
        }
        let turn = self.compute_turn_layout(start..entries.len(), None, cx);
        self.turn_layouts.insert(start, turn);
    }

    /// Appending a step changes the headers and tail, not every settled step in its turn.
    #[track_caller]
    pub(crate) fn remeasure_appended_entry(&mut self, cx: &Context<Self>) {
        let thread = self.thread.read(cx);
        let Some(entry) = thread.entries().last() else {
            return;
        };
        let index = thread.entries().len() - 1;
        if matches!(entry, AgentThreadEntry::UserMessage(_)) {
            self.first_user_message.get_or_insert(index);
        }
        if is_turn_start(entry) {
            let start = self
                .turn_layouts
                .range(..=index)
                .next_back()
                .map_or(0, |(&start, _)| start);
            let previous = self.compute_turn_layout(start..index, None, cx);
            self.turn_layouts.insert(start, previous);
            let next = index + 1;
            let empty = self.compute_turn_layout(next..next, None, cx);
            self.turn_layouts.insert(next, empty);
            self.list_state.remeasure_items(start..next);
        } else {
            self.remeasure_changed_entries(&[index], cx);
        }
    }

    #[track_caller]
    pub(super) fn remeasure_changed_entries(&mut self, indices: &[usize], cx: &Context<Self>) {
        self.sync_truncated_turns(cx);
        if indices.is_empty() {
            return;
        }
        let entries = self.thread.read(cx).entries();
        if indices
            .iter()
            .any(|index| entries.get(*index).is_some_and(is_turn_start))
        {
            self.list_state
                .remeasure_items(0..self.list_state.item_count());
            self.sync_turn_layouts(cx);
            return;
        }

        let mut ranges = Vec::new();
        let mut previous_turns = BTreeMap::new();
        let mut changed_turns = HashSet::default();
        for &index in indices {
            let Some(entry) = entries.get(index) else {
                continue;
            };
            ranges.push(index..index + 1);
            let Some((&start, turn)) = self.turn_layouts.range(..=index).next_back() else {
                continue;
            };
            changed_turns.insert(start);
            if previous_turns.contains_key(&start) {
                continue;
            }
            // Output changes resize the row but only a change of role affects other steps.
            if let AgentThreadEntry::ToolCall(call) = entry
                && turn.range.contains(&index)
                && let Some(layout) = self
                    .entry_markdowns
                    .get(&index)
                    .and_then(|state| state.tool_layout)
                && layout == self.tool_layout(call, cx)
            {
                continue;
            }
            let Some(mut previous) = self.turn_layouts.remove(&start) else {
                continue;
            };
            let appending = indices.len() == 1
                && index == previous.range.end
                && index + 1 == entries.len()
                && previous.is_live
                && self.thread.read(cx).status() == ThreadStatus::Generating;
            let settled = appending.then(|| previous.take_settled_groups());
            let end = previous.range.end.max(index + 1);
            let mut current =
                self.compute_turn_layout(start..end, appending.then_some(&previous), cx);
            ranges.extend(current.changed_rows(&previous));
            if let Some(mut groups) = settled {
                groups.append(&mut current.groups);
                current.groups = groups;
            }
            self.turn_layouts.insert(start, current);
            previous_turns.insert(start, previous);
        }
        for turn in changed_turns
            .iter()
            .filter_map(|start| self.turn_layouts.get(start))
            .chain(previous_turns.values())
        {
            // A moving turn fold shares its edge across the turn's rows, as a group's does.
            if self
                .turn_folds
                .borrow()
                .get(&turn.range.start)
                .is_some_and(|turn_fold| turn_fold.fold.advancing)
            {
                ranges.push(turn.range.clone());
            }
            let folds = self.step_group_folds.borrow();
            if folds.is_empty() {
                continue;
            }
            let mut moving_groups = Vec::new();
            for range in &ranges {
                let first = turn
                    .groups
                    .partition_point(|group| group.end.0 < range.start);
                for group in turn.groups[first..]
                    .iter()
                    .take_while(|group| group.start.0 < range.end)
                {
                    let animating = folds.get(&group.start).is_some_and(|fold| {
                        fold.rows.range(group.start..=group.end).any(|(_, row)| {
                            let row = row.state.get();
                            row.animating && (row.is_open || row.progress > 0.001)
                        })
                    });
                    if animating {
                        moving_groups.push(group.start.0..group.end.0 + 1);
                    }
                }
            }
            ranges.extend(moving_groups);
        }

        if self.generating_indicator_in_list && previous_turns.values().any(|turn| turn.is_latest) {
            ranges.push(entries.len()..entries.len() + 1);
        }
        ranges.sort_unstable_by_key(|range| range.start);
        let mut ranges = ranges.into_iter().peekable();
        while let Some(mut range) = ranges.next() {
            while let Some(next) = ranges.next_if(|next| next.start <= range.end) {
                range.end = range.end.max(next.end);
            }
            debug_assert!(range.end <= self.list_state.item_count());
            self.list_state.remeasure_items(range);
        }
    }

    #[track_caller]
    pub(super) fn sync_latest_turn_status(&mut self, cx: &mut Context<Self>) {
        self.sync_truncated_turns(cx);
        let Some((&start, previous)) = self.turn_layouts.last_key_value() else {
            return;
        };
        let was_live = previous.is_live;
        if was_live == (self.thread.read(cx).status() == ThreadStatus::Generating) {
            self.refresh_confirmation_rows(cx);
            return;
        }
        let range = previous.range.clone();
        let current = self.compute_turn_layout(range.clone(), None, cx);
        if was_live {
            self.start_latest_turn_finish_fold(&current, cx);
        }
        self.list_state.remeasure_items(range);
        self.turn_layouts.insert(start, current);
    }

    fn render_thinking_block(
        &self,
        entry_ix: usize,
        chunk_ix: usize,
        chunk: &acp_thread::MessageContent,
        is_streaming: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let header_id = SharedString::from(format!("thinking-block-header-{}", entry_ix));

        let key = (entry_ix, chunk_ix);

        let entry_view_state = self.entry_view_state.read(cx);
        let (is_open, is_constrained) = entry_view_state.thinking_block_state(key, cx);
        let is_auto_expanded = entry_view_state.is_auto_expanded_thinking_block(key);
        let scroll_handle = entry_view_state
            .entry(entry_ix)
            .and_then(|entry| entry.scroll_handle_for_assistant_message_chunk(chunk_ix));

        if is_auto_expanded {
            if let Some(ref handle) = scroll_handle {
                handle.scroll_to_bottom();
            }
        }

        let panel_bg = cx.theme().colors().editor_background;
        let header_hover_key = self.hover_key(&format!("thinking-header-{chunk_ix}"), entry_ix);
        let chevron_visible = is_open || self.is_hovered(&header_hover_key);

        v_flex()
            .id(("thinking-block", chunk_ix))
            .child(
                h_flex()
                    .id(header_id)
                    .on_hover(self.track_hover(header_hover_key, window, cx))
                    .relative()
                    .w_full()
                    .h(window.line_height() - px(2.))
                    .gap_1()
                    .child(status_label(
                        ("thinking-label", chunk_ix),
                        "正在思考".into(),
                        "已思考".into(),
                        is_streaming,
                        rems(
                            theme_settings::ThemeSettings::get_global(cx).agent_ui_font_size(cx)
                                / window.rem_size(),
                        ),
                        cx,
                    ))
                    .child(fade_in_when(
                        ("thinking-chevron", chunk_ix),
                        chevron_visible,
                        rotating_disclosure(
                            ("thinking-rotation", chunk_ix),
                            is_open,
                            Disclosure::new(("expand", entry_ix), is_open).on_click(cx.listener(
                                move |this, _event: &ClickEvent, window, cx| {
                                    this.toggle_thinking_block_expansion(key, window, cx);
                                },
                            )),
                        ),
                    ))
                    .on_click(cx.listener(move |this, _event: &ClickEvent, window, cx| {
                        this.toggle_thinking_block_expansion(key, window, cx);
                    }))
                    .map(|header| {
                        self.render_message_context_menu(entry_ix, None, header.into_any(), cx)
                    }),
            )
            .child(self.animated_collapse(
                format!("thinking-{entry_ix}-{chunk_ix}").into(),
                is_open,
                is_auto_expanded || self.thread_search_visible,
                window,
                cx,
                || {
                    div()
                        .pt_1()
                        .when(is_constrained, |this| this.relative())
                        .child(
                            div()
                                .id(("thinking-content", chunk_ix))
                                .pl_4()
                                // Process output reads dimmer than the final answer.
                                .opacity(0.6)
                                .when(is_constrained, |this| this.max_h_64())
                                .when_some(scroll_handle, |this, scroll_handle| {
                                    this.track_scroll(&scroll_handle)
                                })
                                .overflow_hidden()
                                .child(self.render_message_content(
                                    entry_ix,
                                    chunk_ix,
                                    chunk,
                                    true,
                                    false,
                                    EntryPart::WHOLE,
                                    window,
                                    cx,
                                )),
                        )
                        .when(is_constrained, |this| {
                            this.child(div().absolute().inset_0().size_full().bg(linear_gradient(
                                180.,
                                linear_color_stop(panel_bg.opacity(0.8), 0.),
                                linear_color_stop(panel_bg.opacity(0.), 0.1),
                            )))
                        })
                        .into_any_element()
                },
            ))
            .into_any_element()
    }

    fn render_message_context_menu(
        &self,
        entry_ix: usize,
        markdown: Option<Entity<Markdown>>,
        message_body: AnyElement,
        cx: &Context<Self>,
    ) -> AnyElement {
        let entity = cx.entity();
        let workspace = self.workspace.clone();

        right_click_menu(format!("agent_context_menu-{}", entry_ix))
            .trigger(move |_, _, _| message_body)
            .menu(move |window, cx| {
                let focus = window.focused(cx);
                let entity = entity.clone();
                let workspace = workspace.clone();
                let markdown = markdown.clone();

                ContextMenu::build(window, cx, move |menu, _, cx| {
                    let this = entity.read(cx);
                    let is_at_top = this.list_state.logical_scroll_top().item_ix == 0;
                    let markdown = markdown.as_ref().map(|markdown| markdown.read(cx));
                    let context_menu_link =
                        markdown.and_then(|markdown| markdown.context_menu_link().cloned());
                    let selected_text = markdown
                        .and_then(|markdown| markdown.context_menu_selected_text().cloned());
                    let selected_markdown = markdown
                        .and_then(|markdown| markdown.context_menu_selected_markdown().cloned());

                    let copy_this_agent_response = ContextMenuEntry::new("复制此 Agent 响应")
                        .handler({
                            let entity = entity.clone();
                            move |_, cx| {
                                entity.update(cx, |this, cx| {
                                    let entries = this.thread.read(cx).entries();
                                    if let Some(text) =
                                        Self::get_agent_message_content(entries, entry_ix, cx)
                                    {
                                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                                    }
                                });
                            }
                        });

                    let scroll_item = if is_at_top {
                        ContextMenuEntry::new("滚动到底部").handler({
                            let entity = entity.clone();
                            move |_, cx| {
                                entity.update(cx, |this, cx| {
                                    this.scroll_to_end(cx);
                                });
                            }
                        })
                    } else {
                        ContextMenuEntry::new("滚动到顶部").handler({
                            let entity = entity.clone();
                            move |_, cx| {
                                entity.update(cx, |this, cx| {
                                    this.scroll_to_top(cx);
                                });
                            }
                        })
                    };

                    let open_thread_as_markdown = ContextMenuEntry::new("以 Markdown 打开对话")
                        .handler({
                            let entity = entity.clone();
                            let workspace = workspace.clone();
                            move |window, cx| {
                                if let Some(workspace) = workspace.upgrade() {
                                    entity
                                        .update(cx, |this, cx| {
                                            this.open_thread_as_markdown(workspace, window, cx)
                                        })
                                        .detach_and_log_err(cx);
                                }
                            }
                        });

                    menu.when_some(focus, |menu, focus| menu.context(focus))
                        .when_some(context_menu_link, |menu, url| {
                            menu.entry("复制链接", None, move |_, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(url.to_string()));
                            })
                            .separator()
                        })
                        .when_some(selected_text, |menu, selected_text| {
                            menu.entry("复制", Some(Box::new(markdown::Copy)), move |_, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    selected_text.to_string(),
                                ));
                            })
                        })
                        .when_some(selected_markdown, |menu, selected_markdown| {
                            menu.entry(
                                "复制为 Markdown",
                                Some(Box::new(markdown::CopyAsMarkdown)),
                                move |_, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        selected_markdown.to_string(),
                                    ));
                                },
                            )
                        })
                        .item(copy_this_agent_response)
                        .separator()
                        .item(scroll_item)
                        .item(open_thread_as_markdown)
                })
            })
            .into_any_element()
    }

    fn agent_message_copy_index(
        entries: &[AgentThreadEntry],
        entry_index: usize,
        cx: &App,
    ) -> Option<usize> {
        entries
            .get(..=entry_index)?
            .iter()
            .enumerate()
            .rev()
            .take_while(|(_, entry)| !matches!(entry, AgentThreadEntry::UserMessage(_)))
            .find_map(|(index, entry)| match entry {
                AgentThreadEntry::AssistantMessage(message) => message
                    .chunks
                    .iter()
                    .any(|chunk| match chunk {
                        AssistantMessageChunk::Message { block, .. } => block.visible_content(cx),
                        AssistantMessageChunk::Thought { .. } => false,
                    })
                    .then_some(index),
                _ => None,
            })
    }

    fn get_agent_message_content(
        entries: &[AgentThreadEntry],
        entry_index: usize,
        cx: &App,
    ) -> Option<String> {
        let entry = entries.get(entry_index)?;
        if matches!(entry, AgentThreadEntry::UserMessage(_)) {
            return None;
        }

        let start_index = (0..entry_index)
            .rev()
            .find(|&i| matches!(entries.get(i), Some(AgentThreadEntry::UserMessage(_))))
            .map(|i| i + 1)
            .unwrap_or(0);

        let end_index = (entry_index + 1..entries.len())
            .find(|&i| matches!(entries.get(i), Some(AgentThreadEntry::UserMessage(_))))
            .map(|i| i - 1)
            .unwrap_or(entries.len() - 1);

        let text = (start_index..=end_index)
            .filter_map(|i| entries.get(i))
            .filter_map(|entry| {
                if let AgentThreadEntry::AssistantMessage(message) = entry {
                    let text = message
                        .chunks
                        .iter()
                        .filter_map(|chunk| match chunk {
                            AssistantMessageChunk::Message { block, .. } => {
                                let markdown = block.to_markdown(cx);
                                if markdown.trim().is_empty() {
                                    None
                                } else {
                                    Some(markdown)
                                }
                            }
                            AssistantMessageChunk::Thought { .. } => None,
                        })
                        .join("\n\n");

                    if text.is_empty() { None } else { Some(text) }
                } else {
                    None
                }
            })
            .join("\n\n");

        if text.is_empty() { None } else { Some(text) }
    }

    fn render_session_message(
        &self,
        entry_ix: usize,
        message: &acp_thread::SessionMessage,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let own_session_id = self.thread.read(cx).session_id().clone();
        let (icon, direction, participant) = match message.side(&own_session_id) {
            SessionMessageSide::Outgoing { recipient } => (IconName::Send, "To", recipient),
            SessionMessageSide::Incoming { sender } => (IconName::Envelope, "From", sender),
            SessionMessageSide::Unknown => (IconName::Envelope, "Message between sessions", None),
        };
        let participant = participant.map(|session_id| {
            match self.session_participant_label(session_id, cx) {
                Some(label) => div()
                    .debug_selector(move || format!("session-message-participant-{entry_ix}"))
                    .child(
                        Button::new(("session-message-participant", entry_ix), label)
                            .label_size(LabelSize::Small)
                            .tooltip(Tooltip::text("Open Session"))
                            .on_click(cx.listener({
                                let session_id = session_id.clone();
                                move |this, _, window, cx| {
                                    this.open_session_message_participant(
                                        entry_ix,
                                        &session_id,
                                        window,
                                        cx,
                                    );
                                }
                            })),
                    )
                    .into_any_element(),
                // The RFD allows messages naming a session this conversation never learned about.
                None => Label::new("Unavailable Session")
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .into_any_element(),
            }
        });

        v_flex()
            .px_5()
            .py_1p5()
            .w_full()
            .gap_1p5()
            .text_ui(cx)
            .child(
                h_flex()
                    .gap_1p5()
                    .child(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
                    .child(
                        Label::new(direction)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .children(participant),
            )
            .child(
                div()
                    .pl_3()
                    .border_l_2()
                    .border_color(cx.theme().colors().border)
                    .child(self.render_message_content(
                        entry_ix,
                        0,
                        &message.content,
                        false,
                        false,
                        EntryPart::WHOLE,
                        window,
                        cx,
                    )),
            )
    }

    fn render_acp_subagent_card(
        &self,
        entry_ix: usize,
        card: &AcpSubagentCard,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let subagent = card.subagent.read(cx);
        let subagent_session_id = subagent.session_id().clone();
        let subagent_thread_view = self
            .server_view
            .upgrade()
            .and_then(|server_view| server_view.read(cx).as_connected())
            .and_then(|connected| connected.threads.get(&subagent_session_id));
        let content = self.render_subagent_card(
            self.thread.read(cx).session_id(),
            entry_ix,
            &card.id,
            &SubagentCardState::from_acp_subagent(subagent, card.entries),
            subagent_thread_view,
            Some(subagent_session_id),
            &self.focus_handle(cx),
            window,
            cx,
        );

        v_flex()
            .mx_5()
            .my_1p5()
            .gap_3()
            .debug_selector(move || format!("subagent-card-{entry_ix}"))
            .child(content)
    }

    /// Opens the other participant of the session message at `entry_ix`, at its view of the
    /// message when the two views are linked.
    fn open_session_message_participant(
        &mut self,
        entry_ix: usize,
        session_id: &acp_v2::SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(server_view) = self.server_view.upgrade() else {
            return;
        };
        let participant_view = server_view.read(cx).thread_view(session_id);
        let thread = self.thread.read(cx);
        let linked_entry_ix = participant_view.as_ref().and_then(|participant_view| {
            let Some(AgentThreadEntry::SessionMessage(message)) = thread.entries().get(entry_ix)
            else {
                return None;
            };
            participant_view
                .read(cx)
                .thread
                .read(cx)
                .linked_session_message(message, thread.session_id())
        });
        server_view.update(cx, |view, cx| {
            view.navigate_to_thread(session_id, linked_entry_ix, window, cx)
        });
    }

    /// How this conversation names another of its sessions, or `None` when it has no thread
    /// for that session.
    pub(super) fn session_participant_label(
        &self,
        session_id: &acp_v2::SessionId,
        cx: &App,
    ) -> Option<SharedString> {
        let conversation = self.conversation.read(cx);
        let thread = conversation.thread(session_id)?.read(cx);
        Some(if thread.parent_session_id().is_none() {
            "Main Agent".into()
        } else {
            subagent_label(thread)
        })
    }

    /// The label's markdown source is a fenced code block (```\n...\n```);
    /// strip the fences to get just the command text.
    fn terminal_command_text(command: &Entity<Markdown>, cx: &App) -> String {
        let command_source = command.read(cx).source();
        command_source
            .strip_prefix("```\n")
            .and_then(|s| s.strip_suffix("\n```"))
            .unwrap_or(&command_source)
            .to_string()
    }

    fn render_collapsible_command(
        &self,
        group: SharedString,
        command: Entity<Markdown>,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let command_text = Self::terminal_command_text(&command, cx);

        let mut style = MarkdownStyle::themed(MarkdownFont::Agent, window, cx).with_buffer_font(cx);
        let font_size = theme_settings::ThemeSettings::get_global(cx).agent_ui_font_size(cx);
        let line_height = font_size * 1.6;
        style.container_style.text.font_size = Some(font_size.into());
        style.container_style.text.line_height = Some(line_height.into());
        style.height_is_multiple_of_line_height = true;
        // Soft-wrap the command instead of horizontally scrolling it: the card is
        // narrow, and in scroll mode a long command wraps anyway but its wrapped
        // lines don't pick up the code block's left padding. Wrap mode lays the
        // text out as a normal block inside the padded content box, so every
        // line (wrapped or not) is padded consistently.
        style.code_block_overflow_x_scroll = false;
        // The card already frames the command, so drop the code block's own box. Its text
        // style outranks the container's, so the command size has to be set here as well.
        style.code_block = gpui::StyleRefinement {
            text: gpui::TextStyleRefinement {
                color: Some(cx.theme().colors().text_muted),
                font_size: Some(font_size.into()),
                line_height: Some(line_height.into()),
                ..style.code_block.text.clone()
            },
            ..Default::default()
        };

        let syntax = cx.theme().syntax().clone();
        // Suppress the code block's built-in copy button so we don't stack two
        // copy buttons on top of each other; the outer button below is the one
        // we want, because it copies the unfenced command text.
        let markdown_element = self
            .render_markdown(command, style, cx)
            .code_block_renderer(CodeBlockRenderer::Default {
                copy_button_visibility: CopyButtonVisibility::Hidden,
                wrap_button_visibility: markdown::WrapButtonVisibility::Hidden,
                border: false,
            })
            .code_block_highlighter(move |text| shell_command_highlights(text, &syntax));
        let copy_button_id = SharedString::from(format!("{group}-copy-command"));
        let copy_button = CopyButton::new(copy_button_id, command_text)
            .tooltip_label("复制命令")
            .visible_on_hover(group.clone());

        h_flex()
            .group(group)
            .relative()
            .items_start()
            .gap_1p5()
            .px_2()
            .py_1p5()
            .child(
                h_flex().flex_none().h(line_height).child(
                    Label::new("$")
                        .buffer_font(cx)
                        .size(LabelSize::Custom(rems(font_size / window.rem_size())))
                        .color(Color::Muted),
                ),
            )
            .child(div().flex_1().min_w_0().pr_5().child(markdown_element))
            .child(div().absolute().top_1().right_1().child(copy_button))
    }

    fn render_terminal_output_preview(
        &self,
        id: impl Into<ElementId>,
        tool_call: &ToolCall,
        entry_ix: usize,
        preview: Option<(Vec<SharedString>, bool)>,
        cx: &Context<Self>,
    ) -> Div {
        // Reserve the preview before the first line so streaming output never moves the list tail.
        let streaming = matches!(
            tool_call.status(),
            ToolCallStatus::InProgress | ToolCallStatus::Paused
        );
        let container = div()
            .w_full()
            .min_w_0()
            .when(streaming, |this| this.h(TERMINAL_PREVIEW_MAX_HEIGHT));
        let Some((lines, has_hidden_output)) = preview else {
            return container;
        };
        let editor_bg = cx.theme().colors().editor_background;
        let output_colors = TerminalOutputColors::new(cx);
        let tool_call_id = tool_call.id.clone();

        let output = v_flex()
            .id(id.into())
            .relative()
            .w_full()
            .min_w_0()
            .max_h(TERMINAL_PREVIEW_MAX_HEIGHT)
            .px_2()
            .py_1()
            .justify_end()
            .overflow_hidden()
            .cursor_pointer()
            .bg(editor_bg)
            .font_buffer(cx)
            .text_size(
                theme_settings::ThemeSettings::get_global(cx).agent_ui_font_size(cx) - px(0.6),
            )
            .text_color(cx.theme().colors().text_muted)
            .children(lines.into_iter().map(|line| {
                div()
                    .w_full()
                    .truncate()
                    .when_some(output_colors.line_color(&line), |this, color| {
                        this.text_color(color)
                    })
                    .child(line)
            }))
            .when(has_hidden_output, |this| {
                this.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .w_full()
                        .h_6()
                        .bg(linear_gradient(
                            180.,
                            linear_color_stop(editor_bg, 0.),
                            linear_color_stop(editor_bg.opacity(0.), 1.),
                        )),
                )
            })
            .on_click(cx.listener(move |this, _event: &ClickEvent, window, cx| {
                this.toggle_tool_call_expansion(entry_ix, &tool_call_id, window, cx);
            }));
        container.child(output)
    }

    fn render_tool_output_scroll(
        &self,
        entry_ix: usize,
        output: impl IntoElement,
        cx: &Context<Self>,
    ) -> AnyElement {
        let Some(scroll_handle) = self
            .entry_view_state
            .read(cx)
            .entry(entry_ix)
            .and_then(|entry| entry.tool_call_output_scroll_handle())
        else {
            return output.into_any_element();
        };

        ToolOutputScroll {
            id: ("tool-output-scroll", entry_ix).into(),
            scroll_handle,
            output: output.into_any_element(),
        }
        .into_any_element()
    }

    fn render_terminal_tool_call(
        &self,
        active_session_id: &acp_v2::SessionId,
        entry_ix: usize,
        terminal: &Entity<acp_thread::Terminal>,
        tool_call: &ToolCall,
        focus_handle: &FocusHandle,
        layout: ToolCallLayout,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let terminal_data = terminal.read(cx);
        let working_dir = terminal_data.working_dir();
        let started_at = terminal_data.started_at();

        let tool_failed = matches!(
            tool_call.status(),
            ToolCallStatus::Rejected | ToolCallStatus::Canceled | ToolCallStatus::Failed
        );

        let permission_request = tool_call
            .authorization_id()
            .and_then(|id| self.thread.read(cx).permission_request(id));
        let generic_permissions =
            self.render_generic_tool_permissions(active_session_id, tool_call, cx);
        let needs_confirmation = permission_request.is_some() || generic_permissions.is_some();

        let output = terminal_data.output();
        let command_finished = output.is_some()
            && !matches!(
                tool_call.status(),
                ToolCallStatus::InProgress | ToolCallStatus::Pending | ToolCallStatus::Paused
            );
        let truncated_output =
            output.is_some_and(|output| output.original_content_len > output.content.len());
        let output_line_count = output.map(|output| output.content_line_count).unwrap_or(0);

        let command_failed = command_finished
            && output.is_some_and(|output| {
                output
                    .exit_status
                    .exit_code
                    .is_some_and(|exit_code| exit_code != 0)
                    || output.exit_status.signal.is_some()
            });

        let time_elapsed = if let Some(output) = output {
            output.ended_at.duration_since(started_at)
        } else {
            started_at.elapsed()
        };

        let header_group = SharedString::from(format!(
            "terminal-tool-header-group-{}",
            terminal.entity_id()
        ));
        let border_color = if needs_confirmation {
            Self::card_emphasized_border_color(cx)
        } else {
            self.tool_card_border_color(cx)
        };

        let working_dir = working_dir
            .as_ref()
            .map(|path| path.display().to_string().into());

        let command_element = self.render_collapsible_command(
            header_group.clone(),
            tool_call.label.clone(),
            window,
            cx,
        );

        let is_expanded = self
            .entry_view_state
            .read(cx)
            .is_tool_call_expanded(&tool_call.id);

        let truncated_tooltip = truncated_output.then(|| {
            if let Some(output) = output {
                if output_line_count + 10 > terminal::MAX_SCROLL_HISTORY_LINES {
                    format!(
                        "Output exceeded terminal max lines and was \
                         truncated, the model received the last {}.",
                        format_file_size(output.content.len() as u64, true)
                    )
                } else {
                    format!(
                        "Output is {} long, and to avoid unexpected token usage, \
                         only {} was sent back to the agent.",
                        format_file_size(output.original_content_len as u64, true),
                        format_file_size(output.content.len() as u64, true)
                    )
                }
            } else {
                "输出已截断".to_string()
            }
        });

        let terminal_view = self
            .entry_view_state
            .read(cx)
            .entry(entry_ix)
            .and_then(|entry| entry.terminal(terminal));

        // Keep the first header's animation mounted when the streamed command gains a terminal.
        let first_terminal = tool_call.terminals().next() == Some(terminal);
        let header_id = if first_terminal {
            format!("inner-tool-call-header-{entry_ix}")
        } else {
            terminal.entity_id().to_string()
        };
        let active = !command_finished && !needs_confirmation;
        let running = active && !tool_failed && tool_call.status() != ToolCallStatus::Paused;
        let header =
            TerminalToolHeader::new(header_id, header_group, is_expanded)
                .working_dir(working_dir)
                .command_name(shell_command_name(&Self::terminal_command_text(
                    &tool_call.label,
                    cx,
                )))
                .elapsed(time_elapsed)
                .running(running)
                .on_toggle_expand(cx.listener({
                    let id = tool_call.id.clone();
                    move |this, _event, window, cx| {
                        this.toggle_tool_call_expansion(entry_ix, &id, window, cx);
                    }
                }))
                .when(!self.transcript_only(cx) && active && terminal_data.is_process_backed(), |header| {
                    header.on_stop({
                        let terminal = terminal.clone();
                        cx.listener(move |this, _event, _window, cx| {
                            terminal.update(cx, |terminal, cx| {
                                terminal.stop_by_user(cx);
                            });
                            if AgentSettings::get_global(cx).cancel_generation_on_terminal_stop {
                                this.cancel_generation(cx);
                            }
                        })
                    })
                })
                .when(!self.transcript_only(cx) && active && terminal_data.can_cancel(), |header| {
                    let terminal_id = terminal_data.id().clone();
                    header
                        .on_stop(cx.listener(move |this, _event, _window, cx| {
                            this.cancel_terminal(terminal_id.clone(), cx);
                        }))
                        .stop_description("请求智能体停止此进程，已有输出会保留。")
                })
                .when_some(truncated_tooltip, |header, tooltip| {
                    header.truncated(tooltip)
                })
                .when(tool_failed || command_failed, |header| {
                    header.failed(output.and_then(|output| output.exit_status.exit_code))
                })
                .command_slot(command_element);

        let terminal_content = terminal_view.filter(|_| is_expanded).map(|terminal_view| {
            div()
                .rounded_b_lg()
                .text_size(theme_settings::ThemeSettings::get_global(cx).agent_ui_font_size(cx) - px(0.6))
                .h_full()
                .child(
                    div()
                        .on_action(cx.listener(|_this, _: &NewTerminal, window, cx| {
                            window.dispatch_action(NewThread.boxed_clone(), cx);
                            cx.stop_propagation();
                        }))
                        .child(terminal_view),
                )
        });

        v_flex()
            .when(layout == ToolCallLayout::Standalone, |this| {
                this.my_1p5()
                    .mx_5()
                    .border_1()
                    .when(tool_failed || command_failed, |card| card.border_dashed())
                    .border_color(border_color)
                    .rounded_lg()
            })
            .bg(cx.theme().colors().editor_background)
            .overflow_hidden()
            .map(|this| {
                if layout == ToolCallLayout::Floating {
                    this.child(
                        div()
                            .id(("floating-tool-call-body", terminal.entity_id()))
                            .debug_selector(|| "floating-terminal-tool-call-body".to_string())
                            .max_h_40()
                            .overflow_y_scroll()
                            .child(header)
                            .children(terminal_content),
                    )
                } else {
                    this.child(header).children(terminal_content)
                }
            })
            .when(!is_expanded, |this| {
                let lines = terminal_data
                    .inner()
                    .read(cx)
                    .last_n_non_empty_lines(TERMINAL_PREVIEW_LINES + 1);
                this.child(self.render_terminal_output_preview(
                    ("terminal-output-preview", terminal.entity_id()),
                    tool_call,
                    entry_ix,
                    terminal_output_preview(&lines.join("\n")),
                    cx,
                ))
            })
            .when_some(permission_request.filter(|_| !self.transcript_only(cx)), |this, request| {
                let is_first = self.is_first_tool_call(active_session_id, &tool_call.id, cx);
                this.child(self.render_permission_buttons(
                    self.thread.read(cx).session_id().clone(),
                    is_first,
                    request,
                    entry_ix,
                    focus_handle,
                    cx,
                ))
            })
            .children(generic_permissions.filter(|_| first_terminal))
            .into_any()
    }

    fn is_first_tool_call(
        &self,
        active_session_id: &acp_v2::SessionId,
        tool_call_id: &acp_v2::ToolCallId,
        cx: &App,
    ) -> bool {
        self.conversation
            .read(cx)
            .pending_tool_call(active_session_id, cx)
            .map_or(false, |(pending_session_id, pending_tool_call_id, _)| {
                self.thread.read(cx).session_id() == &pending_session_id
                    && tool_call_id == &pending_tool_call_id
            })
    }

    /// The answers of a completed `ask_user` call, read back from its output.
    fn ask_user_answers(tool_call: &ToolCall) -> Option<Vec<AskUserAnswer>> {
        if !tool_call
            .tool_name
            .as_ref()
            .is_some_and(|name| name.as_ref() == AskUserTool::NAME)
            || tool_call.status() != ToolCallStatus::Completed
        {
            return None;
        }
        serde_json::from_value(tool_call.raw_output.as_ref()?.get("answers")?.clone()).ok()
    }

    /// A completed `ask_user` call shows each question with the user's answer.
    fn render_ask_user_answers(answers: Vec<AskUserAnswer>, cx: &App) -> AnyElement {
        v_flex()
            // Same inset as message text rows, so the border lines up with the prose.
            .mx_5()
            .my_1()
            .px_3()
            .py_2()
            .gap_2()
            .rounded_lg()
            .border_1()
            .border_color(Self::card_border_color(cx))
            .child(
                Label::new("回答")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .children(answers.into_iter().map(|answer| {
                v_flex()
                    .gap_0p5()
                    .child(Label::new(answer.question).color(Color::Muted))
                    .child(match answer.answer {
                        Some(answer) => {
                            Label::new(answer.to_string()).weight(gpui::FontWeight::MEDIUM)
                        }
                        None => Label::new("未回答").color(Color::Disabled),
                    })
            }))
            .into_any_element()
    }

    /// Edits, terminals, subagents and anything awaiting approval stay standalone so they
    /// remain reviewable; other tools render as compact inline rows.
    fn is_inline_tool_call(&self, tool_call: &ToolCall, cx: &App) -> bool {
        if tool_call.is_subagent()
            || Self::is_plan_tool_call(tool_call)
            || Self::ask_user_answers(tool_call).is_some()
            || Self::is_todo_tool_call(tool_call)
            || tool_call.terminals().next().is_some()
            || tool_call.diffs().next().is_some()
            || matches!(
                tool_call.kind(),
                acp_v2::ToolKind::Execute
                    | acp_v2::ToolKind::Edit
                    | acp_v2::ToolKind::Delete
                    | acp_v2::ToolKind::Move
            )
            || matches!(tool_call.status(), ToolCallStatus::WaitingForConfirmation)
            || tool_call
                .content()
                .iter()
                .any(|content| matches!(content, ToolCallContent::DiffPatch { .. }))
        {
            return false;
        }
        !self.has_tool_permission(tool_call, cx)
    }

    fn has_tool_permission(&self, tool_call: &ToolCall, cx: &App) -> bool {
        let thread = self.thread.read(cx);
        if tool_call
            .authorization_id()
            .and_then(|id| thread.permission_request(id))
            .is_some()
        {
            return true;
        }
        thread.pending_permission_requests().any(|request| {
            request
                .generic_request()
                .and_then(|request| Self::permission_tool_id(thread, request))
                == Some(&tool_call.id)
        })
    }

    fn render_any_tool_call(
        &self,
        active_session_id: &acp_v2::SessionId,
        entry_ix: usize,
        tool_call: &ToolCall,
        focus_handle: &FocusHandle,
        layout: ToolCallLayout,
        is_live_turn: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let has_terminals = tool_call.terminals().next().is_some();
        let running = is_live_turn
            && matches!(
                tool_call.status(),
                ToolCallStatus::Pending | ToolCallStatus::InProgress
            );

        // Give every tool-call subtree a unique element-id prefix derived from
        // the globally-unique tool call id and the layout. This single wrapper
        // is what keeps all the `entry_ix`-keyed element ids inside the card
        // collision-free, even when the same tool call is rendered in multiple
        // places at once (inline list + floating awaiting-permission row) or
        // when subagent entries are inlined into the parent view's element tree.
        let container_id = ElementId::Name(SharedString::from(format!(
            "tool-call-{}-{}",
            tool_call.id.0,
            layout.id_str()
        )));

        div()
            .w_full()
            .id(container_id)
            .debug_selector(|| format!("tool-call-{}-{}", tool_call.id.0, layout.id_str()))
            .map(|this| {
                if tool_call.is_subagent() {
                    this.child(
                        self.render_subagent_tool_call(
                            active_session_id,
                            entry_ix,
                            tool_call,
                            focus_handle,
                            window,
                            cx,
                        ),
                    )
                    .children(self.render_generic_tool_permissions(
                        active_session_id,
                        tool_call,
                        cx,
                    ))
                } else if Self::is_plan_tool_call(tool_call) {
                    this.child(
                        div().px_5().child(self.render_plan_card(tool_call, running, cx)),
                    )
                } else if let Some(answers) = Self::ask_user_answers(tool_call) {
                    this.child(Self::render_ask_user_answers(answers, cx))
                } else if Self::is_todo_tool_call(tool_call) {
                    this.child(self.render_todo_update(tool_call, running))
                } else if has_terminals {
                    this.children(tool_call.terminals().map(|terminal| {
                        self.render_terminal_tool_call(
                            active_session_id,
                            entry_ix,
                            terminal,
                            tool_call,
                            focus_handle,
                            layout,
                            window,
                            cx,
                        )
                    }))
                } else {
                    this.child(self.render_tool_call(
                        active_session_id,
                        entry_ix,
                        tool_call,
                        focus_handle,
                        layout,
                        running,
                        window,
                        cx,
                    ))
                }
            })
    }

    fn render_tool_call(
        &self,
        active_session_id: &acp_v2::SessionId,
        entry_ix: usize,
        tool_call: &ToolCall,
        focus_handle: &FocusHandle,
        layout: ToolCallLayout,
        running: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let has_location = Self::tool_call_has_location(tool_call);
        let card_header_id = SharedString::from(format!("inner-tool-call-header-{entry_ix}"));
        let grep_output = self
            .entry_view_state
            .read(cx)
            .entry(entry_ix)
            .and_then(|entry| entry.grep_output());

        let failed_or_canceled = match tool_call.status() {
            ToolCallStatus::Rejected | ToolCallStatus::Canceled | ToolCallStatus::Failed => true,
            _ => false,
        };

        let generic_permissions =
            self.render_generic_tool_permissions(active_session_id, tool_call, cx);
        let needs_confirmation =
            matches!(tool_call.status(), ToolCallStatus::WaitingForConfirmation)
                || generic_permissions.is_some();
        let running = running && !needs_confirmation;
        let is_terminal_tool = matches!(tool_call.kind(), acp_v2::ToolKind::Execute);

        let is_edit = matches!(tool_call.kind(), acp_v2::ToolKind::Edit)
            || tool_call.diffs().next().is_some()
            || tool_call
                .content()
                .iter()
                .any(|content| matches!(content, ToolCallContent::DiffPatch { .. }));

        let is_cancelled_edit = is_edit && matches!(tool_call.status(), ToolCallStatus::Canceled);
        let has_diff_changes = is_cancelled_edit
            && tool_call
                .diffs()
                .next()
                .is_some_and(|diff| diff.read(cx).has_changes(cx));
        let use_card_layout = needs_confirmation || is_edit || is_terminal_tool;

        let should_show_raw_input = tool_call_shows_raw_input(tool_call);
        let raw_input_markdown = self
            .entry_view_state
            .read(cx)
            .entry(entry_ix)
            .and_then(|entry| entry.raw_input_markdown());

        let has_content = !tool_call.content().is_empty()
            || (should_show_raw_input && tool_call.raw_input.is_some());

        let is_collapsible = has_content
            && !needs_confirmation
            && self
                .entry_view_state
                .read(cx)
                .is_tool_call_expandable(tool_call);
        let is_open = self
            .entry_view_state
            .read(cx)
            .is_tool_call_content_visible(tool_call)
            || generic_permissions.is_some();

        // Generic tool calls are one-line cards that grow to hold their output. File reads stay
        // compact rows, since a group can hold dozens of them, unless they're opened.
        let is_read = matches!(tool_call.kind(), acp_v2::ToolKind::Read);
        let use_row_card = !use_card_layout && (is_open || (!has_location && !is_read));
        let has_card_header = use_card_layout || use_row_card;
        // Rows with a location already open the file on click.
        let row_toggles_output = use_row_card && is_collapsible && !has_location;

        let completed_icon = (use_row_card && tool_call.status() == ToolCallStatus::Completed)
            .then(|| Icon::new(IconName::Check).color(Color::Success));

        let grep_view = grep_output.clone().filter(|_| {
            !matches!(
                tool_call.status(),
                ToolCallStatus::WaitingForConfirmation | ToolCallStatus::Rejected
            )
        });

        // NewDiff only expands the card once the edit has already produced its result.
        let show_edit_loading = running
            && is_edit
            && tool_call.content().is_empty()
            && (is_open || AgentSettings::get_global(cx).expand_edit_card)
            && (self.as_native_connection(cx).is_some()
                || agent::antigravity_tool_thread(self.thread.read(cx)).is_some());
        let tool_output_display = if show_edit_loading {
            Some(self.render_diff_loading(cx))
        } else if is_open && let Some(grep_output) = grep_view {
            Some(self.render_grep_output(entry_ix, tool_call, &grep_output, window, cx))
        } else if is_open {
            match tool_call.status() {
                ToolCallStatus::WaitingForConfirmation => {
                    let confirmation_content = v_flex()
                        .w_full()
                        .children(tool_call.content().iter().enumerate().map(
                            |(content_ix, content)| {
                                div()
                                    .child(self.render_tool_call_content(
                                        active_session_id,
                                        entry_ix,
                                        content,
                                        content_ix,
                                        tool_call,
                                        use_card_layout,
                                        failed_or_canceled,
                                        focus_handle,
                                        window,
                                        cx,
                                    ))
                                    .into_any_element()
                            },
                        ))
                        .when(should_show_raw_input, |this| {
                            let is_raw_input_expanded =
                                self.expanded_tool_call_raw_inputs.contains(&tool_call.id);

                            this.child(
                                v_flex()
                                    .p_2()
                                    .gap_1p5()
                                    .border_t_1()
                                    .border_color(self.tool_card_border_color(cx))
                                    .child(
                                        h_flex()
                                            .id("disclosure_container")
                                            .px_1()
                                            .py_0p5()
                                            .gap_1()
                                            .justify_between()
                                            .rounded_sm()
                                            .cursor_pointer()
                                            .hover(|s| s.bg(cx.theme().colors().element_hover))
                                            .child(tool_io_section_header("参数", None))
                                            .child(
                                                Disclosure::new(
                                                    ("raw-input-disclosure", entry_ix),
                                                    is_raw_input_expanded,
                                                )
                                                .opened_icon(IconName::ChevronUp)
                                                .closed_icon(IconName::ChevronDown),
                                            )
                                            .on_click(cx.listener({
                                                let id = tool_call.id.clone();
                                                move |this: &mut Self, _, _, cx| {
                                                    this.toggle_tool_call_raw_input(&id, cx);
                                                }
                                            })),
                                    )
                                    .when(is_raw_input_expanded, |this| {
                                        this.children(raw_input_markdown.clone().map(
                                            |input| self.render_raw_input_panel(input, window, cx),
                                        ))
                                    }),
                            )
                        });

                    confirmation_content.into_any()
                }
                ToolCallStatus::Pending
                | ToolCallStatus::InProgress
                | ToolCallStatus::Paused
                | ToolCallStatus::Completed
                | ToolCallStatus::Failed
                | ToolCallStatus::Canceled => {
                    let raw_input = raw_input_markdown.clone().filter(|_| should_show_raw_input);
                    let has_output = !tool_call.content().is_empty();
                    let (output_label, output_dot) = match tool_call.status() {
                        ToolCallStatus::Completed => ("结果", cx.theme().status().success),
                        ToolCallStatus::Failed => ("错误", cx.theme().status().error),
                        ToolCallStatus::Canceled => ("已取消", cx.theme().colors().text_muted),
                        _ => ("进行中", cx.theme().colors().text_muted),
                    };
                    let combined_output = self
                        .entry_view_state
                        .read(cx)
                        .entry(entry_ix)
                        .and_then(|entry| entry.combined_tool_output());
                    let outputs: Vec<AnyElement> = if let Some(markdown) = combined_output {
                        // One Markdown builds only the matches scrolled into view, where an
                        // element per link and code block would build every one of them.
                        let output_id =
                            SharedString::from(format!("tool-call-output-{entry_ix}-combined"));
                        vec![
                            div()
                                .id(output_id.clone())
                                .debug_selector(move || output_id.to_string())
                                .child(self.render_markdown_output(
                                    markdown, entry_ix, 0, tool_call, true, window, cx,
                                ))
                                .into_any_element(),
                        ]
                    } else {
                        tool_call
                            .content()
                            .iter()
                            .enumerate()
                            .map(|(content_ix, content)| {
                                let output_id = SharedString::from(format!(
                                    "tool-call-output-{entry_ix}-{content_ix}"
                                ));
                                div()
                                    .id(output_id.clone())
                                    .debug_selector(move || output_id.to_string())
                                    .child(self.render_tool_call_content(
                                        active_session_id,
                                        entry_ix,
                                        content,
                                        content_ix,
                                        tool_call,
                                        true,
                                        failed_or_canceled,
                                        focus_handle,
                                        window,
                                        cx,
                                    ))
                                    .into_any_element()
                            })
                            .collect()
                    };
                    let sections = v_flex()
                        .when_some(raw_input, |this, input| {
                            this.child(
                                v_flex()
                                    .p_2()
                                    .gap_1p5()
                                    .child(tool_io_section_header("参数", None))
                                    .child(
                                        div()
                                            .id(("tool-call-raw-input-markdown", entry_ix))
                                            .child(self.render_raw_input_panel(input, window, cx)),
                                    ),
                            )
                            .when(has_output, |this| {
                                this.child(
                                    div().px_2().pt_1().child(tool_io_section_header(
                                        output_label,
                                        Some(output_dot),
                                    )),
                                )
                            })
                        })
                        .children(outputs);

                    v_flex()
                        .when(!is_edit && !is_terminal_tool, |this| {
                            this.border_t_1()
                                .border_color(self.tool_card_border_color(cx))
                        })
                        .map(|this| {
                            if is_edit {
                                this.child(sections)
                            } else {
                                this.child(self.render_tool_output_scroll(entry_ix, sections, cx))
                            }
                        })
                        .into_any()
                }
                ToolCallStatus::Rejected => Empty.into_any(),
            }
            .into()
        } else {
            None
        };

        let show_terminal_preview = is_terminal_tool && !is_open && !needs_confirmation;
        let output_preview = show_terminal_preview
            .then(|| {
                tool_call
                    .content()
                    .iter()
                    .find_map(|content| match content {
                        ToolCallContent::ContentBlock { block, .. }
                            if block.text_content_chunks(cx).is_some() =>
                        {
                            Some(block)
                        }
                        _ => None,
                    })
            })
            .flatten()
            .and_then(|block| match block.text_content_markdown() {
                Some(markdown) => {
                    let markdown_id = markdown.entity_id();
                    let markdown = markdown.read(cx);
                    let mut previews = self.terminal_output_previews.borrow_mut();
                    let preview = previews.entry(markdown_id).or_default();
                    preview.update(markdown.source_chunks(), markdown.source_key());
                    preview.preview.clone()
                }
                None => terminal_output_preview(terminal_output_text(block.text_content(cx)?)),
            });

        let permission_buttons = if !self.transcript_only(cx) && let Some(request) = tool_call
            .authorization_id()
            .and_then(|id| self.thread.read(cx).permission_request(id))
        {
            Some(self.render_permission_buttons(
                self.thread.read(cx).session_id().clone(),
                self.is_first_tool_call(active_session_id, &tool_call.id, cx),
                request,
                entry_ix,
                focus_handle,
                cx,
            ))
        } else {
            None
        };

        let body = v_flex()
            .when(is_edit, |this| this.group(DIFF_PREVIEW_GROUP))
            .map(|this| {
                if is_terminal_tool {
                    this.child(
                        TerminalToolHeader::new(
                            card_header_id.clone(),
                            card_header_id.clone(),
                            is_open,
                        )
                        .running(running)
                        .when(is_collapsible, |header| {
                            header.on_toggle_expand(cx.listener({
                                let id = tool_call.id.clone();
                                move |this, _, window, cx| {
                                    this.toggle_tool_call_expansion(entry_ix, &id, window, cx);
                                }
                            }))
                        })
                        .command_name(shell_command_name(&Self::terminal_command_text(
                            &tool_call.label,
                            cx,
                        )))
                        .command_slot(self.render_collapsible_command(
                            card_header_id.clone(),
                            tool_call.label.clone(),
                            window,
                            cx,
                        )),
                    )
                } else {
                    this.child(
                        h_flex()
                            .id(("tool-call-header", entry_ix))
                            .group(&card_header_id)
                            .relative()
                            .w_full()
                            .justify_between()
                            .when(has_card_header, |this| {
                                this.map(|this| {
                                    if is_edit {
                                        // Cursor's file header is a touch taller than other tool rows.
                                        this.px_1p5().py_1p5()
                                    } else if use_row_card {
                                        this.px_1p5().py_1p5()
                                    } else {
                                        this.p_0p5()
                                    }
                                })
                                .rounded_t(rems_from_px(7_f32))
                                // Edit cards share the code's background, as Cursor does.
                                .bg(if is_edit {
                                    cx.theme().colors().editor_background
                                } else {
                                    self.tool_card_header_bg(cx)
                                })
                            })
                            .when(row_toggles_output, |this| {
                                this.cursor_pointer().on_click(cx.listener({
                                    let id = tool_call.id.clone();
                                    move |this, _, window, cx| {
                                        this.toggle_tool_call_expansion(entry_ix, &id, window, cx);
                                    }
                                }))
                            })
                            .when(is_edit && tool_call.locations.len() == 1, |this| {
                                this.cursor(CursorStyle::PointingHand)
                                    .hover(|s| s.bg(cx.theme().colors().element_hover))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_tool_call_location(entry_ix, 0, window, cx);
                                    }))
                            })
                            .child(self.render_tool_call_label(
                                entry_ix,
                                tool_call,
                                is_edit,
                                is_cancelled_edit,
                                has_diff_changes,
                                has_card_header,
                                !(layout == ToolCallLayout::Embedded && !has_card_header),
                                row_toggles_output,
                                running,
                                window,
                                cx,
                            ))
                            .child(
                                h_flex()
                                    .child(tool_status_icon(running, IconSize::XSmall, completed_icon))
                                    .when(is_collapsible || failed_or_canceled || use_row_card, |this| {
                                        let diff_for_discard = if has_diff_changes
                                            && is_cancelled_edit
                                        {
                                            tool_call.diffs().next().cloned()
                                        } else {
                                            None
                                        };

                                        this.child(
                                            h_flex()
                                                .pr_0p5()
                                                .gap_1()
                                                .children(grep_output.as_ref().and_then(|grep| grep.summary()).map(|summary| {
                                                    div().flex_none().pl_2().whitespace_nowrap().child(
                                                        Label::new(summary)
                                                            .size(Self::tool_card_meta_label_size(window, cx))
                                                            .color(Color::Muted),
                                                    )
                                                }))
                                                .when(row_toggles_output, |this| {
                                                    this.child(rotating_disclosure(
                                                        ("expand-output-rotation", entry_ix),
                                                        is_open,
                                                        Disclosure::new(
                                                            ("expand-output", entry_ix),
                                                            is_open,
                                                        ),
                                                    ))
                                                })
                                                // Open edit cards match Cursor: no collapse chevron in the header.
                                                .when(is_collapsible && !row_toggles_output && !(is_edit && is_open), |this| {
                                                    this.child(
                                                        Disclosure::new(
                                                            ("expand-output", entry_ix),
                                                            is_open,
                                                        )
                                                        .opened_icon(IconName::ChevronUp)
                                                        .closed_icon(IconName::ChevronDown)
                                                        .visible_on_hover(&card_header_id)
                                                        .on_click(cx.listener({
                                                            let id = tool_call.id.clone();
                                                            move |this: &mut Self,
                                                                  _,
                                                                  window,
                                                                  cx: &mut Context<Self>| {
                                                                this.toggle_tool_call_expansion(entry_ix, &id, window, cx);
                                                            }
                                                        })),
                                                    )
                                                })
                                                .when(failed_or_canceled, |this| {
                                                    if is_cancelled_edit && !has_diff_changes {
                                                        this.child(
                                                            div()
                                                                .id(entry_ix)
                                                                .tooltip(Tooltip::text(
                                                                    "已中断的编辑",
                                                                ))
                                                                .child(
                                                                    Icon::new(IconName::XCircle)
                                                                        .color(Color::Muted)
                                                                        .size(IconSize::Small),
                                                                ),
                                                        )
                                                    } else if is_cancelled_edit {
                                                        this
                                                    } else {
                                                        this.child(
                                                            Icon::new(IconName::Close)
                                                                .color(Color::Error)
                                                                .size(IconSize::Small),
                                                        )
                                                    }
                                                })
                                                .when_some(diff_for_discard, |this, diff| {
                                                    let tool_call_id = tool_call.id.clone();
                                                    let is_discarded = self
                                                        .discarded_partial_edits
                                                        .contains(&tool_call_id);

                                                    this.when(!is_discarded, |this| {
                                                        this.child(
                                                            IconButton::new(
                                                                ("discard-partial-edit", entry_ix),
                                                                IconName::Undo,
                                                            )
                                                            .icon_size(IconSize::Small)
                                                            .tooltip(move |_, cx| {
                                                                Tooltip::with_meta(
                                                                    "放弃已中断的编辑",
                                                                    None,
                                                                    "您可以放弃此已中断的部分编辑并恢复原始文件内容。",
                                                                    cx,
                                                                )
                                                            })
                                                            .on_click(cx.listener({
                                                                let tool_call_id =
                                                                    tool_call_id.clone();
                                                                move |this, _, _window, cx| {
                                                                    diff.update(cx, |diff, cx| {
                                                                        diff.discard_partial_edit(cx)
                                                                    });
                                                                    this.discarded_partial_edits
                                                                        .insert(
                                                                            tool_call_id.clone(),
                                                                        );
                                                                    cx.notify();
                                                                }
                                                            })),
                                                        )
                                                    })
                                                }),
                                        )
                                    })
                                    .when(
                                        tool_call.status() == ToolCallStatus::Paused,
                                        |this| {
                                            this.child(
                                                div()
                                                    .id(("paused-tool-call", entry_ix))
                                                    .pr_0p5()
                                                    .tooltip(Tooltip::text("已暂停"))
                                                    .child(
                                                        Icon::new(IconName::Clock)
                                                            .color(Color::Muted)
                                                            .size(IconSize::Small),
                                                    ),
                                            )
                                        },
                                    )
                                    .when(!self.transcript_only(cx) && tool_call.can_cancel(), |this| {
                                        let tool_call_id = tool_call.id.clone();
                                        this.child(
                                            IconButton::new(
                                                ("stop-tool-call", entry_ix),
                                                IconName::Stop,
                                            )
                                            .icon_size(IconSize::Small)
                                            .icon_color(Color::Error)
                                            .tooltip(Tooltip::text("停止工具调用"))
                                            .on_click(cx.listener(
                                                move |this, _, _window, cx| {
                                                    this.cancel_tool_call(
                                                        tool_call_id.clone(),
                                                        cx,
                                                    );
                                                },
                                            )),
                                        )
                                    }),
                            )

                    )
                }
            })
            .children(tool_output_display)
            .when(show_terminal_preview, |this| {
                this.child(self.render_terminal_output_preview(
                    ("terminal-output-preview", entry_ix),
                    tool_call,
                    entry_ix,
                    output_preview,
                    cx,
                ))
            });

        v_flex()
            .map(|this| {
                if use_row_card {
                    this.when(layout == ToolCallLayout::Standalone, |this| this.my_1())
                        .when(layout == ToolCallLayout::Embedded, |this| this.my_0p5())
                        .rounded_lg()
                        .border_1()
                        .when(failed_or_canceled, |this| this.border_dashed())
                        .border_color(self.tool_card_border_color(cx))
                        .when(row_toggles_output, |this| {
                            this.hover(|s| s.border_color(Self::card_emphasized_border_color(cx)))
                        })
                        .bg(cx.theme().colors().editor_background)
                        .overflow_hidden()
                } else if matches!(layout, ToolCallLayout::Embedded | ToolCallLayout::Floating) {
                    this
                } else if use_card_layout {
                    this.my_1p5()
                        .rounded_lg()
                        .border_1()
                        .when(failed_or_canceled, |this| this.border_dashed())
                        .border_color(if needs_confirmation {
                            Self::card_emphasized_border_color(cx)
                        } else {
                            self.tool_card_border_color(cx)
                        })
                        .bg(cx.theme().colors().editor_background)
                        .overflow_hidden()
                } else {
                    this.my_1()
                }
            })
            .when(layout == ToolCallLayout::Standalone, |this| {
                this.map(|this| {
                    if has_location && !use_card_layout {
                        this.ml_4()
                    } else {
                        this.ml_5()
                    }
                })
                .mr_5()
            })
            .map(|this| {
                if layout == ToolCallLayout::Floating {
                    this.child(
                        div()
                            .id(("floating-tool-call-body", entry_ix))
                            .max_h_40()
                            .overflow_y_scroll()
                            .child(body),
                    )
                } else {
                    this.child(body)
                }
            })
            .children(permission_buttons)
            .children(generic_permissions)
    }

    fn render_permission_buttons(
        &self,
        session_id: acp_v2::SessionId,
        is_first: bool,
        request: &PermissionRequest,
        entry_ix: usize,
        focus_handle: &FocusHandle,
        cx: &Context<Self>,
    ) -> Div {
        let (Some(options), Some(tool_call_id)) =
            (request.legacy_options(), request.legacy_tool_call_id())
        else {
            return div();
        };
        match options {
            PermissionOptions::Flat(options) => self.render_permission_buttons_flat(
                session_id,
                is_first,
                options,
                entry_ix,
                request.id,
                focus_handle,
                cx,
            ),
            PermissionOptions::Dropdown(choices) => self.render_permission_buttons_with_dropdown(
                is_first,
                choices,
                None,
                entry_ix,
                session_id,
                request.id,
                tool_call_id.clone(),
                focus_handle,
                cx,
            ),
            PermissionOptions::DropdownWithPatterns {
                choices,
                patterns,
                tool_name,
            } => self.render_permission_buttons_with_dropdown(
                is_first,
                choices,
                Some((patterns, tool_name)),
                entry_ix,
                session_id,
                request.id,
                tool_call_id.clone(),
                focus_handle,
                cx,
            ),
        }
    }

    fn render_permission_buttons_with_dropdown(
        &self,
        is_first: bool,
        choices: &[PermissionOptionChoice],
        patterns: Option<(&[PermissionPattern], &str)>,
        entry_ix: usize,
        session_id: acp_v2::SessionId,
        request_id: PermissionRequestId,
        tool_call_id: acp_v2::ToolCallId,
        focus_handle: &FocusHandle,
        cx: &Context<Self>,
    ) -> Div {
        let selection = self
            .conversation
            .read(cx)
            .permission_selections
            .get(&request_id);

        let selected_index = selection
            .and_then(|s| s.choice_index())
            .unwrap_or_else(|| choices.len().saturating_sub(1));

        let dropdown_label: SharedString =
            if matches!(selection, Some(PermissionSelection::SelectedPatterns(_))) {
                "始终允许选中的命令".into()
            } else {
                choices
                    .get(selected_index)
                    .or(choices.last())
                    .map(|choice| choice.label())
                    .unwrap_or_else(|| "仅此一次".into())
            };
        let permission_buttons_selector = {
            let session_id = session_id.clone();
            let dropdown_label = dropdown_label.clone();
            move || format!("PERMISSION_BUTTONS-{session_id}-{dropdown_label}")
        };

        let dropdown = if let Some((pattern_list, tool_name)) = patterns {
            self.render_permission_granularity_dropdown_with_patterns(
                choices,
                pattern_list,
                tool_name,
                dropdown_label,
                entry_ix,
                session_id.clone(),
                request_id,
                is_first,
                cx,
            )
        } else {
            self.render_permission_granularity_dropdown(
                choices,
                dropdown_label,
                entry_ix,
                session_id.clone(),
                request_id,
                tool_call_id,
                selected_index,
                is_first,
                cx,
            )
        };

        h_flex()
            .w_full()
            .debug_selector(permission_buttons_selector)
            .px_2()
            .py_1p5()
            .gap_2()
            .flex_wrap()
            .justify_between()
            .border_t_1()
            .border_color(self.tool_card_border_color(cx))
            .child(dropdown)
            .child(
                h_flex()
                    .ml_auto()
                    .gap_1p5()
                    .child(
                        Button::new(("deny-btn", entry_ix), "拒绝")
                            .color(Color::Muted)
                            .label_size(LabelSize::Small)
                            .when(is_first, |this| {
                                this.tooltip(Tooltip::for_action_title_in(
                                    "拒绝",
                                    &RejectOnce as &dyn Action,
                                    focus_handle,
                                ))
                            })
                            .on_click(cx.listener({
                                let session_id = session_id.clone();
                                move |this, _, window, cx| {
                                    this.authorize_with_granularity(
                                        session_id.clone(),
                                        request_id,
                                        false,
                                        window,
                                        cx,
                                    );
                                }
                            })),
                    )
                    .child(
                        Button::new(("allow-btn", entry_ix), "允许")
                            .style(ButtonStyle::Tinted(TintColor::Accent))
                            .label_size(LabelSize::Small)
                            .when(is_first, |this| {
                                this.key_binding(
                                    KeyBinding::for_action_in(
                                        &AllowOnce as &dyn Action,
                                        focus_handle,
                                        cx,
                                    )
                                    .map(|kb| kb.size(rems_from_px(12_f32))),
                                )
                            })
                            .on_click(cx.listener({
                                move |this, _, window, cx| {
                                    this.authorize_with_granularity(
                                        session_id.clone(),
                                        request_id,
                                        true,
                                        window,
                                        cx,
                                    );
                                }
                            })),
                    ),
            )
    }

    fn render_permission_granularity_dropdown(
        &self,
        choices: &[PermissionOptionChoice],
        current_label: SharedString,
        entry_ix: usize,
        session_id: acp_v2::SessionId,
        request_id: PermissionRequestId,
        tool_call_id: acp_v2::ToolCallId,
        selected_index: usize,
        is_first: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let menu_options: Vec<(usize, SharedString)> = choices
            .iter()
            .enumerate()
            .map(|(i, choice)| (i, choice.label()))
            .collect();

        let permission_dropdown_handle = self.permission_dropdown_handle.clone();

        PopoverMenu::new(("permission-granularity", entry_ix))
            .with_handle(permission_dropdown_handle)
            .trigger_on_mouse_down(
                Button::new(("granularity-trigger", entry_ix), current_label)
                    .end_icon(
                        Icon::new(IconName::ChevronDown)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .label_size(LabelSize::Small)
                    .when(is_first, |this| {
                        this.tooltip(Tooltip::for_action_title_in(
                            "权限范围",
                            &crate::OpenPermissionDropdown as &dyn Action,
                            &self.focus_handle(cx),
                        ))
                    }),
            )
            .menu(move |window, cx| {
                let tool_call_id = tool_call_id.clone();
                let session_id = session_id.clone();
                let options = menu_options.clone();

                Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                    for (index, display_name) in options.iter() {
                        let display_name = display_name.clone();
                        let index = *index;
                        let tool_call_id_for_entry = tool_call_id.clone();
                        let session_id = session_id.clone();
                        let is_selected = index == selected_index;
                        menu = menu.toggleable_entry(
                            display_name,
                            is_selected,
                            IconPosition::End,
                            None,
                            move |window, cx| {
                                window.dispatch_action(
                                    SelectPermissionGranularity {
                                        tool_call_id: tool_call_id_for_entry.0.to_string(),
                                        request_id: Some(request_id),
                                        session_id: Some(session_id.0.to_string()),
                                        index,
                                    }
                                    .boxed_clone(),
                                    cx,
                                );
                            },
                        );
                    }

                    menu
                }))
            })
            .into_any_element()
    }

    fn render_permission_granularity_dropdown_with_patterns(
        &self,
        choices: &[PermissionOptionChoice],
        patterns: &[PermissionPattern],
        _tool_name: &str,
        current_label: SharedString,
        entry_ix: usize,
        session_id: acp_v2::SessionId,
        request_id: PermissionRequestId,
        is_first: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let default_choice_index = choices.len().saturating_sub(1);
        let menu_options: Vec<(usize, SharedString)> = choices
            .iter()
            .enumerate()
            .map(|(i, choice)| (i, choice.label()))
            .collect();

        let pattern_options: Vec<(usize, SharedString)> = patterns
            .iter()
            .enumerate()
            .map(|(i, cp)| {
                (
                    i,
                    SharedString::from(format!("始终允许 `{}` 命令", cp.display_name)),
                )
            })
            .collect();

        let permission_dropdown_handle = self.permission_dropdown_handle.clone();
        let conversation = self.conversation.downgrade();

        PopoverMenu::new(("permission-granularity", entry_ix))
            .with_handle(permission_dropdown_handle.clone())
            .anchor(gpui::Anchor::TopRight)
            .attach(gpui::Anchor::BottomRight)
            .trigger_on_mouse_down(
                Button::new(("granularity-trigger", entry_ix), current_label)
                    .end_icon(
                        Icon::new(IconName::ChevronDown)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .label_size(LabelSize::Small)
                    .when(is_first, |this| {
                        this.tooltip(Tooltip::for_action_title_in(
                            "权限范围",
                            &crate::OpenPermissionDropdown as &dyn Action,
                            &self.focus_handle(cx),
                        ))
                    }),
            )
            .menu(move |window, cx| {
                let session_id = session_id.clone();
                let options = menu_options.clone();
                let patterns = pattern_options.clone();
                let conversation = conversation.clone();
                let dropdown_handle = permission_dropdown_handle.clone();

                Some(ContextMenu::build_persistent(
                    window,
                    cx,
                    move |menu, _window, cx| {
                        let mut menu = menu;

                        let selection = conversation.upgrade().and_then(|conversation| {
                            conversation
                                .read(cx)
                                .permission_selections
                                .get(&request_id)
                                .cloned()
                        });

                        let is_pattern_mode =
                            matches!(selection, Some(PermissionSelection::SelectedPatterns(_)));

                        // Granularity choices: "始终允许终端", "仅此一次"
                        for (index, display_name) in options.iter() {
                            let display_name = display_name.clone();
                            let index = *index;
                            let session_id = session_id.clone();
                            let is_selected = !is_pattern_mode
                                && selection
                                    .as_ref()
                                    .and_then(|s| s.choice_index())
                                    .map_or(index == default_choice_index, |ci| ci == index);

                            let conversation = conversation.clone();
                            menu = menu.toggleable_entry(
                                display_name,
                                is_selected,
                                IconPosition::End,
                                None,
                                move |_window, cx| {
                                    conversation
                                        .update(cx, |conversation, cx| {
                                            conversation.set_permission_choice(
                                                &session_id,
                                                request_id,
                                                index,
                                                cx,
                                            );
                                        })
                                        .log_err();
                                },
                            );
                        }

                        menu = menu.separator().header("选择选项…");

                        for (pattern_index, label) in patterns.iter() {
                            let label = label.clone();
                            let pattern_index = *pattern_index;
                            let session_id = session_id.clone();
                            let is_checked = selection
                                .as_ref()
                                .is_some_and(|s| s.is_pattern_checked(pattern_index));

                            let conversation = conversation.clone();
                            menu = menu.toggleable_entry(
                                label,
                                is_checked,
                                IconPosition::End,
                                None,
                                move |_window, cx| {
                                    conversation
                                        .update(cx, |conversation, cx| {
                                            conversation.toggle_permission_pattern(
                                                &session_id,
                                                request_id,
                                                pattern_index,
                                                cx,
                                            );
                                        })
                                        .log_err();
                                },
                            );
                        }

                        let any_patterns_checked = selection
                            .as_ref()
                            .is_some_and(|s| s.has_any_checked_patterns());
                        let dropdown_handle = dropdown_handle.clone();
                        menu = menu.custom_row(move |_window, _cx| {
                            div()
                                .py_1()
                                .w_full()
                                .child(
                                    Button::new("apply-patterns", "应用")
                                        .full_width()
                                        .style(ButtonStyle::Outlined)
                                        .label_size(LabelSize::Small)
                                        .disabled(!any_patterns_checked)
                                        .on_click({
                                            let dropdown_handle = dropdown_handle.clone();
                                            move |_event, _window, cx| {
                                                dropdown_handle.hide(cx);
                                            }
                                        }),
                                )
                                .into_any_element()
                        });

                        menu
                    },
                ))
            })
            .into_any_element()
    }

    fn render_permission_buttons_flat(
        &self,
        session_id: acp_v2::SessionId,
        is_first: bool,
        options: &[acp_v2::PermissionOption],
        entry_ix: usize,
        request_id: PermissionRequestId,
        focus_handle: &FocusHandle,
        cx: &Context<Self>,
    ) -> Div {
        let mut seen_kinds: ArrayVec<acp_v2::PermissionOptionKind, 3, u8> = ArrayVec::new();

        let options = options.iter().sorted_by_key(|option| match option.kind {
            acp_v2::PermissionOptionKind::AllowOnce => 2,
            acp_v2::PermissionOptionKind::AllowAlways => 1,
            _ => 0,
        });

        h_flex()
            .w_full()
            .px_2()
            .py_1p5()
            .gap_1p5()
            .flex_wrap()
            .justify_end()
            .border_t_1()
            .border_color(self.tool_card_border_color(cx))
            .children(options.map(move |option| {
                let option_id = SharedString::from(option.option_id.0.clone());
                Button::new((option_id, entry_ix), option.name.clone())
                    .map(|this| {
                        let (this, action) = match &option.kind {
                            acp_v2::PermissionOptionKind::AllowOnce => (
                                this.style(ButtonStyle::Tinted(TintColor::Accent)),
                                Some(&AllowOnce as &dyn Action),
                            ),
                            acp_v2::PermissionOptionKind::AllowAlways => {
                                (this, Some(&AllowAlways as &dyn Action))
                            }
                            acp_v2::PermissionOptionKind::RejectOnce => {
                                (this.color(Color::Muted), Some(&RejectOnce as &dyn Action))
                            }
                            acp_v2::PermissionOptionKind::RejectAlways | _ => {
                                (this.color(Color::Muted), None)
                            }
                        };

                        let Some(action) = action else {
                            return this;
                        };

                        if !is_first || seen_kinds.contains(&option.kind) {
                            return this;
                        }

                        seen_kinds.push(option.kind.clone()).unwrap();

                        if matches!(option.kind, acp_v2::PermissionOptionKind::AllowOnce) {
                            this.key_binding(
                                KeyBinding::for_action_in(action, focus_handle, cx)
                                    .map(|kb| kb.size(rems_from_px(12_f32))),
                            )
                        } else {
                            this.tooltip(Tooltip::for_action_title_in(
                                option.name.clone(),
                                action,
                                focus_handle,
                            ))
                        }
                    })
                    .label_size(LabelSize::Small)
                    .on_click(cx.listener({
                        let option_id = option.option_id.clone();
                        let option_kind = option.kind.clone();
                        let session_id = session_id.clone();
                        move |this, _, window, cx| {
                            this.authorize_permission_request(
                                session_id.clone(),
                                request_id,
                                SelectedPermissionOutcome::new(
                                    option_id.clone(),
                                    option_kind.clone(),
                                ),
                                window,
                                cx,
                            );
                        }
                    }))
            }))
    }

    fn render_diff_loading(&self, cx: &Context<Self>) -> AnyElement {
        let bar = |n: u64, width_class: &str| {
            let bg_color = cx.theme().colors().element_active;
            let base = h_flex().h_1().rounded_full();

            let modified = match width_class {
                "w_4_5" => base.w_3_4(),
                "w_1_4" => base.w_1_4(),
                "w_2_4" => base.w_2_4(),
                "w_3_5" => base.w_3_5(),
                "w_2_5" => base.w_2_5(),
                _ => base.w_1_2(),
            };

            modified.bg(bg_color).with_compositor_opacity_animation(
                ElementId::Integer(n),
                Duration::from_secs(2),
                move |delta| {
                    let delta = (delta - 0.15 * n as f32) / 0.7;
                    let delta = 1.0 - (0.5 - delta).abs() * 2.;
                    let delta = ease_in_out(delta.clamp(0., 1.));
                    0.1 + 0.9 * delta
                },
            )
        };

        v_flex()
            .p_3()
            .gap_1()
            .rounded_b_md()
            .bg(cx.theme().colors().editor_background)
            .child(bar(0, "w_4_5"))
            .child(bar(1, "w_1_4"))
            .child(bar(2, "w_2_4"))
            .child(bar(3, "w_3_5"))
            .child(bar(4, "w_2_5"))
            .into_any_element()
    }

    fn tool_call_icon_tooltip(
        tool_name: Option<&SharedString>,
        interrupted_edit: bool,
    ) -> Option<SharedString> {
        let tool_name = tool_name.filter(|name| !name.trim().is_empty());
        match (tool_name, interrupted_edit) {
            (Some(name), true) => Some(format!("编辑中断\n工具: {name}").into()),
            (Some(name), false) => Some(format!("工具: {name}").into()),
            (None, true) => Some("已中断的编辑".into()),
            (None, false) => None,
        }
    }

    /// What a running read or edit works on, replacing a label that repeats the verb. Empty while
    /// the path is still streaming in, and `None` when the label should show as is.
    fn running_tool_detail(tool_call: &ToolCall, is_edit: bool, cx: &App) -> Option<SharedString> {
        fn file_name(path: &str) -> &str {
            path.rsplit(['/', '\\']).next().unwrap_or(path)
        }

        if is_edit {
            let path = tool_call
                .raw_input
                .as_ref()
                .and_then(|input| input.get("path"))
                .and_then(serde_json::Value::as_str);
            return match path {
                Some(path) => Some(file_name(path).to_string().into()),
                None => tool_call
                    .tool_name
                    .as_ref()
                    .is_some_and(|name| matches!(name.as_ref(), "edit_file" | "write_file"))
                    .then(SharedString::default),
            };
        }

        let source = tool_call.label.read(cx).source();
        let source = source.trim();
        if matches!(source, "Read" | "Read file" | "Read File") {
            return Some(SharedString::default());
        }
        let target = source
            .strip_prefix("Read file ")
            .or_else(|| source.strip_prefix("Read "))?;
        let detail = match target
            .strip_prefix('`')
            .and_then(|target| target.split_once('`'))
        {
            Some((path, suffix)) => format!("{}{suffix}", file_name(path)),
            None => target.to_string(),
        };
        Some(detail.into())
    }

    fn render_tool_call_label(
        &self,
        entry_ix: usize,
        tool_call: &ToolCall,
        is_edit: bool,
        has_failed: bool,
        has_diff_changes: bool,
        use_card_layout: bool,
        show_icon: bool,
        row_toggles_output: bool,
        running: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let has_location = Self::tool_call_has_location(tool_call);
        let is_file = is_edit && has_location;
        let running_verb = match tool_call.kind() {
            _ if running && is_edit => Some("正在编辑"),
            acp_v2::ToolKind::Read if running => Some("正在读取"),
            _ => None,
        };
        let running_detail =
            running_verb.and_then(|_| Self::running_tool_detail(tool_call, is_edit, cx));
        let title_font_size = rems(Self::tool_card_title_font_size(cx) / window.rem_size());
        let diff_stats = self
            .entry_view_state
            .read(cx)
            .entry(entry_ix)
            .filter(|_| is_edit)
            .map(|entry| entry.diff_stats_for_tool_call(tool_call, cx))
            .filter(|stats| stats.lines_added > 0 || stats.lines_removed > 0);
        let is_subagent_tool_call = tool_call.is_subagent();

        // Matches the file links in message prose, see `file_label` in `conversation_view.rs`.
        let file_color = is_file.then(|| {
            let background = if use_card_layout {
                self.tool_card_header_bg(cx)
            } else {
                cx.theme().colors().editor_background
            };
            tool_call.locations[0]
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| file_name_color(name, background))
                .unwrap_or(cx.theme().colors().text_accent)
        });

        let file_icon = if has_location {
            FileIcons::get_icon(&tool_call.locations[0].path, cx)
                .map(Icon::from_path)
                .unwrap_or(Icon::new(IconName::File))
                .size(IconSize::Small)
                .color(file_color.map_or(Color::Muted, Color::Custom))
        } else {
            Icon::new(IconName::ToolPencil).color(Color::Muted)
        };

        let interrupted_edit = is_file && has_failed && has_diff_changes;
        let tool_icon = if interrupted_edit {
            div()
                .child(DecoratedIcon::new(
                    file_icon,
                    Some(
                        IconDecoration::new(
                            IconDecorationKind::Triangle,
                            cx.theme().colors().editor_background,
                            cx,
                        )
                        .color(cx.theme().status().warning)
                        .position(gpui::Point {
                            x: px(-2.),
                            y: px(-2.),
                        }),
                    ),
                ))
                .into_any_element()
        } else if is_file {
            div().child(file_icon).into_any_element()
        } else if is_subagent_tool_call {
            Icon::new(self.agent_icon)
                .size(IconSize::Small)
                .color(Color::Muted)
                .into_any_element()
        } else {
            Icon::new(match tool_call.kind() {
                acp_v2::ToolKind::Read => IconName::ToolSearch,
                acp_v2::ToolKind::Edit => IconName::ToolPencil,
                acp_v2::ToolKind::Delete => IconName::ToolDeleteFile,
                acp_v2::ToolKind::Move => IconName::ArrowRightLeft,
                acp_v2::ToolKind::Search => IconName::ToolSearch,
                acp_v2::ToolKind::Execute => IconName::ToolTerminal,
                acp_v2::ToolKind::Think => IconName::ToolThink,
                acp_v2::ToolKind::Fetch => IconName::ToolWeb,
                acp_v2::ToolKind::SwitchMode => IconName::ArrowRightLeft,
                _ => IconName::ToolHammer,
            })
            .size(IconSize::Small)
            .color(Color::Muted)
            .into_any_element()
        };

        let gradient_overlay = {
            div()
                .absolute()
                .top_0()
                .right_0()
                .w_12()
                .h_full()
                .map(|this| {
                    if use_card_layout {
                        this.bg(linear_gradient(
                            90.,
                            linear_color_stop(self.tool_card_header_bg(cx), 1.),
                            linear_color_stop(self.tool_card_header_bg(cx).opacity(0.2), 0.),
                        ))
                    } else {
                        this.bg(linear_gradient(
                            90.,
                            linear_color_stop(cx.theme().colors().editor_background, 1.),
                            linear_color_stop(
                                cx.theme().colors().editor_background.opacity(0.2),
                                0.,
                            ),
                        ))
                    }
                })
        };

        h_flex()
            .id(("tool-call-label", entry_ix))
            .relative()
            .flex_1()
            .min_w_0()
            .h(window.line_height() - px(2.))
            .text_size(self.tool_name_font_size())
            .gap_1()
            .when(use_card_layout || (has_location && show_icon), |this| {
                this.px_1()
            })
            // Edit cards make the whole header clickable instead, see `render_tool_call`.
            .when(has_location && !is_edit, |this| {
                this.cursor(CursorStyle::PointingHand)
                    .rounded(rems_from_px(3_f32)) // Concentric border radius
                    .hover(|s| s.bg(cx.theme().colors().element_hover))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_tool_call_location(entry_ix, 0, window, cx);
                    }))
            })
            .overflow_hidden()
            .when(show_icon, |this| {
                this.child(
                    div()
                        .id(("tool-call-icon", entry_ix))
                        .flex_none()
                        .when_some(
                            Self::tool_call_icon_tooltip(
                                tool_call.tool_name.as_ref(),
                                interrupted_edit,
                            ),
                            |this, tooltip| this.tooltip(Tooltip::text(tooltip)),
                        )
                        .child(tool_icon),
                )
            })
            .when_some(running_verb, |this, verb| {
                this.child(
                    Label::new(verb)
                        .size(LabelSize::Custom(title_font_size))
                        .color(Color::Muted),
                )
            })
            .child(if has_location {
                h_flex()
                    .id(("open-tool-call-location", entry_ix))
                    .when(!is_edit, |this| this.flex_1())
                    .min_w_0()
                    .overflow_hidden()
                    .map(|this| {
                        if use_card_layout {
                            this.text_color(cx.theme().colors().text)
                        } else {
                            this.text_color(cx.theme().colors().text_muted)
                        }
                    })
                    .child(if is_edit {
                        let path = &tool_call.locations[0].path;
                        Label::new(
                            path.file_name()
                                .unwrap_or(path.as_os_str())
                                .to_string_lossy()
                                .into_owned(),
                        )
                        .size(LabelSize::Custom(title_font_size))
                        .color(file_color.map_or(Color::Muted, Color::Custom))
                        .truncate()
                        .into_any_element()
                    } else if let Some(detail) = running_detail {
                        Label::new(detail)
                            .size(LabelSize::Custom(title_font_size))
                            .color(Color::Muted)
                            .truncate()
                            .into_any_element()
                    } else {
                        self.render_markdown(
                            tool_call.label.clone(),
                            MarkdownStyle {
                                prevent_mouse_interaction: true,
                                ..self.read_file_label_markdown_style(
                                    tool_call,
                                    use_card_layout,
                                    window,
                                    cx,
                                )
                            },
                            cx,
                        )
                        .into_any_element()
                    })
                    .tooltip(Tooltip::text(if is_edit {
                        tool_call.locations[0].path.to_string_lossy().into_owned()
                    } else {
                        "转到文件".to_owned()
                    }))
                    .into_any_element()
            } else if let Some(detail) = running_detail {
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .child(
                        Label::new(detail)
                            .size(LabelSize::Custom(title_font_size))
                            .color(Color::Muted)
                            .truncate(),
                    )
                    .into_any()
            } else {
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .child({
                        let mut label_style = self.read_file_label_markdown_style(
                            tool_call,
                            use_card_layout,
                            window,
                            cx,
                        );
                        // On a card the tool name is the point of the row, so it outranks the verb.
                        if use_card_layout && tool_call.kind() != &acp_v2::ToolKind::Read {
                            label_style.inline_code.color = Some(cx.theme().colors().text);
                        }
                        // A card's title matches the card's contents rather than the thread's
                        // prose, and its code spans, such as a grep pattern, read as code.
                        if use_card_layout {
                            let font_size =
                                AbsoluteLength::from(Self::tool_card_title_font_size(cx));
                            label_style.base_text_style.font_size = font_size;
                            label_style.container_style.text.font_size = Some(font_size);
                            let buffer_font =
                                &theme_settings::ThemeSettings::get_global(cx).buffer_font;
                            label_style.inline_code.font_family = Some(buffer_font.family.clone());
                            label_style.inline_code.font_fallbacks = buffer_font.fallbacks.clone();
                            label_style.inline_code.font_size =
                                Some(AbsoluteLength::from(Self::tool_card_font_size(cx)));
                        }
                        label_style.prevent_mouse_interaction = row_toggles_output;
                        let markdown =
                            self.render_markdown(tool_call.label.clone(), label_style, cx);
                        if tool_call
                            .tool_name
                            .as_ref()
                            .is_some_and(|name| name.as_ref() == "read_file")
                        {
                            let start_line = tool_call
                                .locations
                                .first()
                                .and_then(|location| location.line)
                                .map(u64::from)
                                .or_else(|| {
                                    tool_call.raw_input.as_ref()?.get("start_line")?.as_u64()
                                })
                                .unwrap_or(1)
                                .max(1);
                            let resolver = self.code_span_resolver.clone();
                            markdown.on_code_span_link(move |path, cx| {
                                resolver.try_resolve(&format!("{path}:{start_line}"), cx)
                            })
                        } else {
                            markdown
                        }
                    })
                    .into_any()
            })
            .when_some(diff_stats, |this, stats| {
                this.child(
                    div().flex_none().child(
                        ui::DiffStat::new(
                            ("tool-call-diff-stat", entry_ix),
                            stats.lines_added as usize,
                            stats.lines_removed as usize,
                        )
                        .label_size(LabelSize::Custom(rems(
                            Self::tool_card_title_font_size(cx) / window.rem_size(),
                        ))),
                    ),
                )
            })
            .when(!is_edit, |this| this.child(gradient_overlay))
    }

    fn open_tool_call_location(
        &self,
        entry_ix: usize,
        location_ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<()> {
        let entry = self.thread.read(cx).entries().get(entry_ix)?;
        let (tool_call_location, agent_location) = entry.location(location_ix)?;
        if let AgentThreadEntry::ToolCall(call) = entry
            && call.locations.len() == 1
            && let Some(view) = self.entry_view_state.read(cx).entry(entry_ix)
        {
            let editor = call.diffs().exactly_one().ok()
                .and_then(|diff| view.editor_for_diff(diff))
                .or_else(|| {
                    call.content().iter().find_map(|content| {
                        let ToolCallContent::DiffPatch { render, .. } = content else {
                            return None;
                        };
                        let hunk = render.files.iter().flat_map(|file| &file.hunks)
                            .find(|hunk| Path::new(&hunk.path) == tool_call_location.path.as_path())?;
                        view.editor_for_patch_hunk(&hunk.buffer)
                    })
                });
            if let Some(editor) = editor {
                let snapshot = editor.read(cx).buffer().read(cx).snapshot(cx);
                if let Some(hunk) = snapshot.diff_hunks().next()
                    && let Some(buffer) = snapshot.buffer_for_id(hunk.buffer_id)
                    && let Some(path) = tool_call_location.path.to_str()
                {
                    let row = language::ToPoint::to_point(&hunk.buffer_range.start, buffer).row;
                    let position = Point::new(snapshot.source_row(hunk.buffer_id, row), 0);
                    self.open_diff_location(path, position, false, window, cx);
                    return Some(());
                }
            }
        }
        self.open_path_at_line(
            tool_call_location.path,
            tool_call_location.line,
            agent_location,
            window,
            cx,
        )
    }

    /// Opens `path`, absolute or starting with a project root name, at `agent_location` when it
    /// resolves in the opened buffer, else at the 1-based `line`.
    fn open_path_at_line(
        &self,
        path: PathBuf,
        line: Option<u32>,
        agent_location: Option<project::AgentLocation>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<()> {
        let project_path = self
            .project
            .upgrade()?
            .read(cx)
            .find_project_path(&path, cx);

        let open_task = self
            .workspace
            .update(cx, |workspace, cx| {
                if let Some(project_path) = project_path {
                    workspace.open_path(project_path, None, true, window, cx)
                } else {
                    workspace.open_abs_path(
                        path,
                        OpenOptions {
                            focus: Some(true),
                            ..Default::default()
                        },
                        window,
                        cx,
                    )
                }
            })
            .log_err()?;
        window
            .spawn(cx, async move |cx| {
                let item = open_task.await?;

                let Some(active_editor) = item.downcast::<Editor>() else {
                    return anyhow::Ok(());
                };

                active_editor.update_in(cx, |editor, window, cx| {
                    let snapshot = editor.buffer().read(cx).snapshot(cx);
                    if snapshot.as_singleton().is_some()
                        && let Some(agent_location) = agent_location
                        && let Some(anchor) = snapshot.anchor_in_excerpt(agent_location.position)
                    {
                        editor.change_selections(Default::default(), window, cx, |selections| {
                            selections.select_anchor_ranges([anchor..anchor]);
                        })
                    } else {
                        // ACP numbers lines from 1; editor rows start at 0.
                        let row = line.map_or(0, |line| line.saturating_sub(1));
                        editor.change_selections(Default::default(), window, cx, |selections| {
                            selections.select_ranges([Point::new(row, 0)..Point::new(row, 0)]);
                        })
                    }
                })?;

                anyhow::Ok(())
            })
            .detach_and_log_err(cx);

        None
    }

    fn render_tool_call_content(
        &self,
        session_id: &acp_v2::SessionId,
        entry_ix: usize,
        content: &ToolCallContent,
        context_ix: usize,
        tool_call: &ToolCall,
        card_layout: bool,
        has_failed: bool,
        focus_handle: &FocusHandle,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        match content {
            ToolCallContent::Text { markdown, .. } => self.render_markdown_output(
                markdown.clone(),
                entry_ix,
                context_ix,
                tool_call,
                card_layout,
                window,
                cx,
            ),
            ToolCallContent::ContentBlock { block, .. } => self.render_output_content_block(
                entry_ix,
                context_ix,
                block.as_view(),
                Some(tool_call),
                card_layout,
                window,
                cx,
            ),
            ToolCallContent::Diff(diff) | ToolCallContent::LegacyDiff { diff, .. } => {
                self.render_diff_editor(entry_ix, diff, tool_call, has_failed, cx)
            }
            ToolCallContent::Terminal { terminal, .. } => self.render_terminal_tool_call(
                session_id,
                entry_ix,
                terminal,
                tool_call,
                focus_handle,
                ToolCallLayout::Standalone,
                window,
                cx,
            ),
            ToolCallContent::DiffPatch { source, render } => {
                let files = render.files.iter().filter_map(|file| {
                    let change = source.changes.get(file.change_index)?;
                    Some(
                        v_flex()
                            .gap_1()
                            .p_2()
                            .when(context_ix > 0, |this| {
                                this.border_t_1()
                                    .border_color(self.tool_card_border_color(cx))
                            })
                            .child(
                                Label::new(acp_thread::diff_change_label(change))
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .when(file.hunks.is_empty(), |this| {
                                this.child(
                                    Label::new("无可用文本预览")
                                        .size(LabelSize::XSmall)
                                        .color(Color::Muted),
                                )
                            })
                            .children(file.hunks.iter().map(|hunk| {
                                v_flex()
                                    .group(DIFF_PREVIEW_GROUP)
                                    .child(
                                        Label::new(hunk.header.clone())
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted),
                                    )
                                    .when_some(
                                        self.entry_view_state.read(cx).entry(entry_ix).and_then(
                                            |entry| entry.editor_for_patch_hunk(&hunk.buffer),
                                        ),
                                        |this, editor| {
                                            this.child(
                                                self.render_diff_preview(entry_ix, editor, cx),
                                            )
                                        },
                                    )
                            })),
                    )
                });
                v_flex()
                    .children(files)
                    .when(
                        render.files.is_empty() && render.fallback.is_none(),
                        |this| {
                            this.p_2().child(
                                Label::new("无可用文本预览")
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            )
                        },
                    )
                    .when_some(render.fallback.as_ref(), |this, markdown| {
                        this.child(self.render_markdown_output(
                            markdown.clone(),
                            entry_ix,
                            context_ix,
                            tool_call,
                            card_layout,
                            window,
                            cx,
                        ))
                    })
                    .into_any_element()
            }
            ToolCallContent::SessionReference(reference) => {
                self.render_tool_call_session_reference(entry_ix, context_ix, reference, cx)
            }
            ToolCallContent::Other { markdown, .. } => self.render_markdown_output(
                markdown.clone(),
                entry_ix,
                context_ix,
                tool_call,
                card_layout,
                window,
                cx,
            ),
        }
    }

    fn render_tool_call_session_reference(
        &self,
        entry_ix: usize,
        context_ix: usize,
        reference: &acp_v2::SessionReference,
        cx: &Context<Self>,
    ) -> AnyElement {
        let element_id = format!("tool-call-session-reference-{entry_ix}-{context_ix}");
        let participant = match self.session_participant_label(&reference.session_id, cx) {
            Some(label) => div()
                .debug_selector({
                    let element_id = element_id.clone();
                    move || element_id
                })
                .child(
                    Button::new(SharedString::from(element_id), label)
                        .label_size(LabelSize::Small)
                        .tooltip(Tooltip::text("Open Session"))
                        .on_click(cx.listener({
                            let session_id = reference.session_id.clone();
                            move |this, _, window, cx| {
                                let Some(server_view) = this.server_view.upgrade() else {
                                    return;
                                };
                                server_view.update(cx, |view, cx| {
                                    view.navigate_to_thread(&session_id, None, window, cx)
                                });
                            }
                        })),
                )
                .into_any_element(),
            // The reference is display-only, so a session this conversation has no thread for
            // is shown rather than loaded.
            None => Label::new("Unavailable Session")
                .size(LabelSize::Small)
                .color(Color::Muted)
                .into_any_element(),
        };

        h_flex()
            .px_2()
            .py_1()
            .gap_1p5()
            .child(
                Icon::new(IconName::ForwardArrow)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(participant)
            .into_any_element()
    }

    fn render_output_content_block(
        &self,
        entry_ix: usize,
        context_ix: usize,
        content: acp_thread::ContentBlockView<'_>,
        tool_call: Option<&ToolCall>,
        card_layout: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        if let Some(markdown) = content.markdown() {
            if let Some(tool_call) = tool_call {
                self.render_markdown_output(
                    markdown.clone(),
                    entry_ix,
                    context_ix,
                    tool_call,
                    card_layout,
                    window,
                    cx,
                )
            } else {
                self.render_markdown(markdown.clone(), Self::prose_markdown_style(window, cx), cx)
                    .virtualize_blocks()
                    .into_any()
            }
        } else if let Some((resource, _)) = content.embedded_resource() {
            if tool_call.is_some() {
                self.render_embedded_resource_output(resource, context_ix, card_layout, cx)
            } else {
                self.render_embedded_resource_label(resource)
            }
        } else if let Some(resource_link) = content.resource_link() {
            self.render_resource_link(resource_link, card_layout, cx)
        } else if let Some((image, _)) = content.image() {
            let location = tool_call.and_then(|tool_call| tool_call.locations.first().cloned());
            self.render_image_output(entry_ix, image.clone(), location, card_layout, cx)
        } else {
            Empty.into_any_element()
        }
    }

    fn render_embedded_resource_output(
        &self,
        resource: &acp_v2::EmbeddedResource,
        context_ix: usize,
        card_layout: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        v_flex()
            .gap_1()
            .map(|this| {
                if card_layout {
                    this.p_2().when(context_ix > 0, |this| {
                        this.border_t_1()
                            .border_color(self.tool_card_border_color(cx))
                    })
                } else {
                    this.ml(rems(0.4))
                        .px_3p5()
                        .border_l_1()
                        .border_color(self.tool_card_border_color(cx))
                }
            })
            .child(self.render_embedded_resource_label(resource))
            .into_any_element()
    }

    fn render_embedded_resource_label(&self, resource: &acp_v2::EmbeddedResource) -> AnyElement {
        let uri = match &resource.resource {
            acp_v2::EmbeddedResourceResource::BlobResourceContents(blob) => blob.uri.as_str(),
            acp_v2::EmbeddedResourceResource::TextResourceContents(text) => text.uri.as_str(),
            _ => "",
        };
        if uri.is_empty() {
            Empty.into_any_element()
        } else {
            Label::new(uri.to_string())
                .size(LabelSize::XSmall)
                .color(Color::Muted)
                .into_any_element()
        }
    }

    fn render_resource_link(
        &self,
        resource_link: &acp_v2::ResourceLink,
        card_layout: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let uri: SharedString = resource_link.uri.clone().into();
        let is_file = resource_link.uri.strip_prefix("file://");

        let label: SharedString = if is_file.is_some() {
            resource_link.name.clone().into()
        } else {
            uri.clone()
        };

        let button_id = SharedString::from(format!("item-{}", uri));

        div()
            .map(|this| {
                if card_layout {
                    this.p_1()
                } else {
                    this.ml(rems(0.4))
                        .pl_2p5()
                        .border_l_1()
                        .border_color(self.tool_card_border_color(cx))
                }
            })
            .overflow_hidden()
            .child(
                Button::new(button_id, label)
                    .label_size(LabelSize::Small)
                    .color(Color::Muted)
                    .truncate(true)
                    .when(is_file.is_none(), |this| {
                        this.end_icon(
                            Icon::new(IconName::ArrowUpRight)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        )
                    })
                    .on_click(cx.listener({
                        let workspace = self.workspace.clone();
                        move |_, _, window, cx: &mut Context<Self>| {
                            open_link(uri.clone(), &workspace, window, cx);
                        }
                    })),
            )
            .into_any_element()
    }

    fn render_diff_editor(
        &self,
        entry_ix: usize,
        diff: &Entity<acp_thread::Diff>,
        tool_call: &ToolCall,
        has_failed: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let tool_progress = matches!(
            tool_call.status(),
            ToolCallStatus::InProgress | ToolCallStatus::Pending
        );

        let revealed_diff_editor = if let Some(entry) =
            self.entry_view_state.read(cx).entry(entry_ix)
            && let Some(editor) = entry.editor_for_diff(diff)
            && diff.read(cx).has_revealed_range(cx)
        {
            Some(editor)
        } else {
            None
        };

        let show_top_border = !has_failed || revealed_diff_editor.is_some();

        v_flex()
            .w_full()
            .min_w_0()
            .when(tool_call.diffs().nth(1).is_some(), |this| {
                this.group(DIFF_PREVIEW_GROUP)
            })
            .when(show_top_border, |this| {
                this.border_t_1()
                    .when(has_failed, |this| this.border_dashed())
                    .border_color(self.tool_card_border_color(cx))
            })
            .child(if let Some(editor) = revealed_diff_editor {
                self.render_diff_preview(entry_ix, editor, cx)
            } else if tool_progress && self.as_native_connection(cx).is_some() {
                self.render_diff_loading(cx)
            } else {
                Empty.into_any()
            })
            .into_any()
    }

    /// Diffs change with every streamed edit, so only the changed row is rebuilt and the list
    /// redrawn when the queued remeasure runs; notifying this view would rebuild every row.
    fn remeasure_diff_preview(&self, entry_ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.transcript_only(cx) {
            self.list_state.remeasure_items(entry_ix..entry_ix + 1);
            self.list_state.request_redraw(cx.entity_id(), cx);
            return;
        }
        if let Some(server_view) = self.server_view.upgrade() {
            server_view.update(cx, |server_view, cx| {
                server_view.queue_entry_remeasure(&self.thread, entry_ix, window, cx);
            });
        }
        // A subagent's entries also render in its parent's card, whose row only rebuilds
        // when this view notifies.
        if self.is_subagent() {
            cx.notify();
        }
    }

    fn render_diff_preview(
        &self,
        entry_ix: usize,
        editor: Entity<Editor>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let expanded = matches!(
            editor.read(cx).mode(),
            editor::EditorMode::AutoHeight {
                max_lines: Some(DIFF_EXPANDED_LINES),
                ..
            }
        );
        let has_more_lines = editor
            .read(cx)
            .buffer()
            .read(cx)
            .snapshot(cx)
            .max_point()
            .row
            >= DIFF_PREVIEW_LINES as u32;

        div()
            .relative()
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .child(editor.clone())
            .when(has_more_lines, |this| {
                let (icon, label) = if expanded {
                    (IconName::ChevronUp, "收起修改")
                } else {
                    (IconName::ChevronDown, "展开修改")
                };
                let editor_bg = cx.theme().colors().editor_background;
                // Extend the fade to the bottom but keep the toggle off the scrollbar tracks.
                this.child(
                    div()
                        .absolute()
                        .bottom_0()
                        .left_0()
                        .right_0()
                        .when(expanded, |this| {
                            this.right(DIFF_SCROLLBAR_WIDTH)
                                .pb(DIFF_SCROLLBAR_WIDTH + px(1.))
                        })
                        .bg(linear_gradient(
                            180.,
                            linear_color_stop(editor_bg.opacity(0.), 0.),
                            linear_color_stop(editor_bg.opacity(0.75), 1.),
                        ))
                        .child(
                            h_flex()
                                .id(("diff-preview-toggle", editor.entity_id()))
                                .role(gpui::Role::Button)
                                .tab_index(0)
                                .aria_label(label)
                                .aria_expanded(expanded)
                                .w_full()
                                .h_5()
                                .when(expanded, |this| this.pt_2())
                                .justify_center()
                                .cursor_pointer()
                                // Keep the card hovered while preventing clicks on the code below.
                                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .opacity(if expanded { 0.65 } else { 0. })
                                .group_hover(DIFF_PREVIEW_GROUP, |style| style.opacity(0.65))
                                .hover(|style| style.opacity(1.))
                                .focus_visible(|style| style.opacity(1.))
                                .child(Icon::new(icon).size(IconSize::Medium))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    editor.update(cx, |editor, cx| {
                                        editor.set_mode(editor::EditorMode::AutoHeight {
                                            min_lines: 1,
                                            max_lines: Some(if expanded {
                                                DIFF_PREVIEW_LINES
                                            } else {
                                                DIFF_EXPANDED_LINES
                                            }),
                                        });
                                        editor.set_show_horizontal_scrollbar(!expanded, cx);
                                        editor.set_show_vertical_scrollbar(!expanded, cx);
                                        editor.set_vertical_wheel_scroll(
                                            if expanded {
                                                editor::scroll::VerticalWheelScroll::Never
                                            } else {
                                                editor::scroll::VerticalWheelScroll::WhenFocused
                                            },
                                            cx,
                                        );
                                        if expanded {
                                            editor.set_scroll_position(
                                                gpui::point(0., 0.),
                                                window,
                                                cx,
                                            );
                                        } else {
                                            window.focus(&editor.focus_handle(cx), cx);
                                        }
                                        cx.notify();
                                    });
                                    this.remeasure_diff_preview(entry_ix, window, cx);
                                })),
                        ),
                )
            })
            .into_any_element()
    }

    fn render_markdown_output(
        &self,
        markdown: Entity<Markdown>,
        entry_ix: usize,
        context_ix: usize,
        tool_call: &ToolCall,
        card_layout: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let is_execute = matches!(tool_call.kind(), acp_v2::ToolKind::Execute);
        let progressive = card_layout
            && !matches!(tool_call.kind(), acp_v2::ToolKind::Edit)
            && tool_call.diffs().next().is_none()
            && !tool_call
                .content()
                .iter()
                .any(|content| matches!(content, ToolCallContent::DiffPatch { .. }));
        let mut markdown_style = if is_execute {
            MarkdownStyle::themed(MarkdownFont::Agent, window, cx)
        } else {
            Self::tool_io_markdown_style(window, cx)
        };
        if is_execute {
            let font_size =
                theme_settings::ThemeSettings::get_global(cx).agent_ui_font_size(cx) - px(0.6);
            markdown_style.base_text_style.font_size = font_size.into();
            markdown_style.container_style.text.font_size = Some(font_size.into());
            markdown_style.code_block.text.font_size = Some(font_size.into());
            markdown_style.inline_code.font_size = Some(font_size.into());
        }
        let output = self
            .render_numbered_read_file_output(
                markdown.clone(),
                entry_ix,
                context_ix,
                tool_call,
                markdown_style.clone(),
                cx,
            )
            .unwrap_or_else(|| {
                if is_execute {
                    let colors = TerminalOutputColors::new(cx);
                    self.render_markdown(markdown, markdown_style, cx)
                        .code_block_highlighter(move |text| colors.highlights(text))
                        .virtualize_blocks()
                        .when(progressive, |markdown| markdown.progressive_measurement())
                        .into_any()
                } else {
                    let colors = cx.theme().colors();
                    let (path_color, tag_color) = (colors.text_accent, colors.text_placeholder);
                    self.render_tool_io_markdown(markdown, markdown_style, cx)
                        .code_block_highlighter(move |text| {
                            tool_output_highlights(text, path_color, tag_color)
                        })
                        .virtualize_blocks()
                        .when(progressive, |markdown| markdown.progressive_measurement())
                        .into_any()
                }
            });

        v_flex()
            .gap_2()
            .map(|this| {
                if card_layout {
                    this.p_2().when(context_ix > 0, |this| {
                        this.border_t_1()
                            .border_color(self.tool_card_border_color(cx))
                    })
                } else {
                    this.ml(rems(0.4))
                        .px_3p5()
                        .border_l_1()
                        .border_color(self.tool_card_border_color(cx))
                }
            })
            .text_xs()
            .text_color(cx.theme().colors().text_muted)
            .child(output)
            .into_any_element()
    }

    fn render_numbered_read_file_output(
        &self,
        markdown: Entity<Markdown>,
        entry_ix: usize,
        context_ix: usize,
        tool_call: &ToolCall,
        markdown_style: MarkdownStyle,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let is_read_file = tool_call
            .tool_name
            .as_ref()
            .is_some_and(|tool_name| tool_name.as_ref() == "read_file");
        if !is_read_file {
            return None;
        }

        let parsed = parse_cat_numbered_markdown_code_block(markdown.read(cx).source())?;
        Some(
            CatNumberedCodeBlock {
                markdown,
                parsed,
                markdown_style,
                copy_button_id: format!("copy-read-file-output-{entry_ix}-{context_ix}"),
            }
            .into_any_element(),
        )
    }

    fn render_image_output(
        &self,
        entry_ix: usize,
        image: Arc<gpui::Image>,
        location: Option<ToolCallLocation>,
        card_layout: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        v_flex()
            .debug_selector(|| "agent-output-image".into())
            .gap_2()
            .map(|this| {
                if card_layout {
                    this.p_2()
                } else {
                    this.ml(rems(0.4))
                        .px_3p5()
                        .border_l_1()
                        .border_color(self.tool_card_border_color(cx))
                }
            })
            .when_some(location, |this, _loc| {
                this.child(
                    h_flex().w_full().justify_end().child(
                        Button::new(("go-to-file", entry_ix), "转到文件")
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_tool_call_location(entry_ix, 0, window, cx);
                            })),
                    ),
                )
            })
            .child(
                img(image)
                    .max_w_96()
                    .max_h_96()
                    .object_fit(ObjectFit::ScaleDown),
            )
            .into_any_element()
    }

    fn render_subagent_tool_call(
        &self,
        active_session_id: &acp_v2::SessionId,
        entry_ix: usize,
        tool_call: &ToolCall,
        focus_handle: &FocusHandle,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let mut cards = v_flex().mx_5().my_1p5().gap_3();
        let render = |id, info: Option<&acp_thread::SubagentSessionInfo>, item: Option<&acp_thread::SubagentBatchItem>| {
            let session_id = info.map(|info| info.session_id.clone());
            let view = session_id.as_ref().and_then(|session_id| {
                self.server_view.upgrade()
                    .and_then(|server| server.read(cx).as_connected())
                    .and_then(|connected| connected.threads.get(session_id))
            });
            let thread = view.map(|view| view.read(cx).thread.read(cx));
            let state = match item {
                Some(item) => SubagentCardState::for_batch_item(item, thread, SubagentStatus::from_tool_call(tool_call, cx)),
                None => SubagentCardState::for_subagent_tool_call(tool_call, thread, cx),
            };
            self.render_subagent_card(active_session_id, entry_ix, &SubagentCardId::ToolCall(id),
                &state, view, session_id, focus_handle, window, cx)
        };
        if tool_call.subagent_batch.is_empty() {
            return cards.child(render(tool_call.id.clone(), tool_call.subagent_session_info.as_ref(), None));
        }
        for (index, item) in tool_call.subagent_batch.iter().enumerate() {
            let key = format!("batch-{}-{index}", tool_call.id.0);
            let content = render(acp_v2::ToolCallId::new(key.clone()), item.session_info.as_ref(), Some(item));
            cards = cards.child(div().id(key).child(content));
        }
        cards
    }

    fn render_subagent_card(
        &self,
        active_session_id: &acp_v2::SessionId,
        entry_ix: usize,
        card_id: &SubagentCardId,
        state: &SubagentCardState,
        thread_view: Option<&Entity<ThreadView>>,
        referenced_subagent_session_id: Option<acp_v2::SessionId>,
        focus_handle: &FocusHandle,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let thread = thread_view
            .as_ref()
            .map(|view| view.read(cx).thread.clone());
        let action_log = thread.as_ref().map(|thread| thread.read(cx).action_log());
        let changed_files = action_log
            .map(|log| log.read(cx).changed_files(cx))
            .unwrap_or_default();

        let files_changed = changed_files.len();
        let mut diff_stats = DiffStats::default();
        for file in &changed_files {
            diff_stats.lines_added += file.diff_stats.lines_added;
            diff_stats.lines_removed += file.diff_stats.lines_removed;
        }

        let is_running = state.status == SubagentStatus::Running;
        let is_failed_or_canceled = state.status.is_failed_or_canceled();

        let model_name = thread_view
            .and_then(|view| view.read(cx).as_native_thread(cx))
            .and_then(|thread| {
                let thread = thread.read(cx);
                let model = thread.model()?;
                Some(model.name().0)
            });
        let thread_title = thread
            .as_ref()
            .and_then(|t| t.read(cx).title())
            .filter(|t| !t.is_empty());

        let has_title = thread_title.is_some() || state.label.is_some();
        let has_no_title_or_canceled = !has_title || is_failed_or_canceled;

        let title = state.title(thread_title);
        let title_font_size = rems(Self::tool_card_title_font_size(cx) / window.rem_size());
        let meta_size = Self::tool_card_meta_label_size(window, cx);

        let status_icon = format!("status-icon-{}", entry_ix);
        let diff_stat_id = format!("subagent-diff-{}", entry_ix);

        let icon =
            h_flex().w_4().justify_center().child(match state.status {
                SubagentStatus::Running => SpinnerLabel::new()
                    .size(LabelSize::Small)
                    .into_any_element(),
                SubagentStatus::Canceled => {
                    div()
                        .id(status_icon)
                        .child(Icon::new(IconName::Circle).size(IconSize::Small).color(
                            Color::Custom(cx.theme().colors().icon_disabled.opacity(0.5)),
                        ))
                        .tooltip(Tooltip::text("子代理已取消"))
                        .into_any_element()
                }
                SubagentStatus::Failed => div()
                    .id(status_icon)
                    .child(
                        Icon::new(IconName::Close)
                            .size(IconSize::Small)
                            .color(Color::Error),
                    )
                    .tooltip(Tooltip::text(
                        state.error.clone().unwrap_or_else(|| "子代理失败".into()),
                    ))
                    .into_any_element(),
                SubagentStatus::Completed => Icon::new(IconName::Check)
                    .size(IconSize::Small)
                    .color(Color::Success)
                    .into_any_element(),
                SubagentStatus::Idle => div()
                    .id(status_icon)
                    .child(
                        Icon::new(IconName::Circle)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .tooltip(Tooltip::text("子代理空闲；结果未知"))
                    .into_any_element(),
                SubagentStatus::Unknown => div()
                    .id(status_icon)
                    .child(
                        Icon::new(IconName::CircleHelp)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .tooltip(Tooltip::text("Subagent Status Unknown"))
                    .into_any_element(),
            });

        let open_tab = referenced_subagent_session_id
            .filter(|_| {
                let parent = self.thread.read(cx);
                let connection = parent.connection();
                thread_view.is_some()
                    || agent::antigravity_tool_thread(parent).is_some()
                    || (connection.supports_load_session() && !connection.announces_subagents())
            })
            .map(|session_id| {
                let parent_session_id = self.session_id.clone();
                let detail_entry = state.detail_entry();
                let server_view = self.server_view.clone();
                move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                    server_view
                        .update(cx, |view, cx| {
                            view.open_subagent_tab(
                                &session_id,
                                &parent_session_id,
                                detail_entry,
                                window,
                                cx,
                            );
                        })
                        .log_err();
                }
            });
        let open_tab_button = open_tab.clone().map(|open_tab| {
            div()
                .debug_selector(move || format!("subagent-open-tab-{entry_ix}"))
                .child(
                    IconButton::new(format!("subagent-open-tab-{card_id}"), IconName::ArrowUpRight)
                        .icon_size(IconSize::Small)
                        .icon_color(Color::Muted)
                        .tooltip(Tooltip::text("在工作区标签页中打开子代理"))
                        .on_click(open_tab),
                )
        });

        let stop_button = thread.filter(|_| state.can_stop).map(|thread| {
            div()
                .debug_selector(|| match card_id {
                    SubagentCardId::ToolCall(_) => format!("stop-subagent-{card_id}"),
                    SubagentCardId::SessionMessage(_) => format!("stop-subagent-{entry_ix}"),
                })
                .child(
                    IconButton::new(format!("stop-subagent-{entry_ix}"), IconName::Stop)
                        .icon_size(IconSize::Small)
                        .icon_color(Color::Error)
                        .tooltip(Tooltip::text("停止子代理"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.cancel_thread(&thread, cx).detach();
                        })),
                )
        });
        let has_header_actions = stop_button.is_some() || open_tab_button.is_some();

        v_flex()
            .w_full()
            .rounded_lg()
            .border_1()
            .when(has_no_title_or_canceled, |this| this.border_dashed())
            .border_color(self.tool_card_border_color(cx))
            .when(open_tab.is_some(), |this| {
                this.hover(|s| s.border_color(Self::card_emphasized_border_color(cx)))
            })
            .bg(cx.theme().colors().editor_background)
            .overflow_hidden()
            .child(
                h_flex()
                    .w_full()
                    .px_1p5()
                    .py_1p5()
                    .gap_1p5()
                    .justify_between()
                    .rounded_t(rems_from_px(7_f32))
                    .when(!has_no_title_or_canceled, |this| {
                        this.bg(self.tool_card_header_bg(cx))
                    })
                    .child(
                        h_flex()
                            .id(format!("subagent-title-{}", entry_ix))
                            .debug_selector(|| format!("subagent-title-{card_id}"))
                            .flex_1()
                            .min_w_0()
                            .h(window.line_height() - px(2.))
                            .px_1()
                            .gap_1p5()
                            .justify_between()
                            .rounded_sm()
                            .overflow_hidden()
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .flex_1()
                                    .gap_1p5()
                                    .justify_between()
                                    .child(
                                        h_flex()
                                            .min_w_0()
                                            .flex_initial()
                                            .gap_1p5()
                                            .child(icon)
                                            .child(
                                                Label::new(title.to_string())
                                                    .size(LabelSize::Custom(title_font_size))
                                                    .flex_1()
                                                    .truncate(),
                                            )
                                            .when_some(model_name, |this, model_name| {
                                                this.child(
                                                    Label::new(format!("· {model_name}"))
                                                        .size(meta_size)
                                                        .color(Color::Muted)
                                                        .truncate(),
                                                )
                                            }),
                                    )
                                    .when(files_changed > 0, |this| {
                                        this.child(
                                            h_flex()
                                                .flex_none()
                                                .gap_1p5()
                                                .child(
                                                    Label::new(format!(
                                                        "— {} {} 已更改",
                                                        files_changed,
                                                        if files_changed == 1 {
                                                            "file"
                                                        } else {
                                                            "files"
                                                        }
                                                    ))
                                                    .size(meta_size)
                                                    .color(Color::Muted),
                                                )
                                                .child(
                                                    DiffStat::new(
                                                        diff_stat_id.clone(),
                                                        diff_stats.lines_added as usize,
                                                        diff_stats.lines_removed as usize,
                                                    )
                                                    .label_size(meta_size),
                                                ),
                                        )
                                    }),
                            )
                            .when_some(open_tab, |this, open_tab| {
                                this.cursor_pointer()
                                    .hover(|s| s.bg(cx.theme().colors().element_hover))
                                    .tooltip(move |_, cx| {
                                        Tooltip::with_meta(
                                            title.to_string(),
                                            None,
                                            "在工作区标签页中打开子代理",
                                            cx,
                                        )
                                    })
                                    .on_click(open_tab)
                            }),
                    )
                    .when(has_header_actions, |this| {
                        this.child(
                            h_flex()
                                .flex_none()
                                .pr_0p5()
                                .gap_1()
                                .children(stop_button)
                                .children(open_tab_button),
                        )
                    }),
            )
            .when(thread_view.is_none(), |this| {
                this.when_some(state.error.clone(), |this, message| {
                    this.child(Callout::new().severity(Severity::Error).icon(IconName::XCircle).title(message))
                })
            })
            .when_some(thread_view, |this, thread_view| {
                let thread = &thread_view.read(cx).thread;
                let tv_session_id = thread.read(cx).session_id();
                let pending_tool_call = self
                    .conversation
                    .read(cx)
                    .pending_tool_call(tv_session_id, cx);

                if is_running
                    && let Some((_, subagent_tool_call_id, _)) = pending_tool_call
                    && let Some((entry_ix, tool_call)) = thread.read(cx).tool_call(&subagent_tool_call_id)
                {
                    this.child(Divider::horizontal().color(DividerColor::Border))
                        .child(thread_view.read(cx).render_any_tool_call(
                            active_session_id,
                            entry_ix,
                            tool_call,
                            focus_handle,
                            ToolCallLayout::Embedded,
                            is_running,
                            window,
                            cx,
                        ))
                } else {
                    this
                }
            })
            .into_any_element()
    }

    fn tool_card_header_bg(&self, cx: &Context<Self>) -> Hsla {
        cx.theme()
            .colors()
            .element_background
            .blend(cx.theme().colors().editor_foreground.opacity(0.025))
    }

    fn tool_card_border_color(&self, cx: &Context<Self>) -> Hsla {
        Self::card_border_color(cx)
    }

    /// Tool input and output sit in a card that only scrolls vertically, so code wraps. Prose is
    /// a step below the thread's text; code keeps the theme's monospace font, one step smaller.
    fn tool_io_markdown_style(window: &Window, cx: &App) -> MarkdownStyle {
        let agent_font_size = theme_settings::ThemeSettings::get_global(cx).agent_ui_font_size(cx);
        let font_size = agent_font_size * 0.95;
        let code_font_size = agent_font_size * 0.9;
        let mut style = MarkdownStyle::themed(MarkdownFont::Agent, window, cx).with_muted_text(cx);
        style.code_block_overflow_x_scroll = false;
        style.base_text_style.font_size = font_size.into();
        style.base_text_style.line_height = relative(1.5);
        style.container_style.text.font_size = Some(font_size.into());
        style.paragraph_line_height = relative(1.5);
        style.paragraph_spacing = px(6.);
        style.code_block.text.font_size = Some(code_font_size.into());
        style.code_block.text.line_height = Some(relative(1.6));
        style.inline_code.font_size = Some(code_font_size.into());
        style
    }

    /// The monospace style of grep result lines: the same size as the file names above them, so
    /// the code doesn't outweigh the structure.
    /// Built straight from the buffer font, as it's needed every frame and a full
    /// `MarkdownStyle` costs far more.
    fn tool_io_code_text_style(window: &Window, cx: &App) -> TextStyle {
        let buffer_font = &theme_settings::ThemeSettings::get_global(cx).buffer_font;
        let mut style = window.text_style();
        style.font_family = buffer_font.family.clone();
        style.font_fallbacks = buffer_font.fallbacks.clone();
        style.font_features = buffer_font.features.clone();
        style.font_weight = buffer_font.weight;
        style.font_size = Self::tool_card_font_size(cx).into();
        style.line_height = relative(1.55);
        style.color = cx.theme().colors().text_muted;
        style
    }

    /// Grep results are many locations, not one file, so they never open from the label.
    fn tool_call_has_location(tool_call: &ToolCall) -> bool {
        tool_call.locations.len() == 1 && !GrepOutput::is_grep(tool_call)
    }

    fn toggle_tool_call_raw_input(&mut self, id: &acp_v2::ToolCallId, cx: &mut Context<Self>) {
        if !self.expanded_tool_call_raw_inputs.remove(id) {
            self.expanded_tool_call_raw_inputs.insert(id.clone());
        }
        cx.notify();
    }

    /// Raw input JSON on a quiet inset surface.
    fn render_raw_input_panel(
        &self,
        input: Entity<Markdown>,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        div()
            .px_2()
            .py_1p5()
            .rounded_md()
            .bg(self.tool_card_header_bg(cx))
            .child(
                self.render_tool_io_markdown(
                    input,
                    self.tool_input_markdown_style(window, cx),
                    cx,
                )
                .virtualize_blocks(),
            )
    }

    fn render_grep_output(
        &self,
        entry_ix: usize,
        tool_call: &ToolCall,
        grep_output: &GrepOutput,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors();
        let params = &grep_output.params;
        let is_raw_input_expanded = self.expanded_tool_call_raw_inputs.contains(&tool_call.id);
        let raw_input_markdown = self
            .entry_view_state
            .read(cx)
            .entry(entry_ix)
            .and_then(|entry| entry.raw_input_markdown());

        let body_size = Self::tool_card_label_size(window, cx);
        let meta_size = Self::tool_card_meta_label_size(window, cx);

        let chip = |label: SharedString, icon: Option<IconName>| {
            let chip = ui::Chip::new(label)
                .label_size(meta_size)
                .label_color(Color::Muted)
                .icon_color(Color::Muted)
                .bg_color(colors.element_background.opacity(0.6))
                .border_color(colors.border_variant)
                .truncate();
            match icon {
                Some(icon) => chip.icon(icon),
                None => chip,
            }
        };
        let mut chips = vec![chip(
            params
                .path
                .clone()
                .map_or_else(|| "整个项目".into(), SharedString::from),
            Some(IconName::Folder),
        )];
        if let Some(glob) = &params.glob {
            chips.push(chip(glob.clone().into(), Some(IconName::Filter)));
        }
        if params.literal {
            chips.push(chip("字面量".into(), None));
        }
        if params.ignore_case {
            chips.push(chip("忽略大小写".into(), None));
        }
        if params.output_mode == agent::GrepOutputMode::FilesWithMatches {
            chips.push(chip("仅文件".into(), None));
        }
        if let Some(limit) = params.limit {
            chips.push(chip(format!("上限 {limit}").into(), None));
        }
        if params.offset > 0 {
            chips.push(chip(format!("偏移 {}", params.offset).into(), None));
        }

        let params_row = h_flex()
            .w_full()
            .px_2()
            .pt_2()
            .gap_2()
            .items_start()
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .flex_wrap()
                    .gap_1()
                    .children(chips),
            )
            .child(
                h_flex()
                    .flex_none()
                    .gap_0p5()
                    .when(raw_input_markdown.is_some(), |this| {
                        this.child(
                            IconButton::new(("grep-raw-input", entry_ix), IconName::Json)
                                .icon_size(IconSize::XSmall)
                                .icon_color(Color::Muted)
                                .toggle_state(is_raw_input_expanded)
                                .tooltip(Tooltip::text(if is_raw_input_expanded {
                                    "隐藏原始参数"
                                } else {
                                    "查看原始参数"
                                }))
                                .on_click(cx.listener({
                                    let id = tool_call.id.clone();
                                    move |this, _, _, cx| {
                                        this.toggle_tool_call_raw_input(&id, cx);
                                    }
                                })),
                        )
                    })
                    .when_some(grep_output.raw_text.clone(), |this, text| {
                        this.child(
                            CopyButton::new(("grep-copy-output", entry_ix), text)
                                .tooltip_label("复制结果"),
                        )
                    }),
            );

        let raw_input_panel = raw_input_markdown
            .filter(|_| is_raw_input_expanded)
            .map(|input| {
                div()
                    .px_2()
                    .pt_2()
                    .child(self.render_raw_input_panel(input, window, cx))
            });

        let open_at = |path: SharedString, line: u32| {
            cx.listener(move |this: &mut Self, _: &ClickEvent, window, cx| {
                this.open_path_at_line(PathBuf::from(&*path), Some(line), None, window, cx);
            })
        };

        let body = match &grep_output.body {
            GrepBody::Running => h_flex()
                .px_2()
                .py_2()
                .gap_1p5()
                .child(
                    Icon::new(IconName::LoadCircle)
                        .size(IconSize::XSmall)
                        .color(Color::Muted)
                        .with_rotate_animation(2),
                )
                .child(Label::new("正在搜索…").size(meta_size).color(Color::Muted))
                .into_any_element(),
            GrepBody::Error(message) => div()
                .p_2()
                .child(
                    h_flex()
                        .items_start()
                        .gap_1p5()
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .border_1()
                        .border_color(cx.theme().status().error_border.opacity(0.5))
                        .bg(cx.theme().status().error_background.opacity(0.4))
                        .child(
                            div().pt_0p5().child(
                                Icon::new(IconName::XCircle)
                                    .size(IconSize::XSmall)
                                    .color(Color::Error),
                            ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Label::new(message.clone()).size(body_size)),
                        ),
                )
                .into_any_element(),
            GrepBody::Empty(message) => h_flex()
                .px_2()
                .py_2()
                .gap_1p5()
                .child(
                    Icon::new(IconName::MagnifyingGlass)
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                )
                .child(
                    Label::new(message.clone())
                        .size(body_size)
                        .color(Color::Muted),
                )
                .into_any_element(),
            GrepBody::Results(results) => {
                let code_style = Self::tool_io_code_text_style(window, cx);
                // Every row has a fixed height, so files scrolled out of the output's view are
                // replaced by spacers of exactly their height and only the visible lines built.
                let line_height = code_style.line_height_in_pixels(window.rem_size());
                let header_height = (Self::tool_card_font_size(cx) * 1.9).round();
                let gap = px(4.);
                let separator_height = gap * 2. + px(1.);
                let scroll_top = self
                    .entry_view_state
                    .read(cx)
                    .entry(entry_ix)
                    .and_then(|entry| entry.tool_call_output_scroll_handle())
                    .map_or(Pixels::ZERO, |handle| -handle.offset().y);
                // A composited scroller paints a viewport past each edge for the compositor to
                // scroll into, so that much is built too.
                let viewport = terminal_view::TerminalView::max_embedded_height(window);
                let visible = scroll_top - viewport..scroll_top + viewport * 2.;

                let this = cx.entity().downgrade();
                let mut children = Vec::new();
                let mut skipped_height = Pixels::ZERO;
                let mut block_top = gap;
                for (file_ix, file) in results.files.iter().enumerate() {
                    let separator = if file_ix > 0 {
                        separator_height
                    } else {
                        Pixels::ZERO
                    };
                    let line_count = file.lines.as_ref().map_or(0, |lines| lines.line_count());
                    let lines_top = block_top + separator + header_height;
                    let block_bottom = if file.lines.is_some() {
                        lines_top + line_height * line_count as f32 + gap
                    } else {
                        lines_top
                    };
                    let is_visible = block_bottom > visible.start && block_top < visible.end;
                    let height = block_bottom - block_top;
                    block_top = block_bottom;
                    if !is_visible {
                        skipped_height += height;
                        continue;
                    }
                    if skipped_height > Pixels::ZERO {
                        children.push(div().flex_none().h(skipped_height).into_any_element());
                        skipped_height = Pixels::ZERO;
                    }
                    let line_at = |y: Pixels| {
                        (((y - lines_top) / line_height).max(0.) as usize).min(line_count)
                    };
                    let visible_lines =
                        line_at(visible.start)..line_at(visible.end + line_height - px(1.));

                    let file_icon = FileIcons::get_icon(Path::new(&*file.path), cx)
                        .filter(|icon| icon.starts_with("icons/"))
                        .map(Icon::from_path)
                        .unwrap_or(Icon::new(IconName::File))
                        .size(IconSize::Small)
                        .color(Color::Muted);
                    let trailing = match params.output_mode {
                        agent::GrepOutputMode::Content => file.count.to_string(),
                        agent::GrepOutputMode::FilesWithMatches => format!("L{}", file.first_line),
                    };
                    let (detail, tooltip) = if let Some(ranges) = &file.read_ranges {
                        (
                            Label::new(ranges.clone()).truncate(),
                            format!("{}\n{ranges}", file.path).into(),
                        )
                    } else {
                        let dir = if params.path.as_deref() == Some(&*file.dir) {
                            SharedString::default()
                        } else {
                            file.dir.clone()
                        };
                        (Label::new(dir).truncate_start(), file.path.clone())
                    };
                    let header = h_flex()
                        .id(("grep-file", file_ix))
                        .flex_none()
                        .w_full()
                        .h(header_height)
                        .px_1p5()
                        .gap_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .hover(|style| style.bg(colors.element_hover))
                        .tooltip(Tooltip::text(tooltip))
                        .on_click(open_at(file.path.clone(), file.first_line))
                        .child(file_icon)
                        .child(
                            div().flex_none().child(
                                Label::new(file.file_name.clone())
                                    .size(body_size)
                                    .weight(gpui::FontWeight::MEDIUM),
                            ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(detail.size(meta_size).color(Color::Muted)),
                        )
                        .child(
                            div()
                                .flex_none()
                                .px_1p5()
                                .rounded_full()
                                .bg(colors.element_background)
                                .child(
                                    Label::new(trailing)
                                        .size(meta_size)
                                        .color(Color::Muted)
                                        .buffer_font(cx),
                                ),
                        );
                    let lines = file.lines.as_ref().map(|lines| {
                        let this = this.clone();
                        let path = file.path.clone();
                        div()
                            .flex_none()
                            .pl_5()
                            .pr_1p5()
                            .pb(gap)
                            .child(lines.render(
                                file_ix,
                                visible_lines,
                                line_height,
                                &code_style,
                                move |line, window, cx| {
                                    this.update(cx, |this, cx| {
                                        this.open_path_at_line(
                                            PathBuf::from(&*path),
                                            Some(line),
                                            None,
                                            window,
                                            cx,
                                        );
                                    })
                                    .ok();
                                },
                                cx,
                            ))
                    });
                    // A hairline and a little air between files keeps each group readable.
                    children.push(
                        v_flex()
                            .flex_none()
                            .when(file_ix > 0, |this| {
                                this.mt(gap)
                                    .pt(gap)
                                    .border_t_1()
                                    .border_color(colors.border_variant.opacity(0.5))
                            })
                            .child(header)
                            .children(lines)
                            .into_any_element(),
                    );
                }
                if skipped_height > Pixels::ZERO {
                    children.push(div().flex_none().h(skipped_height).into_any_element());
                }
                v_flex().p(gap).children(children).into_any_element()
            }
        };

        let footer = grep_output.notes().map(|notes| {
            h_flex()
                .px_2()
                .py_1p5()
                .gap_1p5()
                .border_t_1()
                .border_color(self.tool_card_border_color(cx))
                .child(
                    Icon::new(IconName::Info)
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                )
                .child(Label::new(notes).size(meta_size).color(Color::Muted))
        });

        v_flex()
            .border_t_1()
            .border_color(self.tool_card_border_color(cx))
            .child(params_row)
            .children(raw_input_panel)
            .child(self.render_tool_output_scroll(entry_ix, body, cx))
            .children(footer)
            .into_any_element()
    }

    /// A calmer palette than the theme's for raw input JSON: accent keys, plain strings, one warm
    /// color for literals, and receding punctuation. Merging clones the whole syntax theme, so
    /// the result is kept until the theme changes.
    fn tool_input_syntax(&self, cx: &App) -> Arc<theme::SyntaxTheme> {
        let theme = cx.theme();
        let mut cached = self.tool_input_syntax.borrow_mut();
        if let Some((cached_theme, syntax)) = cached.as_ref()
            && Arc::ptr_eq(cached_theme, theme)
        {
            return syntax.clone();
        }

        let colors = theme.colors();
        let literal = theme.status().warning;
        // Merging keeps the theme's highlight ids valid, which a fresh `SyntaxTheme` wouldn't.
        let syntax = theme::SyntaxTheme::merge(
            theme.syntax().clone(),
            [
                ("property", colors.text_accent),
                ("property.json_key", colors.text_accent),
                ("string", colors.text),
                ("string.escape", colors.text),
                ("number", literal),
                ("boolean", literal),
                ("constant", literal),
                ("constant.builtin", literal),
                ("punctuation", colors.text_muted),
                ("punctuation.delimiter", colors.text_muted),
                ("punctuation.bracket", colors.text_muted),
            ]
            .into_iter()
            .map(|(capture, color)| {
                let style = gpui::HighlightStyle {
                    color: Some(color),
                    ..Default::default()
                };
                (capture.to_string(), style)
            })
            .collect(),
        );
        *cached = Some((theme.clone(), syntax.clone()));
        syntax
    }

    /// The raw input JSON sits flat in the card.
    fn tool_input_markdown_style(&self, window: &Window, cx: &App) -> MarkdownStyle {
        let mut style = Self::tool_io_markdown_style(window, cx);
        style.syntax = self.tool_input_syntax(cx);
        style.code_block.background = None;
        style.code_block.border_widths = Default::default();
        style.code_block.margin = Default::default();
        style.code_block.padding = Default::default();
        style
    }

    fn render_tool_io_markdown(
        &self,
        markdown: Entity<Markdown>,
        style: MarkdownStyle,
        cx: &App,
    ) -> MarkdownElement {
        self.render_markdown(markdown, style, cx)
            .code_block_renderer(CodeBlockRenderer::Default {
                copy_button_visibility: CopyButtonVisibility::VisibleOnHover,
                wrap_button_visibility: markdown::WrapButtonVisibility::Hidden,
                border: false,
            })
    }

    /// Reading-oriented typography for agent prose: looser leading, paragraph rhythm and heading weight.
    pub(crate) fn prose_markdown_style(window: &Window, cx: &App) -> MarkdownStyle {
        let mut style = MarkdownStyle::themed(MarkdownFont::Agent, window, cx);
        style.container_style.text.font_size = Some(style.base_text_style.font_size);
        style.base_text_style.line_height = relative(1.6);
        style.paragraph_line_height = relative(1.6);
        style.paragraph_spacing = px(12.);
        style.list_spacing = px(8.);
        style.heading.margin.top = Some(gpui::Length::Definite(px(20.).into()));
        style.heading.margin.bottom = Some(gpui::Length::Definite(px(8.).into()));
        if let Some(levels) = style.heading_level_styles.as_mut() {
            for level in [
                &mut levels.h1,
                &mut levels.h2,
                &mut levels.h3,
                &mut levels.h4,
                &mut levels.h5,
                &mut levels.h6,
            ]
            .into_iter()
            .flatten()
            {
                level.font_weight = Some(gpui::FontWeight::SEMIBOLD);
                level.line_height = Some(relative(1.3));
            }
        }
        let code_padding_y = DefiniteLength::Absolute(AbsoluteLength::Pixels(px(10.)));
        let code_padding_x = DefiniteLength::Absolute(AbsoluteLength::Pixels(px(12.)));
        style.code_block.padding.top = Some(code_padding_y);
        style.code_block.padding.bottom = Some(code_padding_y);
        style.code_block.padding.left = Some(code_padding_x);
        style.code_block.padding.right = Some(code_padding_x);
        style.code_block.margin.top = Some(gpui::Length::Definite(px(12.).into()));
        style.code_block.margin.bottom = Some(gpui::Length::Definite(px(12.).into()));
        let colors = cx.theme().colors();
        // The thread itself sits on the editor background, so code blocks take the surface color to stand apart.
        style.code_block.background = Some(colors.surface_background.into());
        // `text_muted` is translucent in some themes; blending over `text` keeps the body opaque.
        style.base_text_style.color = colors.text.blend(colors.text_muted.alpha(0.2));
        style.heading.text.color = Some(colors.text);
        style.strong.color = Some(colors.text);
        // Code blocks keep full-contrast plain text; only prose is softened.
        style.code_block.text.color = Some(colors.text);
        if let Some(color) = cx
            .theme()
            .syntax()
            .style_for_name("tag")
            .and_then(|highlight| highlight.color)
        {
            style.inline_code.color = Some(color);
        }
        style.list_marker_color = Some(colors.text_muted);
        style.block_quote.color = Some(colors.text_muted);
        style
    }

    fn read_file_label_markdown_style(
        &self,
        tool_call: &ToolCall,
        use_card_layout: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> MarkdownStyle {
        let mut style = self.tool_label_markdown_style(window, cx);
        if tool_call.kind() != &acp_v2::ToolKind::Read {
            return style;
        }
        style.container_style.text.white_space = Some(gpui::WhiteSpace::Nowrap);
        let color = (|| {
            if tool_call.locations.len() > 1 {
                return None;
            }

            let source = tool_call.label.read(cx).source();
            let (label_path, suffix) = source
                .strip_prefix("Read `")
                .or_else(|| source.strip_prefix("Read file `"))?
                .split_once('`')?;
            let valid_suffix = suffix.is_empty()
                || suffix.strip_prefix(" L").is_some_and(|ranges| {
                    ranges.split(", L").all(|range| {
                        !range.is_empty()
                            && range
                                .bytes()
                                .all(|byte| byte.is_ascii_digit() || byte == b'-')
                    })
                });
            if !valid_suffix || label_path.is_empty() {
                return None;
            }

            let path = if let Some(location) = tool_call.locations.first() {
                location.path.to_string_lossy().into_owned()
            } else {
                tool_call
                    .raw_input
                    .as_ref()?
                    .get("path")?
                    .as_str()?
                    .to_owned()
            };
            if label_path.contains(['/', '\\'])
                && style
                    .code_span_visible_range
                    .as_ref()
                    .and_then(|visible_range| visible_range(label_path, cx))
                    .is_none()
            {
                return None;
            }
            let path = path.replace('\\', "/");
            let label_path = label_path.replace('\\', "/");
            if path != label_path
                && !path
                    .strip_suffix(label_path.as_str())
                    .is_some_and(|prefix| prefix.ends_with('/'))
                && !label_path
                    .strip_suffix(path.as_str())
                    .is_some_and(|prefix| prefix.ends_with('/'))
            {
                return None;
            }

            let filename = label_path.rsplit('/').next()?;
            style.code_span_prefix_icon = FileIcons::get_icon(Path::new(filename), cx);
            let background = if use_card_layout {
                self.tool_card_header_bg(cx)
            } else {
                cx.theme().colors().editor_background
            };
            file_name_color(filename, background)
        })();
        if let Some(color) = color {
            style.inline_code.color = Some(color);
            style.link.color = Some(color);
        }
        style
    }

    /// Tool labels read as "verb `detail`": the verb stays muted, the code-span detail one step dimmer.
    fn tool_label_markdown_style(&self, window: &Window, cx: &App) -> MarkdownStyle {
        let colors = cx.theme().colors();
        let mut style = MarkdownStyle::themed(MarkdownFont::Agent, window, cx);
        style.container_style.text.font_size = Some(style.base_text_style.font_size);
        let resolver = self.code_span_resolver.clone();
        style.code_span_visible_range = Some(Arc::new(move |text, cx| {
            resolver.try_resolve(text, cx)?;
            Some(text.rfind(['/', '\\'])? + 1..text.len())
        }));
        style.base_text_style.color = colors.text_muted.blend(colors.text.opacity(0.4));
        style.inline_code = gpui::TextStyleRefinement {
            color: Some(colors.text_placeholder.blend(colors.text.opacity(0.4))),
            background_color: Some(gpui::transparent_black()),
            ..Default::default()
        };
        style
    }

    fn tool_name_font_size(&self) -> Rems {
        rems_from_px(13_f32)
    }

    /// Text inside tool cards, such as code and file names, scaled from the agent font size so
    /// cards follow the user's setting.
    fn tool_card_font_size(cx: &App) -> Pixels {
        theme_settings::ThemeSettings::get_global(cx).agent_ui_font_size(cx) * 0.95
    }

    /// The card's title, at the thread's prose size so it reads as a heading over its contents.
    fn tool_card_title_font_size(cx: &App) -> Pixels {
        theme_settings::ThemeSettings::get_global(cx).agent_ui_font_size(cx)
    }

    fn tool_card_label_size(window: &Window, cx: &App) -> LabelSize {
        LabelSize::Custom(rems(Self::tool_card_font_size(cx) / window.rem_size()))
    }

    /// Secondary card text: parameters, folders, counts and notes.
    fn tool_card_meta_label_size(window: &Window, cx: &App) -> LabelSize {
        let size = theme_settings::ThemeSettings::get_global(cx).agent_ui_font_size(cx) * 0.85;
        LabelSize::Custom(rems(size / window.rem_size()))
    }

    fn provider_by_name(name: &SharedString, cx: &App) -> Option<Arc<dyn LanguageModelProvider>> {
        LanguageModelRegistry::read_global(cx)
            .providers()
            .into_iter()
            .find(|provider| provider.name().0 == *name)
    }

    pub(crate) fn render_thread_error(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let callout = match self.thread_error.as_ref()? {
            ThreadError::Other {
                message,
                acp_error_code,
            } => {
                let protocol_version = acp_error_code
                    .as_ref()
                    .and_then(|_| self.thread.read(cx).connection().protocol_version());
                self.render_any_thread_error(message.clone(), protocol_version, window, cx)
            }
            ThreadError::Refusal => self.render_refusal_error(cx),
            ThreadError::DataRetentionConsentRequired => {
                self.render_data_retention_consent_error(cx)
            }
            ThreadError::AuthenticationRequired(error) => {
                self.render_authentication_required_error(error.clone(), cx)
            }
            ThreadError::RateLimitExceeded { provider } => self.render_error_callout(
                "已达速率限制",
                format!(
                    "{provider}'s rate limit was reached. Weft will retry automatically. \
                    You can also wait a moment and try again."
                )
                .into(),
                true,
                true,
                cx,
            ),
            ThreadError::ServerOverloaded { provider } => self.render_error_callout(
                "服务提供方不可用",
                format!(
                    "{provider}'s servers are temporarily unavailable. Weft will retry \
                    automatically. If the problem persists, check the provider's status page."
                )
                .into(),
                true,
                true,
                cx,
            ),
            ThreadError::PromptTooLarge => self.render_prompt_too_large_error(cx),
            ThreadError::NoCredentials { provider } => {
                let message = Self::provider_by_name(provider, cx)
                    .map(|provider| provider.missing_credentials_error_message())
                    .unwrap_or_else(|| format!("未为 {provider} 配置凭据。").into());
                self.render_error_callout("缺少凭据", message, false, true, cx)
            }
            ThreadError::StreamError { provider } => self.render_error_callout(
                "连接已中断",
                format!(
                    "The connection to {provider}'s API was interrupted. Weft will retry \
                    automatically. If the problem persists, check your network connection."
                )
                .into(),
                true,
                true,
                cx,
            ),
            ThreadError::AuthenticationFailed { provider } => {
                let message = Self::provider_by_name(provider, cx)
                    .map(|provider| provider.authentication_error_message())
                    .unwrap_or_else(|| format!("无法使用 {provider} 进行身份验证。").into());
                self.render_error_callout("身份验证失败", message, false, false, cx)
            }
            ThreadError::PermissionDenied { provider, message } => {
                let message: SharedString = message
                    .clone()
                    .unwrap_or_else(|| format!("{provider} 因权限不足而拒绝了请求。").into());

                self.render_error_callout("权限不足", message, false, false, cx)
            }
            ThreadError::ProviderRejection { message } => {
                self.render_error_callout("请求失败", message.clone(), true, false, cx)
            }
            ThreadError::MaxOutputTokens => self.render_error_callout(
                "已达输出上限",
                "The model stopped because it reached its maximum output length. \
                You can ask it to continue where it left off."
                    .into(),
                false,
                false,
                cx,
            ),
            ThreadError::NoModelSelected => self
                .render_model_not_available_error(cx)
                .unwrap_or_else(|| {
                    self.render_error_callout(
                        "未选择模型",
                        "从下方的模型选择器中选择一个模型以开始。".into(),
                        false,
                        false,
                        cx,
                    )
                }),
            ThreadError::ApiError { provider } => self.render_error_callout(
                "API 错误",
                format!(
                    "{provider}'s API returned an unexpected error. \
                    If the problem persists, try switching models or restarting Weft."
                )
                .into(),
                true,
                true,
                cx,
            ),
        };

        Some(div().child(callout.border_position(self.callout_border_position())))
    }

    fn render_refusal_error(&self, cx: &mut Context<'_, Self>) -> Callout {
        let model_or_agent_name = self.current_model_name(cx);
        let refusal_message = format!(
            "{} refused to respond to this prompt. \
            This can happen when a model believes the prompt violates its content policy \
            or safety guidelines, so rephrasing it can sometimes address the issue.",
            model_or_agent_name
        );

        Callout::new()
            .severity(Severity::Error)
            .title("请求被拒绝")
            .icon(IconName::XCircle)
            .description(refusal_message.clone())
            .actions_slot(self.create_copy_button(&refusal_message))
            .dismiss_action(self.dismiss_error_button(cx))
    }

    fn render_authentication_required_error(
        &self,
        error: SharedString,
        cx: &mut Context<Self>,
    ) -> Callout {
        Callout::new()
            .severity(Severity::Error)
            .title("需要认证")
            .icon(IconName::XCircle)
            .description(error.clone())
            .actions_slot(
                h_flex()
                    .gap_0p5()
                    .child(self.authenticate_button(cx))
                    .child(self.create_copy_button(error)),
            )
            .dismiss_action(self.dismiss_error_button(cx))
    }

    fn render_error_callout(
        &self,
        title: &'static str,
        message: SharedString,
        show_retry: bool,
        show_copy: bool,
        cx: &mut Context<Self>,
    ) -> Callout {
        let can_resume = show_retry && self.thread.read(cx).can_retry(cx);
        let show_actions = can_resume || show_copy;

        Callout::new()
            .severity(Severity::Error)
            .icon(IconName::XCircle)
            .title(title)
            .description(message.clone())
            .when(show_actions, |callout| {
                callout.actions_slot(
                    h_flex()
                        .gap_0p5()
                        .when(can_resume, |this| this.child(self.retry_button(cx)))
                        .when(show_copy, |this| {
                            this.child(self.create_copy_button(message.clone()))
                        }),
                )
            })
            .dismiss_action(self.dismiss_error_button(cx))
    }

    fn render_model_not_available_error(&self, cx: &mut Context<Self>) -> Option<Callout> {
        let thread = self.as_native_thread(cx)?;

        let catalog = AntigravityModelCatalog::try_global(cx)
            .filter(|catalog| catalog.is_added(cx) && catalog.is_authenticated());
        let has_authenticated_provider = catalog.is_some()
            || LanguageModelRegistry::read_global(cx).has_authenticated_provider(cx);

        let (title, description): (SharedString, SharedString) =
            match thread.read(cx).thread_model() {
                agent::ThreadModel::Ready(_) => return None,
                agent::ThreadModel::Antigravity(model) => {
                    if catalog.is_some_and(|catalog| catalog.models().iter().any(|entry| entry.value.0.as_ref() == model.as_str())) {
                        return None;
                    }
                    ("Antigravity 模型不可用".into(), "请在模型配置中登录并刷新模型，或选择其他模型。".into())
                }
                agent::ThreadModel::Unresolved(selected_model) => {
                    if let Some(provider) = LanguageModelRegistry::global(cx)
                        .read(cx)
                        .provider(&&selected_model.provider)
                    {
                        if !provider.is_authenticated(cx) {
                            (
                                format!("无法使用 {} 提供程序进行身份验证", provider.name()).into(),
                                "打开设置以配置所选提供程序".into(),
                            )
                        } else {
                            (
                                format!("未找到模型 {}", selected_model.model.0).into(),
                                "您可能需要为此提供程序重新配置身份验证".into(),
                            )
                        }
                    } else {
                        (
                            format!("未找到提供程序 {}", selected_model.provider).into(),
                            "打开设置以配置提供程序".into(),
                        )
                    }
                }
                agent::ThreadModel::Unset => {
                    if has_authenticated_provider {
                        (
                            "未选择模型".into(),
                            "选择其他模型或配置其他提供程序以开始使用".into(),
                        )
                    } else {
                        ("未选择模型".into(), "配置提供程序以开始使用".into())
                    }
                }
            };

        let callout = Callout::new()
            .severity(Severity::Error)
            .icon(IconName::XCircle)
            .title(title)
            .description(description)
            .actions_slot(
                h_flex()
                    .gap_1()
                    .child(self.open_llm_providers_settings_button(cx))
                    .when(has_authenticated_provider, |this| {
                        this.child(self.open_model_selector_button(cx))
                    }),
            )
            .dismiss_action(self.dismiss_error_button(cx));

        Some(callout)
    }

    fn open_llm_providers_settings_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        Button::new("configure-llm-provider", "配置提供商")
            .label_size(LabelSize::Small)
            .style(ButtonStyle::Filled)
            .on_click(cx.listener(|this, _, window, cx| {
                this.clear_thread_error(cx);
                window.dispatch_action(
                    Box::new(zed_actions::OpenSettingsAt {
                        path: "llm_providers".to_string(),
                        target: None,
                    }),
                    cx,
                );
            }))
    }

    fn open_model_selector_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        Button::new("open-model-selector", "选择模型")
            .label_size(LabelSize::Small)
            .style(ButtonStyle::Filled)
            .key_binding(KeyBinding::for_action(&ToggleModelSelector, cx))
            .on_click(cx.listener(|this, _, window, cx| {
                this.clear_thread_error(cx);
                window.dispatch_action(ToggleModelSelector.boxed_clone(), cx);
            }))
    }

    fn render_prompt_too_large_error(&self, cx: &mut Context<Self>) -> Callout {
        const MESSAGE: &str = "This conversation is too long for the model's context window. \
            Start a new thread or remove some attached files to continue.";

        Callout::new()
            .severity(Severity::Error)
            .icon(IconName::XCircle)
            .title("上下文过大")
            .description(MESSAGE)
            .actions_slot(
                h_flex()
                    .gap_0p5()
                    .child(self.new_thread_button(cx))
                    .child(self.create_copy_button(MESSAGE)),
            )
            .dismiss_action(self.dismiss_error_button(cx))
    }

    fn retry_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        Button::new("retry", "重试")
            .label_size(LabelSize::Small)
            .style(ButtonStyle::Filled)
            .on_click(cx.listener(|this, _, _, cx| {
                this.retry_generation(cx);
            }))
    }

    fn new_thread_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        Button::new("new_thread", "新对话线程")
            .label_size(LabelSize::Small)
            .style(ButtonStyle::Filled)
            .on_click(cx.listener(|this, _, window, cx| {
                this.clear_thread_error(cx);
                window.dispatch_action(NewThread.boxed_clone(), cx);
            }))
    }

    fn authenticate_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        Button::new("authenticate", "认证")
            .label_size(LabelSize::Small)
            .style(ButtonStyle::Filled)
            .on_click(cx.listener({
                move |this, _, window, cx| {
                    let server_view = this.server_view.clone();

                    this.clear_thread_error(cx);
                    if !this.thread.read(cx).uses_reported_activity()
                        && let Some(message) = this.in_flight_prompt(cx)
                    {
                        if !message.iter().all(acp_thread::content::can_convert_to_v1)
                            || this.message_editor.read(cx).editor().read(cx).read_only(cx)
                        {
                            this.handle_thread_error(
                                anyhow!(
                                    "此已保存的提交无法恢复到编辑器中。原始提交和草稿均已保留。"
                                ),
                                cx,
                            );
                            return;
                        }
                        if let Some(submission_id) = this.current_submission
                            && this.thread.read(cx).submission(submission_id).is_some_and(
                                |record| {
                                    matches!(
                                        record.state,
                                        SubmissionState::Completed
                                            | SubmissionState::Failed(_)
                                            | SubmissionState::Cancelled
                                    )
                                },
                            )
                        {
                            this.thread.update(cx, |thread, cx| {
                                thread.forget_submission(submission_id, cx);
                            });
                            this.current_submission = None;
                        }
                        this.message_editor.update(cx, |editor, cx| {
                            editor.set_message(message.to_vec(), window, cx);
                        });
                    }
                    let connection = this.thread.read(cx).connection().clone();
                    window.defer(cx, |window, cx| {
                        ConversationView::handle_auth_required(
                            server_view,
                            AuthRequired::new(),
                            connection,
                            None,
                            window,
                            cx,
                        );
                    })
                }
            }))
            .map(|button| {
                div()
                    .debug_selector(|| "authenticate-submission".into())
                    .child(button)
            })
    }

    fn current_model_name(&self, cx: &App) -> SharedString {
        // For native agent (Zed Agent), use the specific model name (e.g., "Claude 3.5 Sonnet")
        // For ACP agents, use the agent name (e.g., "Claude Agent", "Gemini CLI")
        // This provides better clarity about what refused the request
        if self.as_native_connection(cx).is_some() {
            self.model_selector
                .clone()
                .and_then(|selector| selector.read(cx).active_model(cx))
                .map(|model| model.name.clone())
                .unwrap_or_else(|| SharedString::from("模型"))
        } else {
            self.agent_display_name.clone()
        }
    }

    fn render_any_thread_error(
        &mut self,
        error: SharedString,
        protocol_version: Option<ProtocolVersion>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Callout {
        let can_resume = self.thread.read(cx).can_retry(cx);

        let markdown = if let Some(markdown) = &self.thread_error_markdown {
            markdown.clone()
        } else {
            let markdown = agent_error_markdown(error.clone(), protocol_version, cx);
            self.thread_error_markdown = Some(markdown.clone());
            markdown
        };

        let markdown_style =
            MarkdownStyle::themed(MarkdownFont::Agent, window, cx).with_muted_text(cx);
        let description = self
            .render_markdown(markdown, markdown_style, cx)
            .into_any_element();

        Callout::new()
            .severity(Severity::Error)
            .icon(IconName::XCircle)
            .title("发生错误")
            .description_slot(description)
            .actions_slot(
                h_flex()
                    .gap_0p5()
                    .when(can_resume, |this| {
                        this.child(
                            IconButton::new("retry", IconName::RotateCw)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text("重新生成"))
                                .on_click(cx.listener(|this, _, _window, cx| {
                                    this.retry_generation(cx);
                                })),
                        )
                    })
                    .child(self.create_copy_button(error.to_string())),
            )
            .dismiss_action(self.dismiss_error_button(cx))
    }

    fn render_markdown(
        &self,
        markdown: Entity<Markdown>,
        style: MarkdownStyle,
        cx: &App,
    ) -> MarkdownElement {
        let list_state = self.list_state.clone();
        render_agent_markdown(
            markdown,
            style,
            &self.workspace,
            &self.code_span_resolver,
            cx,
        )
        // Zooming a diagram grows/shrinks its block; pause tail-following so the
        // viewport stays put instead of snapping back to the bottom. The list
        // resumes following on its own once the content returns to the bottom.
        .on_mermaid_zoom(move |_window, _cx| {
            list_state.pause_following_tail();
        })
    }

    fn create_copy_button(&self, message: impl Into<String>) -> impl IntoElement {
        let message = message.into();

        CopyButton::new("copy-error-message", message).tooltip_label("复制错误消息")
    }

    fn dismiss_error_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        IconButton::new("dismiss", IconName::Close)
            .icon_size(IconSize::Small)
            .tooltip(Tooltip::text("关闭"))
            .on_click(cx.listener({
                move |this, _, _, cx| {
                    this.clear_thread_error(cx);
                }
            }))
    }

    fn render_resume_notice(_cx: &Context<Self>) -> AnyElement {
        let description = "此代理不支持查看历史消息。但会话将从上次中断处继续。";

        Callout::new()
            .border_position(CalloutBorderPosition::Bottom)
            .severity(Severity::Info)
            .icon(IconName::Info)
            .title("已恢复会话")
            .description(description)
            .into_any_element()
    }

    fn render_session_notices(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let notices = self.thread.read(cx).notices();
        if notices.is_empty() {
            return None;
        }

        Some(
            crate::ui::session_notice_list("session-notices")
                .debug_selector(|| "session-notices".into())
                .children(notices.iter().map(|(notice_id, notice)| {
                    let notice_id = *notice_id;
                    let thread = self.thread.clone();
                    let focus_handle = self.activation_focus_handle(cx);
                    crate::ui::SessionNotice::new(
                        ("session-notice", notice_id),
                        notice,
                        move |event, window, cx| {
                            thread.update(cx, |thread, cx| {
                                thread.dismiss_notice(notice_id, cx);
                            });
                            if event.is_keyboard() {
                                focus_handle.focus(window, cx);
                            }
                        },
                    )
                }))
                .into_any_element(),
        )
    }

    fn render_skill_loading_issues(&self, cx: &mut Context<Self>) -> Vec<Callout> {
        let border_position = self.callout_border_position();

        let description_warnings = self
            .skill_loading_issues
            .iter()
            .filter(|issue| issue.kind == SkillLoadingIssueKind::DescriptionTooLong)
            .cloned()
            .collect::<Vec<_>>();

        let long_description_warning =
            self.render_skill_description_warnings(description_warnings, cx);

        let other_warnings = self
            .skill_loading_issues
            .iter()
            .filter(|issue| issue.kind != SkillLoadingIssueKind::DescriptionTooLong)
            .enumerate()
            .map(|(index, issue)| {
                let abs_path = issue.path.clone();
                let workspace = self.workspace.clone();
                let path_label = issue.path.display().to_string();
                let target = issue.clone();

                let title = match issue.kind {
                    SkillLoadingIssueKind::LoadFailed => "技能加载失败",
                    SkillLoadingIssueKind::DescriptionTooLong => unreachable!(),
                    SkillLoadingIssueKind::CatalogBudgetExceeded => "技能已从模型目录中省略",
                };

                Callout::new()
                    .icon(IconName::Warning)
                    .severity(Severity::Warning)
                    .title(title)
                    .description(format!("{}\n{path_label}", issue.message))
                    .actions_slot(
                        Button::new(("open-skill-file", index), "打开技能")
                            .style(ButtonStyle::Outlined)
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(move |_, _, window, cx| {
                                let abs_path = abs_path.clone();
                                workspace
                                    .update(cx, |workspace, cx| {
                                        workspace
                                            .open_abs_path(
                                                abs_path,
                                                workspace::OpenOptions::default(),
                                                window,
                                                cx,
                                            )
                                            .detach_and_log_err(cx);
                                    })
                                    .ok();
                            })),
                    )
                    .dismiss_action(
                        IconButton::new(("dismiss-skill-issue", index), IconName::Close)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("关闭"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.skill_loading_issues.retain(|issue| *issue != target);
                                this.dismissed_skill_loading_issues.insert(target.clone());
                                cx.notify();
                            })),
                    )
            })
            .collect::<Vec<_>>();

        long_description_warning
            .into_iter()
            .chain(other_warnings)
            .map(|callout| callout.border_position(border_position))
            .collect()
    }

    fn render_skill_description_warnings(
        &self,
        description_warnings: Vec<SkillLoadingIssue>,
        cx: &mut Context<Self>,
    ) -> Option<Callout> {
        if description_warnings.is_empty() {
            return None;
        }

        let warning_count = description_warnings.len();
        let title = if warning_count == 1 {
            "1 个技能加载了较长的描述".to_string()
        } else {
            format!("{warning_count} 个技能加载了较长的描述")
        };

        let rows = description_warnings
            .iter()
            .enumerate()
            .map(|(index, issue)| {
                let abs_path = issue.path.clone();
                let workspace = self.workspace.clone();
                let full_path = issue.path.display().to_string();
                let file_label = skill_issue_file_label(&issue.path);

                ButtonLike::new(("skill-description-warning-file", index))
                    .full_width()
                    .child(
                        h_flex()
                            .w_full()
                            .gap_1()
                            .child(
                                Icon::new(IconName::Dash)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .child(Label::new(file_label).size(LabelSize::Small)),
                    )
                    .tooltip(move |_, cx| {
                        Tooltip::with_meta("打开技能", None, full_path.clone(), cx)
                    })
                    .on_click(cx.listener(move |_, _, window, cx| {
                        let abs_path = abs_path.clone();
                        workspace
                            .update(cx, |workspace, cx| {
                                workspace
                                    .open_abs_path(
                                        abs_path,
                                        workspace::OpenOptions::default(),
                                        window,
                                        cx,
                                    )
                                    .detach_and_log_err(cx);
                            })
                            .ok();
                    }))
                    .into_any_element()
            })
            .collect::<Vec<_>>();

        let callout = Callout::new()
            .icon(IconName::Warning)
            .severity(Severity::Warning)
            .title(title)
            .description_slot(
                v_flex()
                    .gap_1()
                    .child(
                        Label::new(format!(
                            "技能描述最多为 {MAX_SKILL_DESCRIPTION_LEN} 个字符; 更长的描述可能会消耗更多模型上下文令牌."
                        ))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    )
                    .children(rows),
            );

        let targets = description_warnings;

        Some(
            callout.dismiss_action(
                IconButton::new("dismiss-skill-description-warnings", IconName::Close)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text("关闭"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.skill_loading_issues
                            .retain(|issue| !targets.contains(issue));
                        for target in &targets {
                            this.dismissed_skill_loading_issues.insert(target.clone());
                        }
                        cx.notify();
                    })),
            ),
        )
    }

    fn render_external_source_prompt_warning(&self, cx: &mut Context<Self>) -> Callout {
        Callout::new()
            .border_position(self.callout_border_position())
            .icon(IconName::Warning)
            .severity(Severity::Warning)
            .title("发送前检查")
            .description(if self.external_source_prompt_needs_review {
                "此提示词由外部链接预填。请滚动到底部并仔细阅读后再发送。"
            } else {
                "此提示词由外部链接预填。在提交给模型之前,请仔细阅读。"
            })
            .dismiss_action(
                IconButton::new("dismiss-external-source-prompt-warning", IconName::Close)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text("关闭警告"))
                    .on_click(cx.listener({
                        move |this, _, _, cx| {
                            this.show_external_source_prompt_warning = false;
                            cx.notify();
                        }
                    })),
            )
    }

    fn render_multi_root_callout(&self, cx: &mut Context<Self>) -> Option<Callout> {
        if self.multi_root_callout_dismissed {
            return None;
        }

        if self.as_native_connection(cx).is_some() {
            return None;
        }

        if self
            .thread
            .read(cx)
            .connection()
            .supports_session_additional_directories()
        {
            return None;
        }

        let project = self.project.upgrade()?;
        let worktree_count = project.read(cx).visible_worktrees(cx).count();
        if worktree_count <= 1 {
            return None;
        }

        let work_dirs = self.thread.read(cx).work_dirs()?;
        let active_dir = work_dirs
            .ordered_paths()
            .next()
            .and_then(|p| p.file_name())
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "一个文件夹".to_string());

        Some(
            Callout::new()
                .severity(Severity::Warning)
                .icon(IconName::Warning)
                .title("此代理当前不支持多根工作区")
                .description(format!("目前默认仅在 \"{}\" 上运行。", active_dir))
                .border_position(self.callout_border_position())
                .dismiss_action(
                    IconButton::new("dismiss-multi-root-callout", IconName::Close)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text("关闭"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.multi_root_callout_dismissed = true;
                            cx.notify();
                        })),
                ),
        )
    }

    fn render_new_version_callout(&self, version: &SharedString, cx: &mut Context<Self>) -> Div {
        let server_view = self.server_view.clone();
        let has_version = !version.is_empty();
        let title = if has_version {
            "有新版本可用"
        } else {
            "代理更新可用"
        };
        let button_label = if has_version {
            format!("重新连接以使用 v{}", version)
        } else {
            "重新连接".to_string()
        };

        v_flex().w_full().justify_end().child(
            h_flex()
                .p_2()
                .pr_3()
                .w_full()
                .gap_1p5()
                .border_b_1()
                .border_color(cx.theme().colors().border)
                .bg(cx.theme().colors().element_background)
                .child(
                    h_flex()
                        .flex_1()
                        .gap_1p5()
                        .child(
                            Icon::new(IconName::Download)
                                .color(Color::Accent)
                                .size(IconSize::Small),
                        )
                        .child(Label::new(title).size(LabelSize::Small)),
                )
                .child(
                    Button::new("update-button", button_label)
                        .label_size(LabelSize::Small)
                        .style(ButtonStyle::Tinted(TintColor::Accent))
                        .on_click(move |_, window, cx| {
                            server_view
                                .update(cx, |view, cx| view.reset(window, cx))
                                .ok();
                        }),
                ),
        )
    }

    fn render_token_limit_callout(&self, cx: &mut Context<Self>) -> Option<Callout> {
        if self.token_limit_callout_dismissed || self.as_native_thread(cx).is_none() {
            return None;
        }

        let token_usage = self.thread.read(cx).token_usage()?;

        // When auto-compaction is available (the model's context window is large
        // enough), the thread is compacted automatically before it reaches the
        // limit, so there's no need to warn the user. Models with a context
        // window that's too small can't be auto-compacted, so we fall back to
        // the normal warning.
        if token_usage.max_tokens >= agent::MIN_COMPACTION_CONTEXT_WINDOW {
            return None;
        }

        let ratio = token_usage.ratio();

        let (severity, icon, title) = match ratio {
            acp_thread::TokenUsageRatio::Normal => return None,
            acp_thread::TokenUsageRatio::Warning => (
                Severity::Warning,
                IconName::Warning,
                "对话线程即将达到 Token 上限",
            ),
            acp_thread::TokenUsageRatio::Exceeded => (
                Severity::Error,
                IconName::XCircle,
                "对话线程已达到 Token 上限",
            ),
        };

        let description = "要继续,请运行 /compact 或启动新对话线程并 @提及此线程";

        Some(
            Callout::new()
                .border_position(self.callout_border_position())
                .severity(severity)
                .icon(icon)
                .title(title)
                .description(description)
                .actions_slot(
                    h_flex().gap_0p5().child(
                        Button::new("start-new-thread", "开始新对话")
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(|this, _, window, cx| {
                                let session_id = this.thread.read(cx).session_id().clone();
                                window.dispatch_action(
                                    crate::NewNativeAgentThreadFromSummary {
                                        from_session_id: session_id,
                                    }
                                    .boxed_clone(),
                                    cx,
                                );
                            })),
                    ),
                )
                .dismiss_action(self.dismiss_error_button(cx)),
        )
    }

    /// Returns the model to offer as a downgrade target when the current model
    /// requires data retention consent (e.g. Opus 4.8 for Fable).
    fn data_retention_fallback_model(&self, cx: &App) -> Option<LanguageModel> {
        let thread = self.as_native_thread(cx)?;
        let model = thread.read(cx).model()?.clone();
        let fallback_id = model.refusal_fallback_model_id()?;
        LanguageModelRegistry::read_global(cx)
            .available_models(cx)
            .find(|fallback| {
                fallback.provider_id() == model.provider_id()
                    && fallback.id().0.as_ref() == fallback_id
            })
    }

    fn render_data_retention_consent_error(&self, cx: &mut Context<Self>) -> Callout {
        let fallback_model = self.data_retention_fallback_model(cx);

        Callout::new()
            .severity(Severity::Warning)
            .icon(IconName::Warning)
            .title(format!(
                "注意:{} 无法在零数据保留模式下提供。",
                self.current_model_name(cx)
            ))
            .description("Configure a provider or switch to an available model.")
            .actions_slot(
                h_flex()
                    .gap_0p5()
                    .when_some(fallback_model, |this, fallback| {
                        this.child(
                            Button::new(
                                "switch-data-retention-fallback",
                                format!("切换到 {}", fallback.name().0),
                            )
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.switch_to_data_retention_fallback_and_resend(cx);
                            })),
                        )
                    }),
            )
            .dismiss_action(self.dismiss_error_button(cx))
    }

    fn switch_to_data_retention_fallback_and_resend(&mut self, cx: &mut Context<Self>) {
        let Some(fallback) = self.data_retention_fallback_model(cx) else {
            return;
        };
        let model_id = acp_thread::AgentModelId::new(format!(
            "{}/{}",
            fallback.provider_id().0,
            fallback.id().0
        ));
        let session_id = self.thread.read(cx).session_id().clone();
        let Some(selector) = self
            .thread
            .read(cx)
            .connection()
            .model_selector(&session_id)
        else {
            return;
        };
        let select = selector.select_model(model_id, cx);
        cx.spawn(async move |this, cx| {
            select.await?;
            this.update(cx, |this, cx| this.retry_generation(cx))?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn open_permission_dropdown(
        &mut self,
        _: &crate::OpenPermissionDropdown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let menu_handle = self.permission_dropdown_handle.clone();
        window.defer(cx, move |window, cx| {
            menu_handle.toggle(window, cx);
        });
    }

    fn toggle_fast_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(config_options_view) = self.config_options_view.clone() {
            config_options_view.update(cx, |view, cx| view.toggle_fast_mode(window, cx));
            return;
        }

        let Some(thread) = self.as_native_thread(cx).map(|thread| thread.read(cx)) else {
            return;
        };
        let Some(model) = thread.model() else { return };
        let current_speed = thread
            .speed()
            .filter(|speed| model.supports_speed(*speed))
            .unwrap_or_default();
        let new_speed = if current_speed != Speed::Standard {
            Speed::Standard
        } else if model.supports_fast_mode() {
            Speed::Fast
        } else if model.supports_ultrafast_mode {
            Speed::Ultrafast
        } else {
            return;
        };
        if new_speed == Speed::Fast
            && self.pending_fast_mode_confirmation(cx).is_some()
        {
            if let Some(selector) = self.model_selector.clone() {
                selector.update(cx, |selector, cx| selector.toggle(window, cx));
            }
            return;
        }

        self.apply_fast_mode_speed(new_speed, cx);
    }

    fn cycle_response_speed(&mut self, window: &Window, cx: &mut Context<Self>) {
        if let Some(options) = self.config_options_view.clone() {
            options.update(cx, |options, cx| {
                options.cycle_category_option(
                    acp_v2::SessionConfigOptionCategory::Speed,
                    false,
                    window,
                    cx,
                );
            });
            return;
        }
        let Some(thread) = self.as_native_thread(cx).map(|thread| thread.read(cx)) else {
            return;
        };
        let Some(model) = thread.model() else { return };
        if !model.supports_fast_mode() || !model.supports_ultrafast_mode {
            return;
        }
        match thread.speed() {
            Some(Speed::Fast) => self.apply_fast_mode_speed(Speed::Ultrafast, cx),
            Some(Speed::Ultrafast) => self.apply_fast_mode_speed(Speed::Fast, cx),
            _ => {}
        }
    }

    fn apply_fast_mode_speed(&mut self, speed: Speed, cx: &mut Context<Self>) {
        let Some(thread) = self.as_native_thread(cx) else {
            return;
        };
        let current = thread.read(cx);
        if current.speed() == Some(speed)
            || !current
                .model()
                .is_some_and(|model| model.supports_speed(speed))
        {
            return;
        }
        thread.update(cx, |thread, cx| {
            thread.set_speed(Some(speed), cx);
            thread.save_model_options(cx, move |model| model.speed = Some(speed));
        });
    }

    fn reset_thread_to_defaults(
        &mut self,
        _: &ResetThreadToDefaults,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mode_switch_blocker(cx).is_some() { return; }
        if let Some(thread) = self.as_native_thread(cx)
            && thread.read(cx).can_reset_to_defaults(cx)
        {
            if collaboration_view::enabled(self, cx) {
                self.disable_team(window, cx);
            }
            thread.update(cx, |thread, cx| thread.reset_to_defaults(cx));
            collaboration_view::refresh(self, false, cx);
        }
    }

    fn save_thread_as_defaults(
        &mut self,
        _: &SaveThreadAsDefaults,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(thread) = self.as_native_thread(cx) {
            thread.update(cx, |thread, cx| thread.save_as_defaults(cx));
        }
    }

    pub(super) fn pick_native_agent_thinking_effort(
        &mut self,
        effort: String,
        thread_only: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(thread) = self.as_native_thread(cx) else {
            return;
        };
        thread.update(cx, |thread, cx| {
            if thread_only {
                thread.mark_thread_only(cx);
            }
            thread.set_thinking_effort(Some(effort.clone()), cx);
            thread.save_model_options(cx, move |model| model.effort = Some(effort.clone()));
        });
    }

    fn cycle_native_agent_thinking_effort(&mut self, cx: &mut Context<Self>) {
        let Some(thread) = self.as_native_thread(cx) else {
            return;
        };

        let Some(model_id) = thread.read(cx).selected_model_id() else { return };
        let Some((effort_levels, current_effort)) = self.model_effort(&model_id, None, cx) else { return };
        if effort_levels.is_empty() { return; }
        let current_index = current_effort.and_then(|current| {
            effort_levels.iter().position(|level| level.value.as_ref() == current.as_str())
        });
        let next_index = match current_index {
            Some(index) => (index + 1) % effort_levels.len(),
            None => 0,
        };
        self.set_native_thinking_effort(effort_levels[next_index].value.clone(), cx);
    }

    fn set_native_thinking_effort(&mut self, effort: SharedString, cx: &mut Context<Self>) {
        let Some(thread) = self.as_native_thread(cx) else {
            return;
        };
        thread.update(cx, |thread, cx| {
            thread.set_thinking_effort(Some(effort.to_string()), cx);
            thread.save_model_options(cx, move |model| model.effort = Some(effort.to_string()));
        });
    }

    fn set_native_context_window(&mut self, context_window: Option<u64>, cx: &mut Context<Self>) {
        let Some(thread) = self.as_native_thread(cx) else {
            return;
        };
        thread.update(cx, |thread, cx| {
            thread.set_context_window(context_window, cx);
            thread.save_model_options(cx, move |model| model.context_window = context_window);
        });
    }
}

enum ModelOptionChange {
    Effort(SharedString),
    Speed(Speed),
    ContextWindow(Option<u64>),
}

struct ResolvedModelOptions {
    /// Antigravity models are managed by ACP rather than the language model registry.
    model: Option<LanguageModel>,
    levels: Vec<LanguageModelEffortLevel>,
    effort: Option<String>,
    speed: Option<Speed>,
    /// `None` means the model's full context window.
    context_window: Option<u64>,
}

fn model_option_row(
    id: impl Into<ElementId>,
    label: SharedString,
    is_selected: bool,
    tab_index: isize,
    on_select: impl Fn(&(), &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let on_select = Rc::new(on_select);
    div()
        .on_mouse_down(gpui::MouseButton::Left, {
            let on_select = on_select.clone();
            move |_, window, cx| {
                cx.stop_propagation();
                on_select(&(), window, cx);
            }
        })
        .child(
            ButtonLike::new(id)
                .full_width()
                .height(rems_from_px(30_f32).into())
                .tab_index(tab_index)
                .aria_label(label.clone())
                .toggle_state(is_selected)
                .cursor_style(gpui::CursorStyle::Arrow)
                .on_click(move |event, window, cx| {
                    if !matches!(event, gpui::ClickEvent::Mouse(_)) {
                        on_select(&(), window, cx);
                    }
                })
                .child(
                    h_flex()
                        .w_full()
                        .justify_between()
                        .child(
                            Label::new(label)
                                .size(LabelSize::Custom(rems_from_px(15.4_f32)))
                                .color(Color::Muted),
                        )
                        .when(is_selected, |this| {
                            this.child(
                                Icon::new(IconName::Check)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                        }),
                ),
        )
}

/// Draws with the list, so scrolls that redraw only the list still move the pinned prompt and
/// the edit backdrop.
struct StickyUserMessageDecoration<D> {
    scrollbar: D,
    thread_view: WeakEntity<ThreadView>,
}

impl<D: gpui::ListDecoration> gpui::ListDecoration for StickyUserMessageDecoration<D> {
    fn compute(
        &self,
        bounds: gpui::Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let (backdrop, sticky) = self.thread_view.upgrade().map_or((None, None), |view| {
            view.update(cx, |this, cx| {
                (
                    this.render_editing_backdrop(cx),
                    this.render_sticky_user_message(window, cx),
                )
            })
        });
        div()
            .size_full()
            .children(backdrop)
            // A pushed-out pinned prompt must not paint over what sits above the list.
            .children(
                sticky.map(|sticky| div().absolute().inset_0().overflow_hidden().child(sticky)),
            )
            .child(self.scrollbar.compute(bounds, window, cx))
            .into_any_element()
    }
}

impl Render for ThreadView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Prompts that fit on screen, or come to fit after a resize, never emit
        // a scroll event, so check again once this frame has laid out the
        // message editor.
        if self.external_source_prompt_needs_review {
            cx.on_next_frame(window, |this, _window, cx| {
                this.update_external_source_prompt_review(cx);
            });
        }

        let has_messages = self.has_visible_conversation(cx);
        let list_state = self.list_state.clone();

        let conversation = v_flex()
            .when(self.resumed_without_history, |this| {
                this.child(Self::render_resume_notice(cx))
            })
            .map(|this| {
                if has_messages {
                    // The scrollbar draws with the list, so scrolling redraws only the list.
                    this.flex_1()
                        .size_full()
                        .child(
                            self.render_entries(window, cx).with_decoration(
                                StickyUserMessageDecoration {
                                    scrollbar: ui::Scrollbars::new(ui::ScrollAxes::Vertical)
                                        .tracked_scroll_handle(list_state.rows())
                                        .thumb_length_scale(2.)
                                        .thumb_hit_slop(px(8.))
                                        .list_decoration(window, cx),
                                    thread_view: cx.entity().downgrade(),
                                },
                            ),
                        )
                        .into_any()
                } else {
                    this.into_any()
                }
            });

        if self.transcript_only(cx) {
            return v_flex()
                .track_focus(&self.focus_handle)
                .flex_1()
                .min_h_0()
                .min_w_0()
                .when(has_messages, |view| view.child(conversation))
                .when(!has_messages, |view| {
                    view.items_center().justify_center().child(
                        Label::new("等待成员开始工作…").size(LabelSize::Small).color(Color::Muted),
                    )
                })
                .into_any_element();
        }

        let activity_bar = self.render_activity_bar(window, cx);

        v_flex()
            .key_context(if self.can_build_pending_plan(window, cx) {
                "AcpThread plan_pending"
            } else {
                "AcpThread"
            })
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::build_pending_plan))
            .when(collaboration_view::can_open_history(self, cx), |view| {
                view.on_action(cx.listener(|this, _: &crate::OpenCollaborationHistory, window, cx| {
                    if let Err(error) = collaboration_view::open_history(this, window, cx) {
                        this.handle_thread_error(error, cx);
                    }
                }))
            })
            .when(!collaboration_view::analyzing(self, cx) && self.team_capabilities.ready() && self.validate_team_session(cx).is_ok(), |view| {
                view.on_action(cx.listener(|this, _: &crate::ShareCollaborationContext, window, cx| {
                    if let Err(error) = collaboration_view::open_share(this, window, cx) {
                        this.handle_thread_error(error, cx);
                    }
                }))
            })
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| {
                if this.team_panel.is_deployed() || this.team_project_menu.is_deployed() {
                    this.close_team_panel(cx);
                    this.message_editor.focus_handle(cx).focus(window, cx);
                } else if this.parent_session_id.is_none() {
                    this.cancel_generation(cx);
                }
            }))
            .on_action(cx.listener(
                |this, _: &super::thread_search_bar::DismissThreadSearch, window, cx| {
                    this.close_thread_search(window, cx);
                },
            ))
            // Esc can arrive as `editor::Cancel` from the query editor.
            .on_action(
                cx.listener(|this, _: &editor::actions::Cancel, window, cx| {
                    if !this.close_thread_search(window, cx) {
                        cx.propagate();
                    }
                }),
            )
            .on_action(cx.listener(
                |this, action: &super::thread_search_bar::SelectNextThreadMatch, window, cx| {
                    if !this.thread_search_visible {
                        cx.propagate();
                        return;
                    }
                    if let Some(bar) = this.thread_search_bar.clone() {
                        bar.update(cx, |bar, cx| bar.select_next_match(action, window, cx));
                    }
                },
            ))
            .on_action(cx.listener(
                |this, action: &super::thread_search_bar::SelectPreviousThreadMatch, window, cx| {
                    if !this.thread_search_visible {
                        cx.propagate();
                        return;
                    }
                    if let Some(bar) = this.thread_search_bar.clone() {
                        bar.update(cx, |bar, cx| bar.select_prev_match(action, window, cx));
                    }
                },
            ))
            .on_action(
                cx.listener(|this, _: &search::ToggleCaseSensitive, window, cx| {
                    if !this.thread_search_visible {
                        cx.propagate();
                        return;
                    }
                    if let Some(bar) = this.thread_search_bar.clone() {
                        bar.update(cx, |bar, cx| {
                            bar.toggle_case_sensitive(&search::ToggleCaseSensitive, window, cx)
                        });
                    }
                }),
            )
            .on_action(
                cx.listener(|this, _: &search::ToggleWholeWord, window, cx| {
                    if !this.thread_search_visible {
                        cx.propagate();
                        return;
                    }
                    if let Some(bar) = this.thread_search_bar.clone() {
                        bar.update(cx, |bar, cx| {
                            bar.toggle_whole_word(&search::ToggleWholeWord, window, cx)
                        });
                    }
                }),
            )
            .on_action(cx.listener(|this, _: &search::ToggleRegex, window, cx| {
                if !this.thread_search_visible {
                    cx.propagate();
                    return;
                }
                if let Some(bar) = this.thread_search_bar.clone() {
                    bar.update(cx, |bar, cx| {
                        bar.toggle_regex(&search::ToggleRegex, window, cx)
                    });
                }
            }))
            .on_action(
                cx.listener(|this, action: &search::FocusSearch, window, cx| {
                    if !this.thread_search_visible {
                        cx.propagate();
                        return;
                    }
                    if let Some(bar) = this.thread_search_bar.clone() {
                        bar.update(cx, |bar, cx| bar.focus_search(action, window, cx));
                    }
                }),
            )
            .on_action(cx.listener(Self::keep_all))
            .on_action(cx.listener(Self::reject_all))
            .on_action(cx.listener(Self::undo_last_reject))
            .on_action(cx.listener(Self::allow_always))
            .on_action(cx.listener(Self::allow_once))
            .on_action(cx.listener(Self::reject_once))
            .on_action(cx.listener(Self::handle_authorize_tool_call))
            .on_action(cx.listener(Self::handle_select_permission_granularity))
            .on_action(cx.listener(Self::handle_toggle_command_pattern))
            .on_action(cx.listener(Self::open_permission_dropdown))
            .on_action(cx.listener(Self::scroll_output_page_up))
            .on_action(cx.listener(Self::scroll_output_page_down))
            .on_action(cx.listener(Self::scroll_output_line_up))
            .on_action(cx.listener(Self::scroll_output_line_down))
            .on_action(cx.listener(Self::scroll_output_to_top))
            .on_action(cx.listener(Self::scroll_output_to_bottom))
            .on_action(cx.listener(Self::scroll_output_to_previous_message))
            .on_action(cx.listener(Self::scroll_output_to_next_message))
            .on_action(cx.listener(Self::toggle_search))
            .on_action(cx.listener(|this, _: &ToggleFastMode, window, cx| {
                this.toggle_fast_mode(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CycleResponseSpeed, window, cx| {
                this.cycle_response_speed(window, cx);
            }))
            .on_action(cx.listener(Self::reset_thread_to_defaults))
            .on_action(cx.listener(Self::save_thread_as_defaults))
            .on_action(cx.listener(|this, _: &CycleThinkingEffort, window, cx| {
                if this.thread.read(cx).status() != ThreadStatus::Idle {
                    return;
                }
                if let Some(config_options_view) = this.config_options_view.clone() {
                    let handled = config_options_view.update(cx, |view, cx| {
                        view.cycle_category_option(
                            acp_v2::SessionConfigOptionCategory::ThoughtLevel,
                            false,
                            window,
                            cx,
                        )
                    });
                    if handled {
                        return;
                    }
                }
                this.cycle_native_agent_thinking_effort(cx);
            }))
            .on_action(
                cx.listener(|this, _: &ToggleThinkingEffortMenu, window, cx| {
                    if this.thread.read(cx).status() != ThreadStatus::Idle {
                        return;
                    }
                    if let Some(config_options_view) = this.config_options_view.clone() {
                        let handled = config_options_view.update(cx, |view, cx| {
                            view.toggle_category_picker(
                                acp_v2::SessionConfigOptionCategory::ThoughtLevel,
                                window,
                                cx,
                            )
                        });
                        if handled {
                            return;
                        }
                    }
                    if let Some(selector) = this.model_selector.clone() {
                        selector.update(cx, |selector, cx| selector.toggle(window, cx));
                    }
                }),
            )
            .on_action(cx.listener(|this, _: &SendNextQueuedMessage, window, cx| {
                if let Some(id) = this.message_queue.first_id() {
                    this.send_queued_message_now(id, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &RemoveFirstQueuedMessage, _, cx| {
                if let Some(id) = this.message_queue.first_id() {
                    this.remove_from_queue(id, cx);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &EditFirstQueuedMessage, window, cx| {
                if let Some(id) = this.message_queue.first_id() {
                    this.move_queued_message_to_main_editor(id, None, None, window, cx);
                }
            }))
            .on_action(
                cx.listener(|this, _: &ToggleSteerFirstQueuedMessage, _, cx| {
                    if this.as_native_thread(cx).is_none() {
                        return;
                    }
                    if let Some(id) = this.message_queue.first_id() {
                        this.toggle_queue_entry_steer(id, cx);
                    }
                }),
            )
            .on_action(cx.listener(|this, _: &ClearMessageQueue, _, cx| {
                this.clear_queue(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleProfileSelector, window, cx| {
                if this.mode_switch_blocker(cx).is_some() {
                    return;
                }
                if let Some(config_options_view) = this.config_options_view.clone() {
                    let handled = config_options_view.update(cx, |view, cx| {
                        view.toggle_category_picker(
                            acp_v2::SessionConfigOptionCategory::Mode,
                            window,
                            cx,
                        )
                    });
                    if handled {
                        return;
                    }
                }

                if let Some(profile_selector) = this.profile_selector.clone() {
                    profile_selector.read(cx).menu_handle().toggle(window, cx);
                } else if let Some(mode_selector) = this.mode_selector.clone() {
                    mode_selector.read(cx).menu_handle().toggle(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CycleModeSelector, window, cx| {
                if this.thread.read(cx).status() != ThreadStatus::Idle
                    || this.mode_switch_blocker(cx).is_some()
                {
                    return;
                }
                if collaboration_view::enabled(this, cx) {
                    this.disable_team(window, cx);
                    return;
                }
                if let Some(config_options_view) = this.config_options_view.clone() {
                    let handled = config_options_view.update(cx, |view, cx| {
                        view.cycle_category_option(
                            acp_v2::SessionConfigOptionCategory::Mode,
                            false,
                            window,
                            cx,
                        )
                    });
                    if handled {
                        return;
                    }
                }

                if let Some(profile_selector) = this.profile_selector.clone() {
                    profile_selector.update(cx, |profile_selector, cx| {
                        profile_selector.cycle_profile(cx);
                    });
                    collaboration_view::refresh(this, false, cx);
                } else if let Some(mode_selector) = this.mode_selector.clone() {
                    mode_selector.update(cx, |mode_selector, cx| {
                        mode_selector.cycle_mode(window, cx);
                    });
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleModelSelector, window, cx| {
                if this.thread.read(cx).status() != ThreadStatus::Idle {
                    return;
                }
                if let Some(config_options_view) = this.config_options_view.clone() {
                    let handled = config_options_view.update(cx, |view, cx| {
                        view.toggle_category_picker(
                            acp_v2::SessionConfigOptionCategory::Model,
                            window,
                            cx,
                        )
                    });
                    if handled {
                        return;
                    }
                }

                if let Some(model_selector) = this.model_selector.clone() {
                    model_selector
                        .update(cx, |model_selector, cx| model_selector.toggle(window, cx));
                }
            }))
            .on_action(cx.listener(|this, _: &CycleFavoriteModels, window, cx| {
                if this.thread.read(cx).status() != ThreadStatus::Idle {
                    return;
                }
                if let Some(config_options_view) = this.config_options_view.clone() {
                    let handled = config_options_view.update(cx, |view, cx| {
                        view.cycle_category_option(
                            acp_v2::SessionConfigOptionCategory::Model,
                            true,
                            window,
                            cx,
                        )
                    });
                    if handled {
                        return;
                    }
                }

                if let Some(model_selector) = this.model_selector.clone() {
                    model_selector.update(cx, |model_selector, cx| {
                        model_selector.cycle_favorite_models(window, cx);
                    });
                }
            }))
            .size_full()
            .children(self.render_subagent_titlebar(cx))
            .when_some(
                self.thread_search_visible
                    .then(|| self.thread_search_bar.clone())
                    .flatten(),
                |this, bar| this.child(bar),
            )
            .child(conversation)
            .children(self.render_multi_root_callout(cx))
            .children(activity_bar)
            .when_some(
                self.render_recoverable_submissions(cx),
                |this, submissions| this.child(submissions),
            )
            .when_some(self.render_session_notices(cx), |this, notices| {
                this.child(notices)
            })
            .when(self.show_external_source_prompt_warning, |this| {
                this.child(self.render_external_source_prompt_warning(cx))
            })
            .children(self.render_skill_loading_issues(cx))
            .children(self.render_thread_retry_status_callout(cx))
            .children(self.render_thread_error(window, cx))
            .when_some(
                match has_messages {
                    true => None,
                    false => self.new_server_version_available.clone(),
                },
                |this, version| this.child(self.render_new_version_callout(&version, cx)),
            )
            .children(self.render_token_limit_callout(cx))
            .when(!self.is_subagent(), |this| {
                this.children(self.render_request_elicitations(cx))
            })
            .children(self.render_docked_elicitation(cx))
            .child(self.render_message_editor(window, cx))
            .into_any_element()
    }
}

fn is_end_of_editor_visible(editor: &mut Editor, cx: &mut Context<Editor>) -> bool {
    // Unset until the editor has been laid out, in which case nothing has been
    // seen yet.
    let Some(visible_line_count) = editor.visible_line_count() else {
        return false;
    };

    let scroll_top = editor.scroll_position(cx).y;
    let last_row = f64::from(editor.max_point(cx).row().0);

    // The bottom of the last row is fully on screen once the scroll position
    // reaches `last_row + 1 - visible_line_count`, the same maximum
    // `ScrollManager` clamps to when scrolling past the last line is off.
    // The tolerance absorbs floating point error from storing the position as
    // an anchor row plus an offset.
    const SCROLL_POSITION_TOLERANCE: f64 = 0.01;
    scroll_top + visible_line_count >= last_row + 1.0 - SCROLL_POSITION_TOLERANCE
}

pub(crate) fn open_link(
    url: SharedString,
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(workspace) = workspace.upgrade() else {
        return;
    };

    let path_style = workspace.read(cx).path_style(cx);
    let path_url = url
        .strip_prefix('`')
        .and_then(|path| path.strip_suffix('`'))
        .unwrap_or(&url);
    if let Some((path, fragment)) = file_link_parts(path_url, path_style) {
        if !path.is_empty() {
            let fragment_point = fragment
                .and_then(source_position_from_fragment)
                .map(|(row, column)| Point::new(row, column));
            let candidates = file_link_candidates(path, fragment_point, path_style);
            let project = workspace.read(cx).project().downgrade();
            let Ok((roots, root_names)) = project.read_with(cx, |project, cx| {
                project
                    .visible_worktrees(cx)
                    .filter_map(|worktree| {
                        let worktree = worktree.read(cx);
                        (!worktree.is_single_file())
                            .then(|| (worktree.abs_path(), worktree.root_name().to_owned()))
                    })
                    .unzip::<_, _, Vec<_>, Vec<_>>()
            }) else {
                return;
            };
            let workspace = workspace.downgrade();
            window
                .spawn(cx, async move |cx| {
                    let mut target = None;
                    let mut failures = Vec::new();
                    'resolve: for (path, point) in candidates {
                        let Ok(project_path) = project.read_with(cx, |project, cx| {
                            project_path_for_file_link(project, &path, cx)
                        }) else {
                            return Ok(());
                        };
                        if let Some(project_path) = project_path {
                            target = Some((
                                ResolvedPath::ProjectPath {
                                    project_path,
                                    is_dir: false,
                                },
                                point,
                            ));
                            break;
                        }
                        let paths = if path_style.has_root(&path) || path.starts_with("~") {
                            vec![path]
                        } else {
                            roots
                                .iter()
                                .zip(&root_names)
                                .flat_map(|(root, root_name)| {
                                    [
                                        path.strip_prefix(root_name.as_std_path()).ok(),
                                        Some(path.as_path()),
                                    ]
                                    .into_iter()
                                    .flatten()
                                    .filter_map(move |path| {
                                        (!path_style.has_root(path))
                                            .then(|| path_style.join(root, path))
                                    })
                                })
                                .collect::<Vec<_>>()
                        };
                        for path in paths {
                            let Some(path_string) = path.to_str() else {
                                failures.push(format!("{path:?}: 路径不是有效的 UTF-8"));
                                continue;
                            };
                            let Ok(task) = project.update(cx, |project, cx| {
                                project.resolve_abs_file_link(path_string, cx)
                            }) else {
                                return Ok(());
                            };
                            let resolved_path = match task.await {
                                Ok(Some(path)) => path,
                                Ok(None) => {
                                    failures.push(format!("{path:?}: 没有匹配的文件"));
                                    continue;
                                }
                                Err(error) => {
                                    failures.push(format!("{path:?}: {error:#}"));
                                    continue;
                                }
                            };
                            target = Some((resolved_path, point));
                            break 'resolve;
                        }
                    }
                    let Some((target, point)) = target else {
                        let details = if failures.is_empty() {
                            "没有候选文件路径".to_string()
                        } else {
                            failures.join("; ")
                        };
                        log::warn!(
                            "无法根据项目根目录 {roots:?} 解析代理文件链接 {url:?}: {details}"
                        );
                        return anyhow::Ok(());
                    };
                    open_resolved_file_link(&workspace, target, point, cx).await
                })
                .detach_and_log_err(cx);
            return;
        }
    }

    if let Some(mention) = MentionUri::parse_hyperlink(&url, path_style).log_err() {
        // Percent escapes in bare paths are ambiguous: prefer the decoded
        // interpretation, falling back to the literal one (e.g. a file
        // actually named `a%20b.rs`) only when the decoded path doesn't
        // resolve in the project but the literal one does.
        let resolves_in_project = |mention: &MentionUri, cx: &App| {
            mention.abs_path().is_some_and(|abs_path| {
                let project = workspace.read(cx).project().read(cx);
                project
                    .find_project_path(abs_path, cx)
                    .is_some_and(|path| project.entry_for_path(&path, cx).is_some())
            })
        };
        let mention = match MentionUri::parse_hyperlink_literal(&url, path_style) {
            Some(literal)
                if !resolves_in_project(&mention, cx) && resolves_in_project(&literal, cx) =>
            {
                literal
            }
            _ => mention,
        };
        workspace.update(cx, |workspace, cx| match mention {
            MentionUri::File { abs_path } => {
                open_abs_path_at_point(workspace, abs_path, None, window, cx);
            }
            MentionUri::PastedImage { .. } => {}
            MentionUri::Directory { abs_path } => {
                let project = workspace.project();
                let Some(entry_id) = project.update(cx, |project, cx| {
                    let path = project.find_project_path(abs_path, cx)?;
                    project.entry_for_path(&path, cx).map(|entry| entry.id)
                }) else {
                    return;
                };

                project.update(cx, |_, cx| {
                    cx.emit(project::Event::RevealInProjectPanel(entry_id));
                });
            }
            MentionUri::Symbol {
                abs_path: path,
                line_range,
                ..
            } => {
                open_abs_path_at_point(
                    workspace,
                    path,
                    Some(Point::new(*line_range.start(), 0)),
                    window,
                    cx,
                );
            }
            MentionUri::Selection {
                abs_path: Some(path),
                line_range,
                column,
            } => {
                open_abs_path_at_point(
                    workspace,
                    path,
                    Some(Point::new(*line_range.start(), column.unwrap_or(0))),
                    window,
                    cx,
                );
            }
            MentionUri::Selection { abs_path: None, .. } => {}
            MentionUri::Thread { id, name } => {
                if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                    panel.update(cx, |panel, cx| {
                        panel.open_thread(id, None, Some(name.into()), window, cx)
                    });
                }
            }
            MentionUri::Fetch { url } => {
                cx.open_url(url.as_str());
            }
            MentionUri::Diagnostics { .. } => {}
            MentionUri::TerminalSelection { .. } => {}
            MentionUri::GitDiff { .. } => {}
            MentionUri::MergeConflict { .. } => {}
            MentionUri::Plan { .. } => {}
            MentionUri::Rule { name, .. } => {
                crate::ui::open_migrated_rule(workspace, &name, window, cx);
            }
            MentionUri::Skill {
                skill_file_path, ..
            } => {
                workspace
                    .open_abs_path(
                        skill_file_path,
                        workspace::OpenOptions {
                            focus: Some(true),
                            ..Default::default()
                        },
                        window,
                        cx,
                    )
                    .detach_and_log_err(cx);
            }
        })
    } else {
        workspace.update(cx, |workspace, cx| {
            workspace.open_url_or_file(&url, None, window, cx);
        });
    }
}

/// The first markdown heading, used as the collapsed summary of a markdown plan.
/// [`markdown_plan_heading`] of streamed Markdown source, copying only the line that spans its
/// chunks and what follows instead of joining the whole source.
fn markdown_plan_heading_in_chunks([head, tail]: [&str; 2]) -> Option<String> {
    if tail.is_empty() {
        return markdown_plan_heading(head).map(str::to_owned);
    }
    let complete_len = head.rfind('\n').map_or(0, |index| index + 1);
    if let Some(heading) = markdown_plan_heading(&head[..complete_len]) {
        return Some(heading.to_owned());
    }
    let rest = [&head[complete_len..], tail].concat();
    markdown_plan_heading(&rest).map(str::to_owned)
}

fn markdown_plan_heading(source: &str) -> Option<&str> {
    source.lines().find_map(|line| {
        let line = line.trim_start();
        let heading = line.trim_start_matches('#');
        let level = line.len() - heading.len();
        let heading = heading.trim();
        ((1..=6).contains(&level)
            && line[level..].starts_with(char::is_whitespace)
            && !heading.is_empty())
        .then_some(heading)
    })
}

fn file_link_parts(input: &str, path_style: PathStyle) -> Option<(&str, Option<&str>)> {
    let (path, fragment) = input
        .split_once('#')
        .map_or((input, None), |(path, fragment)| (path, Some(fragment)));
    if !path_style.has_root(Path::new(path))
        && let Ok(url) = Url::parse(input)
        && (!url.scheme().contains('.')
            || url.path().trim_matches(':').is_empty()
            || !PathWithPosition::parse_str(path)
                .path
                .to_str()
                .is_some_and(|name| name.eq_ignore_ascii_case(url.scheme())))
    {
        return None;
    }
    Some((path, fragment))
}

fn file_link_candidates(
    path: &str,
    fragment_point: Option<Point>,
    path_style: PathStyle,
) -> Vec<(PathBuf, Option<Point>)> {
    if path_style.is_windows() && path_style.has_root(Path::new(path)) {
        return [
            MentionUri::parse_hyperlink(path, path_style).ok(),
            MentionUri::parse_hyperlink_literal(path, path_style),
        ]
        .into_iter()
        .flatten()
        .filter_map(|mention| match mention {
            MentionUri::File { abs_path } => Some((abs_path, fragment_point)),
            MentionUri::Selection {
                abs_path: Some(abs_path),
                line_range,
                column,
            } => Some((
                abs_path,
                Some(
                    fragment_point.unwrap_or(Point::new(*line_range.start(), column.unwrap_or(0))),
                ),
            )),
            _ => None,
        })
        .collect();
    }
    let decoded_path = decode_path_escapes(path);
    let mut candidates = Vec::new();
    for path in std::iter::once(decoded_path.as_ref()).chain((decoded_path != path).then_some(path))
    {
        let path = if path_style.is_windows() {
            PathBuf::from(path.replace('\\', "/"))
        } else {
            PathBuf::from(path)
        };
        candidates.push((path.clone(), fragment_point));
        let position = PathWithPosition::parse_str(&path.to_string_lossy());
        if let Some(row) = position.row.and_then(|row| row.checked_sub(1)) {
            candidates.push((
                position.path,
                Some(fragment_point.unwrap_or(Point::new(
                    row,
                    position.column.unwrap_or(1).saturating_sub(1),
                ))),
            ));
        }
    }
    candidates
}


/// Returns the name of the leading built-in (native-category) slash command —
/// e.g. `compact` for `/compact` or `/compact summarize the API work` — whether
/// or not the user typed any trailing text after it. Built-in commands ignore
/// trailing arguments, so the caller sends the bare command and queues any
/// remainder rather than discarding it. Commands from MCP servers and ACP
/// agents are excluded: their trailing text is a real argument the agent
/// consumes.
///
/// Native commands run a turn that produces its own thread entry, so the typed
/// command is never echoed as a user message (see `send_command_queueing_remainder`).
fn leading_native_command(
    text: &str,
    available_commands: &[acp_v2::AvailableCommand],
) -> Option<String> {
    let rest = text.trim_start().strip_prefix('/')?;
    let name_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let name = &rest[..name_end];
    let is_native = available_commands.iter().any(|command| {
        command.name() == name
            && acp_thread::command_category_from_meta(command.meta())
                == Some(acp_thread::CommandCategory::Native)
    });
    is_native.then(|| name.to_string())
}

/// Removes a leading `/command_name` token from `text`, returning the trimmed
/// remainder. Falls back to the trimmed input if the prefix isn't present.
fn strip_leading_command(text: &str, command_name: &str) -> String {
    let trimmed = text.trim_start();
    trimmed
        .strip_prefix('/')
        .and_then(|rest| rest.strip_prefix(command_name))
        .map(|rest| rest.trim_start().to_string())
        .unwrap_or_else(|| trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use acp_thread::MessageContent;
    use gpui::UpdateGlobal;
    use language::LanguageRegistry;
    use project::{FakeFs, Project};
    use serde_json::json;
    use settings::{SettingsStore, SplicingVec};
    use std::{
        path::Path,
        sync::{Arc, Once},
    };
    use util::path;
    use util::paths::PathStyle;
    use workspace::MultiWorkspace;

    #[gpui::test]
    async fn test_subagent_batch_permission_targets(cx: &mut gpui::TestAppContext) {
        use crate::conversation_view::tests::{create_test_acp_thread, init_test};
        use std::rc::Rc;

        init_test(cx);
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let thread = cx.update(|cx| {
            create_test_acp_thread(
                None,
                "parent",
                Rc::new(acp_thread::StubAgentConnection::new()),
                project,
                cx,
            )
        });
        thread.update(cx, |thread, cx| {
            let items = json!([
                {"label":"加载", "session_info":{"session_id":"one", "message_start_index":0}},
                {"label":"创建失败", "error":"未创建"},
                {"label":"恢复", "session_info":{"session_id":"two", "message_start_index":0}}
            ]);
            let update = acp_v2::ToolCallUpdate::new("batch")
                .title("批量委派")
                .status(acp_v2::ToolCallStatus::InProgress)
                .meta(acp_v2::Meta::from_iter([(
                    acp_thread::SUBAGENT_BATCH_META_KEY.into(),
                    items,
                )]));
            thread.upsert_wire_tool_call(update, cx).expect("batch");
            let first = acp_v2::SessionId::new("one");
            let second = acp_v2::SessionId::new("two");
            let targets = ThreadView::collect_subagent_items_for_sessions(
                thread.entries(),
                &[second.clone(), first.clone()],
                cx,
            );
            assert_eq!(targets, vec![
                ("恢复".into(), 0, Some(second)),
                ("加载".into(), 0, Some(first)),
            ]);
        });
    }

    #[test]
    fn composer_send_action_keeps_activity_distinct_from_submission() {
        use ComposerSendAction::{Empty, Pending, Protected, Queue, Send, Stop};
        use ThreadStatus::{Generating, Idle, Unconfirmed};

        for (status, empty, protected, pending, expected) in [
            (Idle, true, false, false, Empty),
            (Idle, false, false, false, Send),
            (Generating, false, false, false, Queue),
            (Generating, true, false, false, Stop),
            (Unconfirmed, true, false, false, Stop),
            (Unconfirmed, false, false, false, Send),
            (Generating, false, true, false, Protected),
            (Idle, false, false, true, Pending),
        ] {
            assert_eq!(
                ComposerSendAction::for_input(status, empty, protected, pending),
                expected
            );
        }
    }

    #[test]
    fn test_terminal_output_preview_matches_full_text_while_streaming() {
        let long_output = "日本語 output line\n".repeat(400);
        let texts = [
            "plain output\nsecond line   \n\n".to_string(),
            "Running:\n```\nfirst\nsecond é🦀\n```\nExit code 0".to_string(),
            "```\n```\n```\n\n```\n```".to_string(),
            "no fences \n\n \t\n  \n ".to_string(),
            format!("Running:\n```\n{long_output}  \n```\nExit code 1\n```\nmore\n```"),
            format!("{long_output}\t \n"),
        ];
        for (text_index, text) in texts.iter().enumerate() {
            let boundaries = (0..=text.len())
                .filter(|index| text.is_char_boundary(*index))
                .collect::<Vec<_>>();
            for step in [1, 7, 513] {
                if step == 1 && text.len() > 1000 {
                    continue;
                }
                for fold_every in [1, 2, 5] {
                    let mut preview = TerminalOutputPreview::default();
                    let mut base_len = 0;
                    let mut previous_end = 0;
                    let ends = boundaries.iter().copied().step_by(step).chain([text.len()]);
                    for (update_index, end) in ends.enumerate() {
                        // The Markdown joins appended text into its base when a parse completes.
                        if update_index % fold_every == 0 {
                            base_len = previous_end;
                        }
                        preview.update([&text[..base_len], &text[base_len..end]], (0, end));
                        assert_eq!(
                            preview.preview,
                            terminal_output_preview(terminal_output_text(&text[..end])),
                            "text {text_index} streamed to {end} by {step}, folding every {fold_every}"
                        );
                        previous_end = end;
                    }

                    // A replaced source is searched from the start again.
                    let replacement = &texts[(text_index + 1) % texts.len()];
                    preview.update([replacement.as_str(), ""], (1, replacement.len()));
                    assert_eq!(
                        preview.preview,
                        terminal_output_preview(terminal_output_text(replacement)),
                        "text {text_index} replaced"
                    );
                }
            }
        }
    }

    #[test]
    fn test_markdown_plan_heading_in_chunks_matches_joined_text() {
        for text in [
            "intro\n# Plan é\nbody",
            "no heading\nat all",
            "## Split heading\r\nrest",
            "#\n##  \n### Real",
            "",
        ] {
            for split in (0..=text.len()).filter(|index| text.is_char_boundary(*index)) {
                assert_eq!(
                    markdown_plan_heading_in_chunks([&text[..split], &text[split..]]),
                    markdown_plan_heading(text).map(str::to_owned),
                    "{text:?} split at {split}"
                );
            }
        }
    }

    #[test]
    fn test_collapse_edge_remains_continuous_when_height_changes() {
        let state = CollapseState {
            is_open: true,
            animating: true,
            height: px(200.),
            edge: px(100.),
            progress: 0.5,
            from: 0.,
            started_at: Some(Instant::now()),
        };
        assert_eq!(state.edge_at(0.5, px(400.)), px(100.));
        assert_eq!(state.edge_at(0.75, px(400.)), px(250.));
        assert_eq!(state.edge_at(0.75, px(180.)), px(140.));
        assert_eq!(state.edge_at(0.75, px(200.)), px(150.));
        assert_eq!(state.edge_at(1., px(400.)), px(400.));

        let closing = CollapseState {
            is_open: false,
            ..state
        };
        assert_eq!(closing.edge_at(0.5, px(400.)), px(100.));
        assert_eq!(closing.edge_at(0.25, px(400.)), px(50.));
        assert_eq!(closing.edge_at(0., px(400.)), px(0.));

        let finished = CollapseState {
            animating: false,
            progress: 1.,
            edge: px(200.),
            ..state
        };
        assert_eq!(finished.edge_at(1., px(400.)), px(400.));
    }

    #[test]
    fn submission_preview_and_copy_separate_attachments_but_not_adjacent_text() {
        let content = [
            "key".into(),
            "board".into(),
            acp_v2::ContentBlock::ResourceLink(acp_v2::ResourceLink::new("file", "file:///file")),
            "work".into(),
            "space".into(),
        ];
        assert_eq!(
            ThreadView::submission_text_parts(&content, " ").collect::<String>(),
            "keyboard file workspace"
        );
        assert_eq!(
            ThreadView::submission_text_parts(&content, "\n").collect::<String>(),
            "keyboard\nfile\nworkspace"
        );
    }

    #[test]
    fn test_tool_call_icon_tooltip() {
        for (name, interrupted_edit, expected) in [
            (None, false, None),
            (Some(" \t\n"), false, None),
            (Some("read_file"), false, Some("工具: read_file")),
            (
                Some("  mcp__server__**read_file**<raw>  "),
                false,
                Some("Tool:   mcp__server__**read_file**<raw>  "),
            ),
            (None, true, Some("已中断的编辑")),
            (Some(" \t\n"), true, Some("已中断的编辑")),
            (Some("edit_file"), true, Some("编辑中断\n工具: edit_file")),
        ] {
            let name = name.map(SharedString::from);
            assert_eq!(
                ThreadView::tool_call_icon_tooltip(name.as_ref(), interrupted_edit).as_deref(),
                expected,
            );
        }
    }

    #[gpui::test]
    fn test_agent_message_copy_index(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);

        cx.update(|cx| {
            let language_registry =
                Arc::new(LanguageRegistry::test(cx.background_executor().clone()));
            let mut assistant_message = |chunks: &[(bool, &str)]| {
                AgentThreadEntry::AssistantMessage(AssistantMessage {
                    chunks: chunks
                        .iter()
                        .map(|&(is_thought, text)| {
                            let block = MessageContent::new(
                                acp_v2::ContentBlock::Text(acp_v2::TextContent::new(text)),
                                &language_registry,
                                PathStyle::local(),
                                cx,
                            );
                            let identity = acp_thread::MessageIdentity::Legacy(None);
                            if is_thought {
                                AssistantMessageChunk::Thought {
                                    identity,
                                    meta: None,
                                    block,
                                }
                            } else {
                                AssistantMessageChunk::Message {
                                    identity,
                                    meta: None,
                                    block,
                                }
                            }
                        })
                        .collect(),
                    indented: false,
                    is_subagent_output: false,
                })
            };
            let thought = assistant_message(&[(true, "private thought")]);
            let blank = assistant_message(&[(false, " \n\t")]);
            let first = assistant_message(&[(true, "private thought"), (false, "first part")]);
            let last = assistant_message(&[(false, "last part")]);
            let trailing_thought = assistant_message(&[(true, "another private thought")]);
            let next_turn_thought = assistant_message(&[(true, "next turn private thought")]);
            let next_turn_last = assistant_message(&[(false, "next turn response")]);
            let user = AgentThreadEntry::UserMessage(acp_thread::UserMessage {
                identity: acp_thread::MessageIdentity::Legacy(None),
                meta: None,
                client_id: None,
                is_optimistic: false,
                content: MessageContent::new(
                    acp_v2::ContentBlock::Text(acp_v2::TextContent::new("next prompt")),
                    &language_registry,
                    PathStyle::local(),
                    cx,
                ),
                indented: false,
            });
            let non_message = AgentThreadEntry::Elicitation(ElicitationEntryId("request".into()));

            let entries = vec![
                thought,
                blank,
                first,
                non_message,
                last,
                trailing_thought,
                user,
                next_turn_thought,
                AgentThreadEntry::Elicitation(ElicitationEntryId("next request".into())),
                next_turn_last,
            ];

            for (entries, entry_index, expected_index, expected_text) in [
                (&entries[..0], 0, None, None),
                (&entries[..1], 0, None, None),
                (&entries[1..2], 0, None, None),
                (&entries[..3], 2, Some(2), Some("first part")),
                (&entries[..3], 3, None, None),
                (&entries[..4], 3, Some(2), Some("first part")),
                (&entries[..6], 5, Some(4), Some("first part\n\nlast part")),
                (&entries[..7], 6, None, None),
                (&entries[..9], 8, None, None),
                (&entries[..], 9, Some(9), Some("next turn response")),
                (&entries[..], 5, Some(4), Some("first part\n\nlast part")),
            ] {
                let copy_index = ThreadView::agent_message_copy_index(entries, entry_index, cx);
                assert_eq!(copy_index, expected_index);
                assert_eq!(
                    copy_index
                        .and_then(|index| ThreadView::get_agent_message_content(entries, index, cx))
                        .as_deref(),
                    expected_text,
                );
            }
        });
    }

    fn native_command(name: &str) -> acp_v2::AvailableCommand {
        acp_v2::AvailableCommand::Command(acp_v2::Command::new(name, "").meta(
            acp_thread::meta_with_command_category(acp_thread::CommandCategory::Native),
        ))
    }

    fn mcp_command(name: &str) -> acp_v2::AvailableCommand {
        acp_v2::AvailableCommand::Command(acp_v2::Command::new(name, "").meta(
            acp_thread::meta_with_command_category(acp_thread::CommandCategory::Mcp),
        ))
    }

    #[test]
    fn test_leading_native_command_matches_bare_and_with_remainder() {
        let commands = [native_command("compact"), mcp_command("deploy")];

        // Native command with trailing text.
        assert_eq!(
            leading_native_command("/compact summarize the API work", &commands),
            Some("compact".to_string())
        );
        // Leading/trailing whitespace is tolerated.
        assert_eq!(
            leading_native_command("  /compact   do x  ", &commands),
            Some("compact".to_string())
        );

        // Bare native command (no remainder) is still recognized, so it runs as
        // a command turn (without echoing a user message) rather than being sent
        // to the model as a normal prompt.
        assert_eq!(
            leading_native_command("/compact", &commands),
            Some("compact".to_string())
        );
        assert_eq!(
            leading_native_command("/compact   ", &commands),
            Some("compact".to_string())
        );

        // MCP/ACP commands are not native: their trailing text is a real
        // argument the agent consumes, and they echo as normal user messages.
        assert_eq!(leading_native_command("/deploy prod", &commands), None);
        assert_eq!(leading_native_command("/deploy", &commands), None);

        // Unknown command, or not a slash command at all.
        assert_eq!(leading_native_command("/unknown foo", &commands), None);
        assert_eq!(leading_native_command("just a message", &commands), None);
    }

    #[test]
    fn test_strip_leading_command() {
        assert_eq!(strip_leading_command("/compact do x", "compact"), "do x");
        assert_eq!(
            strip_leading_command("  /compact  do x ", "compact"),
            "do x "
        );
        // No matching prefix: returns the trimmed input unchanged.
        assert_eq!(strip_leading_command("hello", "compact"), "hello");
    }

    #[test]
    fn test_file_link_parts() {
        for (input, expected) in [
            ("src/main.rs:2", Some(("src/main.rs:2", None))),
            ("./tel:123", Some(("./tel:123", None))),
            ("main.rs:2#L3", Some(("main.rs:2", Some("L3")))),
            ("main.rs:2:4#3C2", Some(("main.rs:2:4", Some("3C2")))),
            ("main.rs:0", Some(("main.rs:0", None))),
            ("main.rs:4294967295", Some(("main.rs:4294967295", None))),
            ("main.rs:4294967296", Some(("main.rs:4294967296", None))),
            ("main.rs:2:4294967296", Some(("main.rs:2:4294967296", None))),
            ("custom.proto:123", Some(("custom.proto:123", None))),
            ("main.rs:2:3:4", None),
            ("main.rs:2:", Some(("main.rs:2:", None))),
            ("MAIN.RS:2:", Some(("MAIN.RS:2:", None))),
            ("main.rs:-2", None),
            ("tel:123", None),
            ("custom:123", None),
            ("com.example.viewer:", None),
            ("com.example.viewer::", None),
            ("file:/project/a:2", None),
            ("file:///project/a%3A2", None),
            ("https://example.com/main.rs:2#L3", None),
        ] {
            assert_eq!(file_link_parts(input, PathStyle::Unix), expected, "{input}");
        }
    }

    #[test]
    fn test_file_link_candidates_windows() {
        for (path, expected_path, expected_point) in [
            (
                r"C:\project\main.rs#L2",
                r"C:\project\main.rs",
                Point::new(1, 0),
            ),
            (
                "/C:/project/main.rs#42",
                r"C:\project\main.rs",
                Point::new(41, 0),
            ),
            (
                "/c/project/main.rs:2#L3C4",
                r"C:\project\main.rs",
                Point::new(2, 3),
            ),
            (
                "//server/share/main.rs#42:3",
                r"\\server\share\main.rs",
                Point::new(41, 2),
            ),
            (
                "/C:/project/main.rs:2:4",
                r"C:\project\main.rs",
                Point::new(1, 3),
            ),
            (
                "/c/project/main.rs:2",
                r"C:\project\main.rs",
                Point::new(1, 0),
            ),
            (
                r"C:\project\a%20b.rs:2",
                r"C:\project\a b.rs",
                Point::new(1, 0),
            ),
        ] {
            let (path, fragment) = file_link_parts(path, PathStyle::Windows).unwrap();
            let fragment_point = fragment
                .and_then(source_position_from_fragment)
                .map(|(row, column)| Point::new(row, column));
            let candidates = file_link_candidates(path, fragment_point, PathStyle::Windows);
            assert_eq!(
                candidates.first(),
                Some(&(PathBuf::from(expected_path), Some(expected_point))),
                "{path}"
            );
        }
    }

    #[gpui::test]
    async fn test_open_link_bare_path(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({"src": {"main.rs": "first\nsecond\nthird\n"}}),
        )
        .await;

        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let workspace_weak = workspace.downgrade();

        // Relative path — call from multi_workspace so the inner workspace entity is not locked
        multi_workspace.update_in(cx, |_, window, cx| {
            open_link("src/main.rs".into(), &workspace_weak, window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            let active = workspace
                .active_item(cx)
                .and_then(|item| item.project_path(cx))
                .expect("file should be open");
            assert!(*active.path == *"src/main.rs");
        });

        multi_workspace.update_in(cx, |_, window, cx| {
            open_link("src/main.rs#L2".into(), &workspace_weak, window, cx);
        });
        cx.run_until_parked();
        let editor = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .and_then(|item| item.downcast::<Editor>())
                .expect("file should be open in an editor")
        });
        editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.snapshot(window, cx);
            assert_eq!(editor.selections.newest::<Point>(&snapshot).head().row, 1);
        });

        // Absolute path
        let abs_path: SharedString = path!("/project/src/main.rs").to_string().into();
        multi_workspace.update_in(cx, |_, window, cx| {
            open_link(abs_path, &workspace_weak, window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            let active = workspace
                .active_item(cx)
                .and_then(|item| item.project_path(cx))
                .expect("file should be open");
            assert!(*active.path == *"src/main.rs");
        });
    }

    #[gpui::test]
    async fn test_open_link_relative_positions(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.worktree.file_scan_exclusions =
                        Some(SplicingVec::from(vec!["**/excluded.rs".to_string()]));
                });
            });
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                "src": {"main.rs": "first\naéøbc\nthird\n", "a": "first\nsecond\n", "excluded.rs": "first\nsecond\n"},
                "main.rs": "first\naéøbc\nthird\n",
                "project": {"src": {"main.rs": "wrong file"}},
                "x.rs": {"x.rs": "first\nsecond\n"},
                "a b.rs": "first\nsecond\n",
                "a%20b.rs": "wrong file",
                "literal%20space.rs": "first\nsecond\n",
                "a%2Fb.rs": "first\nsecond\n",
            }),
        )
        .await;
        fs.insert_tree(path!("/other"), json!({"main.rs": "one\ntwo\n"}))
            .await;
        #[cfg(not(target_os = "windows"))]
        fs.insert_tree(
            path!("/project"),
            json!({"literal.rs": "wrong file", "literal.rs:2": "literal file"}),
        )
        .await;

        let project = Project::test(
            fs,
            [path!("/project").as_ref(), path!("/other").as_ref()],
            cx,
        )
        .await;
        let worktree_ids = project.read_with(cx, |project, cx| {
            project
                .worktrees(cx)
                .map(|worktree| worktree.read(cx).id())
                .collect::<Vec<_>>()
        });
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());
        let workspace_weak = workspace.downgrade();

        for (url, expected_path, expected_point) in [
            (
                "project/src/excluded.rs:2",
                path!("/project/src/excluded.rs"),
                Point::new(1, 0),
            ),
            (
                "src/excluded.rs:2",
                path!("/project/src/excluded.rs"),
                Point::new(1, 0),
            ),
            (
                path!("/project/main.rs#2"),
                path!("/project/main.rs"),
                Point::new(1, 0),
            ),
            (
                path!("/project/main.rs#L3"),
                path!("/project/main.rs"),
                Point::new(2, 0),
            ),
            (
                path!("/project/main.rs#2C4"),
                path!("/project/main.rs"),
                Point::new(1, 5),
            ),
            ("main.rs:2#L3", path!("/project/main.rs"), Point::new(2, 0)),
            (
                "main.rs:3#L2:4",
                path!("/project/main.rs"),
                Point::new(1, 5),
            ),
            ("./src/a:2", path!("/project/src/a"), Point::new(1, 0)),
            ("src/a:2:4", path!("/project/src/a"), Point::new(1, 3)),
            (
                "src/main.rs:2",
                path!("/project/src/main.rs"),
                Point::new(1, 0),
            ),
            (
                "src/main.rs:2:4",
                path!("/project/src/main.rs"),
                Point::new(1, 5),
            ),
            (
                "project/src/main.rs:3",
                path!("/project/src/main.rs"),
                Point::new(2, 0),
            ),
            (
                "./src/main.rs:1:2",
                path!("/project/src/main.rs"),
                Point::new(0, 1),
            ),
            ("main.rs:2", path!("/project/main.rs"), Point::new(1, 0)),
            ("main.rs:2:", path!("/project/main.rs"), Point::new(1, 0)),
            ("main.rs(2,4)", path!("/project/main.rs"), Point::new(1, 5)),
            ("other/main.rs:2", path!("/other/main.rs"), Point::new(1, 0)),
            ("x.rs/x.rs:2", path!("/project/x.rs/x.rs"), Point::new(1, 0)),
            ("a%20b.rs:2", path!("/project/a b.rs"), Point::new(1, 0)),
            (
                "literal%20space.rs:2",
                path!("/project/literal%20space.rs"),
                Point::new(1, 0),
            ),
            ("a%2Fb.rs:2", path!("/project/a%2Fb.rs"), Point::new(1, 0)),
            (
                "src/main.rs#L2",
                path!("/project/src/main.rs"),
                Point::new(1, 0),
            ),
            (
                "src/main.rs:2:0",
                path!("/project/src/main.rs"),
                Point::new(1, 0),
            ),
            (
                "src/main.rs:4294967295",
                path!("/project/src/main.rs"),
                Point::new(3, 0),
            ),
            #[cfg(not(target_os = "windows"))]
            (
                "file:/project/literal.rs:2",
                path!("/project/literal.rs:2"),
                Point::new(0, 0),
            ),
            #[cfg(not(target_os = "windows"))]
            (
                "literal.rs:2",
                path!("/project/literal.rs:2"),
                Point::new(0, 0),
            ),
        ] {
            multi_workspace.update_in(cx, |_, window, cx| {
                open_link(SharedString::from(url), &workspace_weak, window, cx);
            });
            cx.run_until_parked();
            assert_eq!(cx.opened_url(), None, "{url}");
            let editor = workspace.read_with(cx, |workspace, cx| {
                let item = workspace.active_item(cx).expect("file should be open");
                let project_path = item
                    .project_path(cx)
                    .expect("item should have a project path");
                assert_eq!(
                    project.read(cx).absolute_path(&project_path, cx).as_deref(),
                    Some(Path::new(expected_path)),
                    "{url}"
                );
                item.downcast::<Editor>()
                    .expect("file should be open in an editor")
            });
            editor.update_in(cx, |editor, window, cx| {
                let snapshot = editor.snapshot(window, cx);
                assert_eq!(
                    editor.selections.newest::<Point>(&snapshot).head(),
                    expected_point,
                    "{url}"
                );
            });
            project.read_with(cx, |project, cx| {
                assert_eq!(
                    project
                        .worktrees(cx)
                        .map(|worktree| worktree.read(cx).id())
                        .collect::<Vec<_>>(),
                    worktree_ids,
                    "{url}"
                );
            });
        }
    }

    #[gpui::test]
    async fn test_open_link_external_urls(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({"src": {"main.rs": ""}, "tel": "not a phone", "custom": "not a URI handler"}),
        )
        .await;
        #[cfg(not(target_os = "windows"))]
        fs.insert_tree(
            path!("/project"),
            json!({"mailto:contact@example.com": "not the email handler"}),
        )
        .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());

        for url in [
            "https://example.com/src/main.rs:2",
            "mailto:contact@example.com",
            "tel:123",
            "custom:123",
            "com.example.viewer:",
            "com.example.viewer::",
        ] {
            multi_workspace.update_in(cx, |_, window, cx| {
                open_link(SharedString::from(url), &workspace.downgrade(), window, cx);
            });
            cx.run_until_parked();
            assert_eq!(cx.opened_url().as_deref(), Some(url));
            workspace.read_with(cx, |workspace, cx| {
                assert!(workspace.active_item(cx).is_none());
            });
        }
        project.read_with(cx, |project, cx| {
            assert_eq!(project.worktrees(cx).count(), 1);
        });
    }

    #[gpui::test]
    async fn test_open_link_percent_escape_disambiguation(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                "a%20b.rs": "literal\nsecond\n",
                "a b.rs": "decoded\nsecond\n",
                "c d.rs": "first\nsecond\n",
                "e%20f.rs": "first\nsecond\n",
            }),
        )
        .await;

        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let workspace_weak = workspace.downgrade();

        let open_link_and_active_path = |url: String, cx: &mut gpui::VisualTestContext| {
            multi_workspace.update_in(cx, |_, window, cx| {
                open_link(url.into(), &workspace_weak, window, cx);
            });
            cx.run_until_parked();
            workspace.read_with(cx, |workspace, cx| {
                workspace
                    .active_item(cx)
                    .and_then(|item| item.project_path(cx))
                    .expect("file should be open")
                    .path
            })
        };

        // Both interpretations exist: the decoded one wins.
        let path = open_link_and_active_path(path!("/project/a%20b.rs").to_string(), cx);
        assert_eq!(*path, *"a b.rs");

        // Only the decoded file exists.
        let path = open_link_and_active_path(path!("/project/c%20d.rs").to_string(), cx);
        assert_eq!(*path, *"c d.rs");

        // Only the literally-named file exists: fall back to it.
        let path = open_link_and_active_path(path!("/project/e%20f.rs").to_string(), cx);
        assert_eq!(*path, *"e%20f.rs");

        let path = open_link_and_active_path("a%20b.rs#L2".to_string(), cx);
        assert_eq!(*path, *"a b.rs");

        let path = open_link_and_active_path("c%20d.rs#L2".to_string(), cx);
        assert_eq!(*path, *"c d.rs");

        let path = open_link_and_active_path("e%20f.rs#L2".to_string(), cx);
        assert_eq!(*path, *"e%20f.rs");
        let editor = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .and_then(|item| item.downcast::<Editor>())
                .expect("file should be open in an editor")
        });
        editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.snapshot(window, cx);
            assert_eq!(editor.selections.newest::<Point>(&snapshot).head().row, 1);
        });
    }

    #[gpui::test]
    async fn test_file_link_parent_traversal_uses_selected_worktree(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/one"), json!({"two": {"src": "not a directory"}}))
            .await;
        fs.insert_tree(
            path!("/two"),
            json!({"src": {}, "file.rs": "selected file"}),
        )
        .await;
        let project = Project::test(fs, [path!("/one").as_ref(), path!("/two").as_ref()], cx).await;
        let unindexed_buffer = project
            .update(cx, |project, cx| {
                let path = project
                    .project_path_for_absolute_path(Path::new(path!("/one/file.rs")), cx)
                    .unwrap();
                project.open_buffer(path, cx)
            })
            .await
            .unwrap();
        project.read_with(cx, |project, cx| {
            let unindexed_path = project
                .project_path_for_absolute_path(Path::new(path!("/one/file.rs")), cx)
                .unwrap();
            assert!(project.entry_for_path(&unindexed_path, cx).is_none());
            assert_eq!(
                project.get_open_buffer(&unindexed_path, cx).unwrap(),
                unindexed_buffer,
            );
            let expected = project
                .project_path_for_absolute_path(Path::new(path!("/two/file.rs")), cx)
                .unwrap();
            for path in [
                "src/../file.rs",
                "two/src/../file.rs",
                "two/file.rs",
                path!("/two/src/../file.rs"),
            ] {
                assert_eq!(
                    project_path_for_file_link(project, Path::new(path), cx),
                    Some(expected.clone()),
                    "{path}",
                );
            }
        });
    }

    #[gpui::test]
    async fn test_open_link_preserves_project_symlink_buffer(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({"sub": {}, "main.rs": "other file"}),
        )
        .await;
        fs.insert_tree(path!("/outside"), json!({"target.rs": "original\n"}))
            .await;
        fs.insert_symlink(
            path!("/project/link.rs"),
            PathBuf::from(path!("/outside/target.rs")),
        )
        .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());
        let workspace_weak = workspace.downgrade();
        multi_workspace.update_in(cx, |_, window, cx| {
            open_link(SharedString::from("link.rs"), &workspace_weak, window, cx);
        });
        cx.run_until_parked();
        let original = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .unwrap()
                .downcast::<Editor>()
                .unwrap()
        });
        original.update_in(cx, |editor, window, cx| {
            editor.insert("unsaved ", window, cx)
        });

        for excluded in [false, true] {
            if excluded {
                cx.update(|_, cx| {
                    SettingsStore::update_global(cx, |store, cx| {
                        store.update_user_settings(cx, |settings| {
                            settings.project.worktree.file_scan_exclusions =
                                Some(SplicingVec::from(vec![
                                    "**/link.rs".to_string(),
                                    "**/sub".to_string(),
                                ]));
                        });
                    });
                });
                cx.run_until_parked();
                project.read_with(cx, |project, cx| {
                    let path = project
                        .project_path_for_absolute_path(Path::new(path!("/project/link.rs")), cx)
                        .unwrap();
                    assert!(project.entry_for_path(&path, cx).is_none());
                    assert!(project.get_open_buffer(&path, cx).is_some());
                });
            }
            for (url, use_absolute_helper) in [
                ("link.rs", false),
                ("project/link.rs", false),
                (path!("/project/link.rs"), false),
                (path!("/project//link.rs"), false),
                (path!("/project//link.rs"), true),
                (path!("/project/sub/../link.rs"), false),
                ("project/sub/../link.rs#L1", false),
                (path!("/project/sub/../link.rs"), true),
            ] {
                multi_workspace.update_in(cx, |_, window, cx| {
                    open_link(SharedString::from("main.rs"), &workspace_weak, window, cx);
                });
                cx.run_until_parked();
                multi_workspace.update_in(cx, |_, window, cx| {
                    if use_absolute_helper {
                        workspace.update(cx, |workspace, cx| {
                            open_abs_path_at_point(workspace, PathBuf::from(url), None, window, cx);
                        });
                    } else {
                        open_link(SharedString::from(url), &workspace_weak, window, cx);
                    }
                });
                cx.run_until_parked();
                workspace.read_with(cx, |workspace, cx| {
                    let active = workspace
                        .active_item(cx)
                        .unwrap()
                        .downcast::<Editor>()
                        .unwrap();
                    assert_eq!(active.entity_id(), original.entity_id(), "{url}");
                    assert_eq!(active.read(cx).text(cx), "unsaved original\n");
                    assert_eq!(project.read(cx).worktrees(cx).count(), 1);
                });
                assert_eq!(cx.opened_url(), None);
            }
        }
    }

    #[gpui::test]
    async fn test_open_link_does_not_retain_closed_project(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);

        let mut previous_workspace = None;
        for url in [
            format!("{}:2", path!("/outside/notes.md")),
            format!(
                "{}#L2",
                Url::from_file_path(path!("/outside/notes.md")).unwrap()
            ),
        ] {
            let fs = FakeFs::new(cx.executor());
            fs.insert_tree(path!("/project"), json!({"main.rs": ""}))
                .await;
            fs.insert_tree(path!("/outside"), json!({"notes.md": "first\nsecond\n"}))
                .await;
            let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
            let project_weak = project.downgrade();
            let (multi_workspace, window_cx) = cx.add_window_view(|window, cx| {
                MultiWorkspace::test_new(project.clone(), window, cx)
            });
            let multi_workspace_weak = multi_workspace.downgrade();
            let workspace =
                multi_workspace.read_with(window_cx, |workspace, _| workspace.workspace().clone());
            let workspace_weak = workspace.downgrade();
            if let Some(previous_workspace) = previous_workspace.take() {
                window_cx.update(|window, cx| {
                    open_link(
                        SharedString::from("missing.rs:2"),
                        &previous_workspace,
                        window,
                        cx,
                    );
                });
                assert_eq!(window_cx.opened_url(), None);
            }
            drop(project);
            drop(workspace);
            drop(multi_workspace);

            window_cx.update(|window, cx| {
                open_link(SharedString::from(url.clone()), &workspace_weak, window, cx);
                window.remove_window();
            });
            assert!(multi_workspace_weak.upgrade().is_none(), "{url}");
            assert!(workspace_weak.upgrade().is_none(), "{url}");
            assert!(project_weak.upgrade().is_none(), "{url}");
            window_cx.run_until_parked();
            assert_eq!(window_cx.opened_url(), None, "{url}");
            previous_workspace = Some(workspace_weak);
        }
    }

    #[gpui::test]
    async fn test_open_link_out_of_project_path(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), json!({"src": {"main.rs": ""}}))
            .await;
        fs.insert_tree(
            path!("/outside"),
            json!({
                "notes.md": "first\naéøbc\nthird\n",
                "a b.rs": "first\nsecond\n",
                "a%20b.rs": "literal file",
                "literal%20space.rs": "first\nsecond\n",
                "x.rs": {"x.rs": "first\nsecond\n"},
            }),
        )
        .await;

        fs.insert_symlink(
            path!("/outside/notes-link.md"),
            PathBuf::from(path!("/outside/notes.md")),
        )
        .await;
        #[cfg(not(target_os = "windows"))]
        fs.insert_tree(
            path!("/outside"),
            json!({"literal.rs": "base file", "literal.rs:2": "literal file"}),
        )
        .await;

        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let visible_worktree_ids = project.read_with(cx, |project, cx| {
            project
                .visible_worktrees(cx)
                .map(|worktree| worktree.read(cx).id())
                .collect::<Vec<_>>()
        });
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());
        let workspace_weak = workspace.downgrade();

        let missing_file_uri = Url::from_file_path(path!("/outside/missing.md"))
            .unwrap()
            .to_string();
        for (url, attempted_paths) in [
            (
                "main.rs:2".to_string(),
                vec![
                    PathBuf::from(path!("/project/main.rs:2")),
                    PathBuf::from(path!("/project/main.rs")),
                ],
            ),
            (
                "main.rs:2#L3".to_string(),
                vec![
                    PathBuf::from(path!("/project/main.rs:2")),
                    PathBuf::from(path!("/project/main.rs")),
                ],
            ),
            (
                "crates/editor/src/inlays/inlay_hints.rs:394".to_string(),
                vec![
                    Path::new(path!("/project"))
                        .join("crates/editor/src/inlays/inlay_hints.rs:394"),
                    Path::new(path!("/project")).join("crates/editor/src/inlays/inlay_hints.rs"),
                ],
            ),
            (
                "crates/editor/src/element.rs:608".to_string(),
                vec![
                    Path::new(path!("/project")).join("crates/editor/src/element.rs:608"),
                    Path::new(path!("/project")).join("crates/editor/src/element.rs"),
                ],
            ),
            (missing_file_uri.clone(), Vec::new()),
            (
                "../outside/missing.md:2".to_string(),
                vec![
                    Path::new(path!("/project")).join("../outside/missing.md:2"),
                    Path::new(path!("/project")).join("../outside/missing.md"),
                ],
            ),
            (
                path!("/outside/missing.md").to_string(),
                vec![PathBuf::from(path!("/outside/missing.md"))],
            ),
            (
                path!("/project/src/missing.md").to_string(),
                vec![PathBuf::from(path!("/project/src/missing.md"))],
            ),
            (
                path!("/outside").to_string(),
                vec![PathBuf::from(path!("/outside"))],
            ),
        ] {
            let warnings = FileLinkWarningCapture::new();
            multi_workspace.update_in(cx, |_, window, cx| {
                open_link(SharedString::from(url.clone()), &workspace_weak, window, cx);
            });
            cx.run_until_parked();
            let expected_warning = if url == missing_file_uri {
                format!(
                    "无法将代理文件链接解析到 {:?}: 没有匹配的文件",
                    Path::new(path!("/outside/missing.md"))
                )
            } else {
                let failures = attempted_paths
                    .into_iter()
                    .map(|path| format!("{path:?}: 没有匹配的文件"))
                    .collect::<Vec<_>>()
                    .join("; ");
                format!(
                    "无法根据项目根目录 {:?} 解析代理文件链接 {url:?}: {failures}",
                    [Path::new(path!("/project"))]
                )
            };
            assert_eq!(warnings.take(), [expected_warning], "{url}");
            workspace.read_with(cx, |workspace, cx| {
                assert!(workspace.active_item(cx).is_none());
                assert_eq!(workspace.notification_ids().len(), 0);
                assert_eq!(project.read(cx).worktrees(cx).count(), 1);
            });
            assert_eq!(cx.opened_url(), None);
            assert!(cx.pending_prompt().is_none());
        }

        let file_uri = url::Url::from_file_path(path!("/outside/notes.md")).unwrap();
        let literal_uri = Url::from_file_path(path!("/outside/a%20b.rs")).unwrap();
        let symlink_uri = Url::from_file_path(path!("/outside/notes-link.md")).unwrap();
        let mut opened_worktrees = HashMap::default();
        for (url, expected_path, expected_point) in [
            (
                literal_uri.to_string(),
                path!("/outside/a%20b.rs"),
                Point::new(0, 0),
            ),
            (
                format!("{}:2", path!("/outside/a%20b.rs")),
                path!("/outside/a b.rs"),
                Point::new(1, 0),
            ),
            #[cfg(not(target_os = "windows"))]
            (
                path!("/outside/literal.rs").to_string(),
                path!("/outside/literal.rs"),
                Point::new(0, 0),
            ),
            #[cfg(not(target_os = "windows"))]
            (
                "../outside/literal.rs:2".to_string(),
                path!("/outside/literal.rs:2"),
                Point::new(0, 0),
            ),
            (
                "../outside/notes.md:2:4".to_string(),
                path!("/outside/notes.md"),
                Point::new(1, 5),
            ),
            (
                format!("{}:3", path!("/outside/notes.md")),
                path!("/outside/notes.md"),
                Point::new(2, 0),
            ),
            (
                format!("{file_uri}#L2"),
                path!("/outside/notes.md"),
                Point::new(1, 0),
            ),
            (
                "../outside/notes.md#L3".to_string(),
                path!("/outside/notes.md"),
                Point::new(2, 0),
            ),
            (
                "../outside/a%20b.rs:2".to_string(),
                path!("/outside/a b.rs"),
                Point::new(1, 0),
            ),
            (
                format!("{}:2", path!("/outside/literal%20space.rs")),
                path!("/outside/literal%20space.rs"),
                Point::new(1, 0),
            ),
            (
                "../outside/x.rs/x.rs:2".to_string(),
                path!("/outside/x.rs/x.rs"),
                Point::new(1, 0),
            ),
            (
                format!("{symlink_uri}#L2"),
                path!("/outside/notes.md"),
                Point::new(1, 0),
            ),
            (
                "../outside/notes-link.md:3".to_string(),
                path!("/outside/notes.md"),
                Point::new(2, 0),
            ),
        ] {
            multi_workspace.update_in(cx, |_, window, cx| {
                open_link(SharedString::from(url.clone()), &workspace_weak, window, cx);
            });
            cx.run_until_parked();
            let editor = workspace.read_with(cx, |workspace, cx| {
                let item = workspace.active_item(cx).expect("file should be open");
                let project_path = item.project_path(cx).expect("item should have a path");
                let project = project.read(cx);
                assert_eq!(
                    project.absolute_path(&project_path, cx).as_deref(),
                    Some(Path::new(expected_path)),
                    "{url}"
                );
                assert!(project_path.path.is_empty());
                let worktree = project
                    .worktree_for_id(project_path.worktree_id, cx)
                    .unwrap();
                let worktree = worktree.read(cx);
                assert!(!worktree.is_visible());
                assert!(worktree.is_single_file());
                assert_eq!(worktree.abs_path().as_ref(), Path::new(expected_path));
                if let Some(previous_id) = opened_worktrees.insert(expected_path, worktree.id()) {
                    assert_eq!(previous_id, worktree.id());
                }
                assert_eq!(project.worktrees(cx).count(), 1 + opened_worktrees.len());
                assert_eq!(
                    project
                        .visible_worktrees(cx)
                        .map(|worktree| worktree.read(cx).id())
                        .collect::<Vec<_>>(),
                    visible_worktree_ids
                );
                assert_eq!(workspace.notification_ids().len(), 0);
                item.downcast::<Editor>().expect("should be an editor")
            });
            editor.update_in(cx, |editor, window, cx| {
                let snapshot = editor.snapshot(window, cx);
                assert_eq!(
                    editor.selections.newest::<Point>(&snapshot).head(),
                    expected_point,
                    "{url}"
                );
            });
            assert_eq!(cx.opened_url(), None);
            assert!(cx.pending_prompt().is_none());
        }
    }

    thread_local! {
        static FILE_LINK_WARNINGS: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
    }

    struct FileLinkWarningCapture {
        previous_level: log::LevelFilter,
    }

    impl FileLinkWarningCapture {
        fn new() -> Self {
            static INSTALL_LOGGER: Once = Once::new();
            INSTALL_LOGGER.call_once(|| {
                log::set_logger(&FileLinkTestLogger)
                    .expect("failed to install file-link test logger");
            });
            let previous_level = log::max_level();
            assert!(FILE_LINK_WARNINGS.replace(Some(Vec::new())).is_none());
            log::set_max_level(previous_level.max(log::LevelFilter::Warn));
            Self { previous_level }
        }

        fn take(&self) -> Vec<String> {
            FILE_LINK_WARNINGS.with_borrow_mut(|warnings| {
                std::mem::take(warnings.as_mut().expect("warning capture should be active"))
            })
        }
    }

    impl Drop for FileLinkWarningCapture {
        fn drop(&mut self) {
            drop(FILE_LINK_WARNINGS.take());
            log::set_max_level(self.previous_level);
        }
    }

    struct FileLinkTestLogger;

    impl log::Log for FileLinkTestLogger {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            metadata.level() <= log::max_level()
        }

        fn log(&self, record: &log::Record<'_>) {
            if !self.enabled(record.metadata()) {
                return;
            }
            let captured = FILE_LINK_WARNINGS.with_borrow_mut(|warnings| {
                if record.level() == log::Level::Warn
                    && let Some(warnings) = warnings
                {
                    warnings.push(record.args().to_string());
                    true
                } else {
                    false
                }
            });
            if !captured {
                eprintln!("{} {}: {}", record.level(), record.target(), record.args());
            }
        }

        fn flush(&self) {}
    }

    #[gpui::test]
    async fn test_open_tool_call_location_without_resolved_buffer(cx: &mut gpui::TestAppContext) {
        use agent_client_protocol::v1::schema as acp;

        crate::conversation_view::tests::init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({"notes.txt": "first\nsecond\nthird\n"}),
        )
        .await;
        fs.insert_file(
            path!("/project/screenshot.png"),
            b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01".to_vec(),
        )
        .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| crate::AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        let connection = acp_thread::StubAgentConnection::new();
        crate::test_support::open_thread_with_connection(&panel, connection.clone(), cx);
        let session_id = crate::test_support::active_session_id(&panel, cx);
        let thread_view = panel.read_with(cx, |panel, cx| {
            panel.active_thread_view(cx).expect("active thread view")
        });

        let send_read =
            |id: &'static str, path: &str, line: Option<u32>, cx: &mut gpui::VisualTestContext| {
                cx.update(|_window, cx| {
                    connection.send_update(
                        session_id.clone(),
                        acp::SessionUpdate::ToolCall(
                            acp::ToolCall::new(acp::ToolCallId::new(id), "Read")
                                .kind(acp::ToolKind::Read)
                                .locations(vec![acp::ToolCallLocation::new(path).line(line)]),
                        ),
                        cx,
                    );
                });
                thread_view.read_with(cx, |thread_view, cx| {
                    thread_view
                        .thread
                        .read(cx)
                        .tool_call(&acp_v2::ToolCallId::new(id))
                        .expect("tool call")
                        .0
                })
            };
        let open_location = |entry_ix: usize, cx: &mut gpui::VisualTestContext| {
            thread_view.update_in(cx, |thread_view, window, cx| {
                thread_view.open_tool_call_location(entry_ix, 0, window, cx);
            });
            cx.run_until_parked();
            workspace.read_with(cx, |workspace, cx| {
                workspace.active_item(cx).expect("location should open")
            })
        };

        let image_ix = send_read("read-image", path!("/project/screenshot.png"), None, cx);
        cx.run_until_parked();
        thread_view.read_with(cx, |thread_view, cx| {
            let (_, resolved) = thread_view.thread.read(cx).entries()[image_ix]
                .location(0)
                .expect("location");
            assert!(resolved.is_none(), "binary files never resolve to a buffer");
        });
        let item = open_location(image_ix, cx);
        cx.read(|cx| {
            assert_eq!(item.tab_content_text(0, cx), "screenshot.png");
            assert!(item.downcast::<Editor>().is_none());
        });

        // Clicking before resolution finishes still opens the reported line.
        let text_ix = send_read("read-text", path!("/project/notes.txt"), Some(2), cx);
        let editor = open_location(text_ix, cx)
            .downcast::<Editor>()
            .expect("text file should open in an editor");
        editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.snapshot(window, cx);
            assert_eq!(
                editor.selections.newest::<Point>(&snapshot).head(),
                Point::new(1, 0)
            );
        });
    }
}

const FAST_MODE_WARNING_NAMESPACE: &str = "fast-mode-warning-dismissed";

fn fast_mode_warning_id(
    provider_id: &LanguageModelProviderId,
    model_id: &LanguageModelId,
) -> String {
    format!("{}:{}", provider_id.0, model_id.0)
}

pub(crate) fn fast_mode_warning_dismissed(
    provider_id: &LanguageModelProviderId,
    model_id: &LanguageModelId,
    cx: &App,
) -> bool {
    KeyValueStore::global(cx)
        .scoped(FAST_MODE_WARNING_NAMESPACE)
        .read(&fast_mode_warning_id(provider_id, model_id))
        .log_err()
        .flatten()
        .is_some()
}

pub(crate) fn reset_fast_mode_warnings(cx: &mut App) {
    let kvp = KeyValueStore::global(cx);
    cx.background_spawn(async move {
        kvp.scoped(FAST_MODE_WARNING_NAMESPACE)
            .delete_all()
            .await
            .log_err();
    })
    .detach();
}
