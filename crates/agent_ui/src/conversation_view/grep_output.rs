use std::{
    collections::HashSet,
    fmt::Write as _,
    ops::Range,
    rc::Rc,
    sync::{Arc, OnceLock},
};

use acp_thread::{ToolCall, ToolCallStatus};
use agent::{AgentTool as _, GREP_CHUNK_NOTE_PREFIX, GrepOutputMode, GrepTool, GrepToolInput};
use gpui::{
    HighlightStyle, InteractiveText, StyledText, TextStyle, combine_highlights, linear_color_stop,
    linear_gradient,
};
use language::{HighlightId, Language};
use parking_lot::Mutex;
use tgrep::matching::{MatcherConfig, SearchMatcher, build_search_matcher};
use theme::Theme;
use ui::prelude::*;

/// A native grep call parsed from its raw input and output, so its card shows grouped,
/// highlighted matches instead of the plain text written for the model.
#[derive(Debug)]
pub(crate) struct GrepOutput {
    pub params: GrepToolInput,
    pub body: GrepBody,
    pub raw_text: Option<SharedString>,
    status: ToolCallStatus,
    raw_input: serde_json::Value,
    summary: Option<SharedString>,
    notes: Option<SharedString>,
}

#[derive(Debug)]
pub(crate) enum GrepBody {
    Running,
    Error(SharedString),
    Empty(SharedString),
    Results(GrepResults),
}

#[derive(Debug)]
pub(crate) struct GrepResults {
    pub files: Vec<GrepFile>,
    file_count: usize,
    /// Matching lines shown in content mode, or matching lines counted in count mode.
    pub total: usize,
    pub has_more: bool,
    pub lines_truncated: bool,
    pub output_full: bool,
}

#[derive(Debug)]
pub(crate) struct GrepFile {
    /// The path as the tool prints it: the project root name, then the path inside it.
    pub path: SharedString,
    pub file_name: SharedString,
    pub dir: SharedString,
    pub read_ranges: Option<SharedString>,
    pub first_line: Option<u32>,
    pub count: usize,
    pub lines: Option<GrepLines>,
}

/// Lines per chunk. A card builds whole chunks, and only those scrolled into view.
const CHUNK_LINES: usize = 32;

/// One file's matching lines, in chunks of [`CHUNK_LINES`].
#[derive(Debug)]
pub(crate) struct GrepLines {
    chunks: Vec<GrepChunk>,
    line_count: usize,
}

/// A run of lines kept as one gutter text and one code text, so it renders as two text
/// elements, with everything that doesn't change between frames worked out once.
#[derive(Debug)]
struct GrepChunk {
    gutter: SharedString,
    code: SharedString,
    matches: Vec<Range<usize>>,
    line_ranges: Vec<Range<usize>>,
    line_numbers: Arc<[u32]>,
    /// Syntax highlights, set once the file's language has loaded.
    syntax: OnceLock<Vec<(Range<usize>, HighlightId)>>,
    /// Syntax and match highlights merged and styled for a theme.
    styled: Mutex<Option<StyledHighlights>>,
}

#[derive(Debug)]
struct StyledHighlights {
    theme: Arc<Theme>,
    has_syntax: bool,
    highlights: Arc<[(Range<usize>, HighlightStyle)]>,
}

impl GrepOutput {
    pub fn is_grep(tool_call: &ToolCall) -> bool {
        tool_call
            .tool_name
            .as_ref()
            .is_some_and(|name| name.as_ref() == GrepTool::NAME)
    }

    pub fn parse(tool_call: &ToolCall, include_details: bool) -> Option<Self> {
        let raw_input = tool_call.raw_input.clone()?;
        // Older threads stored the context width in the tool call itself.
        let mut params = raw_input.clone();
        params.as_object_mut()?.remove("context");
        let params: GrepToolInput = serde_json::from_value(params).ok()?;
        let raw_text = tool_call
            .raw_output
            .as_ref()
            .and_then(serde_json::Value::as_str);
        let status = tool_call.status();
        let body = match status {
            ToolCallStatus::Pending
            | ToolCallStatus::WaitingForConfirmation
            | ToolCallStatus::InProgress
            | ToolCallStatus::Paused => GrepBody::Running,
            ToolCallStatus::Completed => parse_results(raw_text?, &params, include_details)?,
            ToolCallStatus::Failed | ToolCallStatus::Rejected | ToolCallStatus::Canceled => {
                GrepBody::Error(raw_text.unwrap_or("搜索未完成").to_string().into())
            }
        };
        let summary = summary(&body, params.output_mode);
        let notes = notes(&body);
        Some(Self {
            params,
            body,
            raw_text: raw_text
                .filter(|_| include_details)
                .map(|text| text.to_string().into()),
            status,
            raw_input,
            summary,
            notes,
        })
    }

    /// The header's short result count.
    pub fn summary(&self) -> Option<SharedString> {
        self.summary.clone()
    }

    /// Why the results are incomplete, for the card's footer.
    pub fn notes(&self) -> Option<SharedString> {
        self.notes.clone()
    }

    pub fn is_parsed_from(&self, tool_call: &ToolCall) -> bool {
        // A collapsed summary has no saved output to compare, even if a later update clears it.
        (self.raw_text.is_some() || matches!(self.body, GrepBody::Running))
            && self.status == tool_call.status()
            && tool_call.raw_input.as_ref() == Some(&self.raw_input)
            && tool_call
                .raw_output
                .as_ref()
                .and_then(serde_json::Value::as_str)
                == self.raw_text.as_deref()
    }

    /// Files with code lines, by index, with their paths, for loading their languages.
    pub fn files_with_lines(&self) -> impl Iterator<Item = (usize, &str)> + '_ {
        let files = match &self.body {
            GrepBody::Results(results) => results.files.as_slice(),
            GrepBody::Running | GrepBody::Error(_) | GrepBody::Empty(_) => &[],
        };
        files
            .iter()
            .enumerate()
            .filter(|(_, file)| file.lines.is_some())
            .map(|(file_ix, file)| (file_ix, &*file.path))
    }

    pub fn highlight_file(&self, file_ix: usize, language: &Arc<Language>) {
        if let GrepBody::Results(results) = &self.body
            && let Some(lines) = results
                .files
                .get(file_ix)
                .and_then(|file| file.lines.as_ref())
        {
            lines.highlight(language);
        }
    }
}

fn summary(body: &GrepBody, mode: GrepOutputMode) -> Option<SharedString> {
    match body {
        GrepBody::Results(results) => {
            let more = if results.has_more || results.output_full {
                "+"
            } else {
                ""
            };
            Some(
                match mode {
                    GrepOutputMode::Content | GrepOutputMode::Count => {
                        let file_count = results.file_count;
                        format!("{}{more} 处匹配 · {file_count} 个文件", results.total)
                    }
                    GrepOutputMode::FilesWithMatches => {
                        format!("{}{more} 个文件", results.file_count)
                    }
                }
                .into(),
            )
        }
        GrepBody::Empty(_) => Some("无匹配".into()),
        GrepBody::Running | GrepBody::Error(_) => None,
    }
}

fn notes(body: &GrepBody) -> Option<SharedString> {
    let GrepBody::Results(results) = body else {
        return None;
    };
    let mut notes = Vec::new();
    if results.has_more {
        notes.push("还有更多结果未显示");
    }
    if results.output_full {
        notes.push("输出已达大小上限");
    }
    if results.lines_truncated {
        notes.push("过长的行已截断");
    }
    (!notes.is_empty()).then(|| notes.join("；").into())
}

/// Parses the text `grep_tool::render_results` writes. Returns `None` when the text doesn't
/// have that shape, so the card falls back to showing it as is.
fn parse_results(text: &str, params: &GrepToolInput, include_details: bool) -> Option<GrepBody> {
    if text == "No matches found" {
        return Some(GrepBody::Empty("未找到匹配项".into()));
    }
    if let Some(offset) = text.strip_prefix("No more results at offset ") {
        return Some(GrepBody::Empty(
            format!("偏移 {offset} 之后没有更多结果").into(),
        ));
    }
    if text.starts_with("The first result does not fit") {
        return Some(GrepBody::Empty(
            "第一条结果就超出了输出上限，请缩小搜索路径".into(),
        ));
    }

    // Notices are one bracketed line after a blank line; a file block always has two or more lines.
    let (entries, notice) = match text.rsplit_once("\n\n") {
        Some((entries, notice))
            if notice.starts_with('[') && notice.ends_with(']') && !notice.contains('\n') =>
        {
            (entries, notice)
        }
        _ => (text, ""),
    };

    let mut results = GrepResults {
        files: Vec::new(),
        file_count: 0,
        total: 0,
        has_more: notice.contains("nextOffset="),
        lines_truncated: notice.contains("Long lines cropped"),
        output_full: notice.contains("budget reached") || notice.contains("limit reached"),
    };

    match params.output_mode {
        GrepOutputMode::Content => {
            let mut paths = HashSet::new();
            let matcher = if include_details {
                build_search_matcher(
                    std::slice::from_ref(&params.pattern),
                    &MatcherConfig {
                        case_insensitive: params.ignore_case,
                        fixed_string: params.literal,
                        ..MatcherConfig::default()
                    },
                )
                .ok()
            } else {
                None
            };
            for block in entries.split("\n\n") {
                let mut block_lines = block.split('\n');
                let path = block_lines.next()?;
                paths.insert(path);
                let mut lines = Vec::new();
                let mut read_ranges = Vec::new();
                let mut first_line = None;
                let mut match_count = 0;
                for line in block_lines {
                    if let Some(note) = line.strip_prefix(GREP_CHUNK_NOTE_PREFIX) {
                        if include_details
                            && let Some((range, _)) = note.split_once([',', ')'])
                            && range.starts_with('L')
                            && !read_ranges.contains(&range)
                        {
                            read_ranges.push(range);
                        }
                        continue;
                    }
                    let (prefix, text) = line.split_once(' ')?;
                    let (number, is_match) = if let Some(number) = prefix.strip_suffix(':') {
                        (number, true)
                    } else {
                        (prefix.strip_suffix('-')?, false)
                    };
                    let number = number.parse::<u32>().ok()?;
                    if is_match {
                        first_line.get_or_insert(number);
                        match_count += 1;
                    }
                    if include_details {
                        lines.push((number, text, is_match));
                    }
                }
                let first_line = first_line?;
                results.total += match_count;
                if include_details {
                    let mut file = GrepFile::new(path, Some(first_line), match_count);
                    if !read_ranges.is_empty() {
                        file.read_ranges = Some(read_ranges.join("、").into());
                    }
                    file.lines = Some(GrepLines::new(&lines, matcher.as_ref()));
                    results.files.push(file);
                }
            }
            results.file_count = paths.len();
        }
        mode @ (GrepOutputMode::FilesWithMatches | GrepOutputMode::Count) => {
            for line in entries.split('\n') {
                let (path, number) = line.rsplit_once(':')?;
                results.file_count += 1;
                let (first_line, count) = if mode == GrepOutputMode::Count {
                    let count = number.parse::<usize>().ok()?;
                    results.total += count;
                    (None, count)
                } else {
                    (Some(number.parse::<u32>().ok()?), 0)
                };
                if include_details {
                    results.files.push(GrepFile::new(path, first_line, count));
                }
            }
        }
    }

    Some(GrepBody::Results(results))
}

impl GrepFile {
    fn new(path: &str, first_line: Option<u32>, count: usize) -> Self {
        let (dir, file_name) = path.rsplit_once('/').unwrap_or(("", path));
        Self {
            path: path.to_string().into(),
            file_name: file_name.to_string().into(),
            dir: dir.to_string().into(),
            read_ranges: None,
            first_line,
            count,
            lines: None,
        }
    }
}

impl GrepLines {
    fn new(lines: &[(u32, &str, bool)], matcher: Option<&SearchMatcher>) -> Self {
        // Every chunk pads its line numbers to the file's widest, so the gutters line up.
        let width = lines
            .iter()
            .map(|(number, ..)| *number)
            .max()
            .map_or(1, |number| number.to_string().len());
        Self {
            chunks: lines
                .chunks(CHUNK_LINES)
                .map(|chunk| GrepChunk::new(chunk, width, matcher))
                .collect(),
            line_count: lines.len(),
        }
    }

    pub fn line_count(&self) -> usize {
        self.line_count
    }

    fn highlight(&self, language: &Arc<Language>) {
        for chunk in &self.chunks {
            chunk.highlight(language);
        }
    }

    /// Builds the chunks holding the lines in `visible`; spacers of the same height stand in
    /// for the rest, so the block always has its full height of `line_count` lines. Clicking a
    /// line calls `on_click` with its line number.
    pub fn render(
        &self,
        file_ix: usize,
        visible: Range<usize>,
        line_height: Pixels,
        text_style: &TextStyle,
        on_click: impl Fn(u32, &mut Window, &mut App) + 'static,
        cx: &App,
    ) -> AnyElement {
        let colors = cx.theme().colors();
        let chunks = if visible.is_empty() {
            0..0
        } else {
            visible.start / CHUNK_LINES..visible.end.div_ceil(CHUNK_LINES).min(self.chunks.len())
        };
        let lines_before = (chunks.start * CHUNK_LINES).min(self.line_count);
        let lines_shown = (chunks.end * CHUNK_LINES).min(self.line_count) - lines_before;
        let lines_after = self.line_count - lines_before - lines_shown;
        let spacer = |lines: usize| div().flex_none().h(line_height * lines as f32);

        let mut gutter_style = text_style.clone();
        gutter_style.color = colors.editor_line_number;
        let gutters = self.chunks[chunks.clone()].iter().map(|chunk| {
            StyledText::new(chunk.gutter.clone())
                .with_runs(vec![gutter_style.to_run(chunk.gutter.len())])
        });

        let on_click: Rc<dyn Fn(u32, &mut Window, &mut App)> = Rc::new(on_click);
        let codes = self.chunks[chunks.clone()]
            .iter()
            .zip(chunks.clone())
            .map(|(chunk, chunk_ix)| chunk.render_code(chunk_ix, text_style, on_click.clone(), cx));

        let background = colors.editor_background;
        // Text runs carry the font but not its size or line height, which come from the
        // container's text style.
        h_flex()
            .relative()
            .items_start()
            .w_full()
            .min_w_0()
            .whitespace_nowrap()
            .text_size(text_style.font_size)
            .line_height(text_style.line_height)
            .child(
                v_flex()
                    .flex_none()
                    .pr_3()
                    .child(spacer(lines_before))
                    .children(gutters)
                    .child(spacer(lines_after)),
            )
            // A flex scroller whose child keeps its natural width, so long lines scroll
            // sideways while vertical wheel events reach the thread.
            .child(
                div()
                    .id(("grep-file-lines-scroll", file_ix))
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .overflow_x_scroll()
                    .restrict_scroll_to_axis()
                    .child(
                        v_flex()
                            .flex_none()
                            .pr_6()
                            .child(spacer(lines_before))
                            .children(codes)
                            .child(spacer(lines_after)),
                    ),
            )
            // Long lines fade out at the card's edge instead of being cut off.
            .child(
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .h_full()
                    .w_6()
                    .bg(linear_gradient(
                        90.,
                        linear_color_stop(background, 1.),
                        linear_color_stop(background.opacity(0.), 0.),
                    )),
            )
            .into_any_element()
    }
}

impl GrepChunk {
    /// Leading indentation is dropped, as search result lists do, and match ranges found in the
    /// original line are shifted to match.
    fn new(lines: &[(u32, &str, bool)], width: usize, matcher: Option<&SearchMatcher>) -> Self {
        let mut gutter = String::new();
        let mut code = String::new();
        let mut highlights = Vec::new();
        let mut line_ranges = Vec::with_capacity(lines.len());
        for (ix, &(number, text, is_match)) in lines.iter().enumerate() {
            if ix > 0 {
                gutter.push('\n');
                code.push('\n');
            }
            // Writes to a `String` are infallible.
            let _ = write!(gutter, "{number:>width$}");
            if !is_match {
                gutter.push('-');
            }
            let trimmed = text.trim_start();
            let indent = text.len() - trimmed.len();
            let start = code.len();
            code.push_str(trimmed);
            if is_match && let Some(matcher) = matcher {
                for (span_start, span_end) in matcher.find_spans(text).unwrap_or_default() {
                    let span_start = span_start.max(indent);
                    if span_end > span_start {
                        highlights.push(start + span_start - indent..start + span_end - indent);
                    }
                }
            }
            line_ranges.push(start..code.len());
        }
        Self {
            gutter: gutter.into(),
            code: code.into(),
            matches: highlights,
            line_ranges,
            line_numbers: lines.iter().map(|(number, ..)| *number).collect(),
            syntax: OnceLock::new(),
            styled: Mutex::new(None),
        }
    }

    /// Each line is parsed on its own: they are fragments of a file, so an unclosed string or
    /// comment on one line must not color the lines after it.
    fn highlight(&self, language: &Arc<Language>) {
        let mut syntax = Vec::new();
        for range in &self.line_ranges {
            let line = &self.code[range.clone()];
            syntax.extend(
                language
                    .highlight_text(line, 0..line.len())
                    .map(|(highlight, id)| {
                        (
                            range.start + highlight.start..range.start + highlight.end,
                            id,
                        )
                    }),
            );
        }
        self.syntax.set(syntax).ok();
    }

    fn render_code(
        &self,
        chunk_ix: usize,
        text_style: &TextStyle,
        on_click: Rc<dyn Fn(u32, &mut Window, &mut App)>,
        cx: &App,
    ) -> AnyElement {
        let has_syntax = self.syntax.get().is_some();
        let mut code_style = text_style.clone();
        if has_syntax {
            // Colored code reads at full strength, as in the editor.
            code_style.color = cx.theme().colors().editor_foreground;
        }
        let highlights = self.styled_highlights(has_syntax, cx);
        let code = StyledText::new(self.code.clone())
            .with_default_highlights(&code_style, highlights.iter().cloned());
        let line_numbers = self.line_numbers.clone();
        InteractiveText::new(("grep-chunk-lines", chunk_ix), code)
            .on_click(self.line_ranges.clone(), move |ix, window, cx| {
                on_click(line_numbers[ix], window, cx)
            })
            .into_any_element()
    }

    /// Merging and styling sorts every highlight endpoint, so it's done once per theme, and
    /// again when syntax highlights arrive, rather than every frame.
    fn styled_highlights(
        &self,
        has_syntax: bool,
        cx: &App,
    ) -> Arc<[(Range<usize>, HighlightStyle)]> {
        let theme = cx.theme();
        let mut styled = self.styled.lock();
        if let Some(styled) = styled.as_ref()
            && styled.has_syntax == has_syntax
            && Arc::ptr_eq(&styled.theme, theme)
        {
            return styled.highlights.clone();
        }

        // A light accent tint reads as a highlight on any theme, where the theme's search match
        // background is a heavy gray block in dark themes. Matches keep their syntax color.
        let match_style = HighlightStyle {
            background_color: Some(theme.colors().text_accent.opacity(0.13)),
            font_weight: Some(gpui::FontWeight::MEDIUM),
            ..HighlightStyle::default()
        };
        let syntax_theme = theme.syntax();
        let syntax = self
            .syntax
            .get()
            .into_iter()
            .flatten()
            .filter_map(|(range, id)| Some((range.clone(), syntax_theme.get(*id).cloned()?)));
        let matches = self
            .matches
            .iter()
            .map(|range| (range.clone(), match_style));
        let highlights: Arc<[_]> = combine_highlights(syntax, matches).collect();
        *styled = Some(StyledHighlights {
            theme: theme.clone(),
            has_syntax,
            highlights: highlights.clone(),
        });
        highlights
    }
}
