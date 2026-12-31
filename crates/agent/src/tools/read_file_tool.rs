use super::deserialize_maybe_stringified;
use action_log::ActionLog;
use agent_client_protocol::v2::schema as acp;
use agent_settings::AgentSettings;
use anyhow::{Context as _, Result, anyhow};
use collections::HashMap;
use futures::FutureExt as _;
use gpui::{App, AppContext as _, AsyncApp, Entity, SharedString, Task};
use language::LineEnding;
use language_model::{LanguageModelImage, LanguageModelImageExt, LanguageModelToolResultContent};
use project::{Project, WorktreeSettings, image_store};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::Settings;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use util::markdown::{MarkdownCodeBlock, MarkdownInlineCode};
use util::rel_path::RelPath;

fn tool_content_err(e: impl std::fmt::Display) -> LanguageModelToolResultContent {
    LanguageModelToolResultContent::from(e.to_string())
}

pub(super) fn file_not_found(path: &str) -> LanguageModelToolResultContent {
    format!("{path} 未找到").into()
}

/// Resolves the optional `start_line` / `end_line` inputs from the tool schema
/// to a concrete 1-indexed, inclusive `(start, end)` line range:
///
/// - `start` defaults to 1 and is clamped to `>= 1` (the model occasionally passes
///   `0` despite instructions to be 1-indexed).
/// - `end` defaults to `u32::MAX` and is clamped to `>= start`, so callers always
///   read at least one line even when the model passes `end < start`.
///
/// Callers translate this 1-indexed inclusive range to whichever coordinate
/// system their slicing API wants (e.g. 0-indexed exclusive row ranges for
/// `Buffer::text_for_range`).
fn resolve_line_range(start_line: Option<u32>, end_line: Option<u32>) -> (u32, u32) {
    let start = start_line.unwrap_or(1).max(1);
    let end = end_line.unwrap_or(u32::MAX).max(start);
    (start, end)
}

/// Maximum number of characters displayed per line before truncating.
/// Lines exceeding this limit are truncated with [`LINE_TRUNCATION_MARKER`]
/// to prevent minified assets, source maps, or long data rows from overflowing
/// the model's context window.
const MAX_LINE_LEN: usize = 2000;

/// Marker appended to lines that exceed [`MAX_LINE_LEN`].
const LINE_TRUNCATION_MARKER: &str =
    const_format::formatcp!("... (line truncated to {MAX_LINE_LEN} chars)");

fn numbered_line(row: &str) -> Option<(usize, &str)> {
    let (number, text) = row.split_once('\t')?;
    Some((number.parse().ok()?, text))
}

// Only numbered, complete lines count as read; a page may end before the requested range does.
pub(super) fn complete_read_lines(output: &str) -> impl Iterator<Item = (usize, &str)> {
    output
        .lines()
        .filter_map(numbered_line)
        .filter(|(_, text)| !text.ends_with(LINE_TRUNCATION_MARKER))
}

// The independent reviewer cannot recover lines omitted from the executor's context.
pub(crate) fn complete_review_range(output: &str) -> Option<(usize, usize)> {
    let mut lines = output.lines();
    let (first, text) = numbered_line(lines.next()?)?;
    if text.ends_with(LINE_TRUNCATION_MARKER) { return None; }
    let mut last = first;
    for line in lines {
        let (number, text) = numbered_line(line)?;
        if last.checked_add(1)? != number || text.ends_with(LINE_TRUNCATION_MARKER) { return None; }
        last = number;
    }
    Some((first, last))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ReadState {
    New,
    InContext,
    Truncated,
}

pub(super) struct ReadRun<'a> {
    pub start: usize,
    pub end: usize,
    pub state: ReadState,
    pub source: &'a str,
}

pub(super) fn read_runs<'a>(text: &'a str, previous: &[Arc<str>]) -> (Vec<ReadRun<'a>>, &'a str) {
    let seen = previous
        .iter()
        .flat_map(|output| complete_read_lines(output))
        .collect::<HashMap<_, _>>();
    let mut runs: Vec<ReadRun<'a>> = Vec::new();
    let mut offset = 0;
    let mut run_start = 0;
    for row in text.split_inclusive('\n') {
        let Some((number, code)) = numbered_line(row.trim_end_matches('\n')) else {
            break;
        };
        let state = if code.ends_with(LINE_TRUNCATION_MARKER) {
            ReadState::Truncated
        } else if seen.get(&number).copied() == Some(code) {
            ReadState::InContext
        } else {
            ReadState::New
        };
        if let Some(run) = runs.last_mut()
            && run.end + 1 == number
            && run.state == state
        {
            run.end = number;
            run.source = &text[run_start..offset + row.len()];
        } else {
            run_start = offset;
            runs.push(ReadRun {
                start: number,
                end: number,
                state,
                source: row,
            });
        }
        offset += row.len();
    }
    (runs, &text[offset..])
}

/// Most file content `read_file` returns per call, roughly 20k tokens of source code.
/// Larger files and longer line ranges return a page of this size that ends with a note
/// on where to continue, so a single read can't flood the context.
pub(crate) const MAX_READ_BYTES: usize = 64 * 1024;

/// Prefixes each line of `text` with its line number and a single tab, followed
/// by the line's original content (including its trailing newline if present).
/// Numbering starts at `start_line`. The number isn't padded, because padding
/// costs the model input tokens on every line.
///
/// This format matches what the model expects in the edit tool, where the
/// line number prefix is `line number + tab` and everything after the tab is
/// the actual file content to match.
fn format_with_line_numbers(text: &str, start_line: u32) -> String {
    if text.is_empty() {
        return String::new();
    }

    let mut output = String::with_capacity(text.len() + text.len() / 4);
    write_lines_numbered(&mut output, std::iter::once(text), start_line);
    output
}

fn append_line_segment(
    output: &mut String,
    segment: &str,
    current_line_chars: &mut usize,
    line_truncated: &mut bool,
) {
    if *line_truncated {
        return;
    }

    let remaining = MAX_LINE_LEN.saturating_sub(*current_line_chars);
    match segment.char_indices().nth(remaining) {
        Some((byte_idx, _)) => {
            output.push_str(&segment[..byte_idx]);
            output.push_str(LINE_TRUNCATION_MARKER);
            *line_truncated = true;
        }
        None => {
            output.push_str(segment);
            *current_line_chars += segment.chars().count();
        }
    }
}

/// Streams line-numbered output directly into `output` from an
/// iterator of string slices. Chunks do not need to align to line boundaries:
/// a single chunk may contain multiple newlines, span multiple lines, or end
/// mid-line. This lets callers consume `Buffer::text_for_range`'s `Chunks`
/// iterator without materializing the unnumbered text first.
///
/// Lines longer than [`MAX_LINE_LEN`] are capped and suffixed with [`LINE_TRUNCATION_MARKER`].
fn write_lines_numbered<'a>(
    output: &mut String,
    chunks: impl IntoIterator<Item = &'a str>,
    start_line: u32,
) {
    write_lines_numbered_within(output, chunks, start_line, usize::MAX);
}

/// Like [`write_lines_numbered`], but stops before the first line that would take the
/// written file content (line-number prefixes excluded) past `max_content_bytes`, and
/// returns that line's number. The first line is always written, so a caller paging
/// through a file always makes progress.
fn write_lines_numbered_within<'a>(
    output: &mut String,
    chunks: impl IntoIterator<Item = &'a str>,
    start_line: u32,
    max_content_bytes: usize,
) -> Option<u32> {
    use std::fmt::Write as _;

    let mut line_number = start_line;
    let mut at_line_start = true;
    let mut current_line_chars = 0;
    let mut line_truncated = false;
    let content_start = output.len();
    let mut line_start = content_start;
    let mut prefix_bytes = 0;
    let over_budget = |output_len: usize, prefix_bytes: usize, line_number: u32| {
        line_number > start_line && output_len - content_start - prefix_bytes > max_content_bytes
    };

    for chunk in chunks {
        let mut rest = chunk;
        while !rest.is_empty() {
            if at_line_start {
                line_start = output.len();
                // Writes to a `String` are infallible, so the `Result` can be ignored.
                let _ = write!(output, "{line_number}\t");
                prefix_bytes += output.len() - line_start;
                at_line_start = false;
                current_line_chars = 0;
                line_truncated = false;
            }

            match rest.find('\n') {
                Some(nl) => {
                    let head = &rest[..nl];
                    let tail = &rest[nl + 1..];

                    append_line_segment(output, head, &mut current_line_chars, &mut line_truncated);
                    output.push('\n');

                    if over_budget(output.len(), prefix_bytes, line_number) {
                        output.truncate(line_start);
                        return Some(line_number);
                    }

                    line_number = line_number.saturating_add(1);
                    at_line_start = true;
                    current_line_chars = 0;
                    line_truncated = false;
                    rest = tail;
                }
                None => {
                    append_line_segment(output, rest, &mut current_line_chars, &mut line_truncated);
                    break;
                }
            }
        }
    }

    // A last line without a trailing newline is only complete once the chunks run out.
    if !at_line_start && over_budget(output.len(), prefix_bytes, line_number) {
        output.truncate(line_start);
        return Some(line_number);
    }
    None
}

struct StreamingLineAccumulator<'a> {
    start: u32,
    end: u32,
    remaining: &'a [[u32; 2]],
    output: String,
    line_number: u32,
    total_lines: u32,
    content_bytes: usize,
    next_line_after_budget: Option<u32>,
    in_line: bool,
    line_start_offset: usize,
    line_prefix_len: usize,
    current_line_chars: usize,
    line_truncated: bool,
}

impl<'a> StreamingLineAccumulator<'a> {
    fn new(start: u32, end: u32, remaining: &'a [[u32; 2]]) -> Self {
        Self {
            start,
            end,
            remaining,
            output: String::new(),
            line_number: 0,
            total_lines: 0,
            content_bytes: 0,
            next_line_after_budget: None,
            in_line: false,
            line_start_offset: 0,
            line_prefix_len: 0,
            current_line_chars: 0,
            line_truncated: false,
        }
    }

    fn begin_line_if_needed(&mut self) {
        use std::fmt::Write as _;

        if self.in_line {
            return;
        }
        self.in_line = true;
        self.line_number = self.line_number.saturating_add(1);
        self.total_lines = self.line_number;
        self.current_line_chars = 0;
        self.line_truncated = false;

        if self.next_line_after_budget.is_none()
            && self.line_number >= self.start
            && self.line_number <= self.end
        {
            self.line_start_offset = self.output.len();
            let _ = write!(self.output, "{}\t", self.line_number);
            self.line_prefix_len = self.output.len() - self.line_start_offset;
        }
    }

    fn push_segment(&mut self, segment: &str) {
        if segment.is_empty() {
            return;
        }
        self.begin_line_if_needed();
        if self.next_line_after_budget.is_none()
            && self.line_number >= self.start
            && self.line_number <= self.end
        {
            append_line_segment(
                &mut self.output,
                segment,
                &mut self.current_line_chars,
                &mut self.line_truncated,
            );
        }
    }

    fn finish_line(&mut self, has_newline: bool) {
        if !self.in_line {
            if !has_newline {
                return;
            }
            self.begin_line_if_needed();
        }
        self.in_line = false;

        if self.next_line_after_budget.is_some()
            || self.line_number < self.start
            || self.line_number > self.end
        {
            return;
        }

        if has_newline {
            self.output.push('\n');
        }
        let added_content_bytes = self.output.len() - self.line_start_offset - self.line_prefix_len;
        if self.content_bytes + added_content_bytes > MAX_READ_BYTES {
            self.output.truncate(self.line_start_offset);
            self.next_line_after_budget = Some(self.line_number);
            return;
        }
        self.content_bytes += added_content_bytes;
        if self.line_number == self.end
            && let Some((&[start, end], remaining)) = self.remaining.split_first()
        {
            self.start = start;
            self.end = end;
            self.remaining = remaining;
        }
    }

    fn reached_requested_end(&self) -> bool {
        self.next_line_after_budget.is_none() && !self.in_line && self.line_number >= self.end
    }
}

/// Streams a UTF-8 file in fixed 32 KiB chunks. All requested ranges share one
/// [`MAX_READ_BYTES`] content budget and retain the original line numbers.
///
/// Using fixed-size chunk reads prevents unbounded memory allocation on minified single-line
/// or CR-only files while matching Zed's previous `Buffer`-backed behavior:
/// - Strips a leading UTF-8 BOM (`\u{FEFF}`)
/// - Normalizes `\r\n` and standalone `\r` line endings to `\n`
/// - Truncates lines longer than [`MAX_LINE_LEN`] characters
/// - Appends a `[Partial view: ...]` note when stopped early by [`MAX_READ_BYTES`]
pub(super) fn read_line_range_from_reader(
    mut reader: impl Read,
    start_line: Option<u32>,
    end_line: Option<u32>,
    ranges: &[[u32; 2]],
) -> Result<String> {
    const CHUNK_SIZE: usize = 32 * 1024;

    let (start, end) = resolve_line_range(start_line, end_line);
    let mut acc = match ranges.split_first() {
        Some((&[first, last], rest)) => StreamingLineAccumulator::new(first, last, rest),
        None => StreamingLineAccumulator::new(start, end, &[]),
    };

    let mut read_buf = [0u8; CHUNK_SIZE];
    let mut pending_utf8 = Vec::with_capacity(4);
    let mut at_file_start = true;
    let mut pending_cr = false;

    loop {
        let bytes_read = reader.read(&mut read_buf)?;
        if bytes_read == 0 {
            if !pending_utf8.is_empty() {
                anyhow::bail!("File is not valid UTF-8");
            }
            if pending_cr {
                acc.finish_line(true);
            } else {
                acc.finish_line(false);
            }
            break;
        }

        if acc.next_line_after_budget.is_some() {
            // Fast path: count remaining line endings in fixed 32 KiB chunks without allocating strings.
            let mut saw_any_after_last_nl = acc.in_line;
            acc.in_line = false;
            let mut slice = &read_buf[..bytes_read];
            loop {
                let mut idx = 0;
                if pending_cr {
                    if slice.first() == Some(&b'\n') {
                        idx = 1;
                    }
                    acc.total_lines = acc.total_lines.saturating_add(1);
                    saw_any_after_last_nl = false;
                    pending_cr = false;
                }
                while idx < slice.len() {
                    match slice[idx] {
                        b'\n' => {
                            acc.total_lines = acc.total_lines.saturating_add(1);
                            saw_any_after_last_nl = false;
                            idx += 1;
                        }
                        b'\r' => {
                            if idx + 1 < slice.len() {
                                if slice[idx + 1] == b'\n' {
                                    idx += 2;
                                } else {
                                    idx += 1;
                                }
                                acc.total_lines = acc.total_lines.saturating_add(1);
                                saw_any_after_last_nl = false;
                            } else {
                                pending_cr = true;
                                saw_any_after_last_nl = false;
                                idx += 1;
                            }
                        }
                        _ => {
                            saw_any_after_last_nl = true;
                            idx += 1;
                        }
                    }
                }
                let next_read = reader.read(&mut read_buf)?;
                if next_read == 0 {
                    if pending_cr || saw_any_after_last_nl {
                        acc.total_lines = acc.total_lines.saturating_add(1);
                    }
                    break;
                }
                slice = &read_buf[..next_read];
            }
            break;
        }

        let mut combined;
        let bytes: &[u8] = if pending_utf8.is_empty() {
            &read_buf[..bytes_read]
        } else {
            combined = std::mem::take(&mut pending_utf8);
            combined.extend_from_slice(&read_buf[..bytes_read]);
            &combined
        };

        let mut valid_slice = match std::str::from_utf8(bytes) {
            Ok(valid) => valid,
            Err(err) => {
                if err.error_len().is_some() {
                    anyhow::bail!("File is not valid UTF-8");
                }
                let valid_up_to = err.valid_up_to();
                pending_utf8.extend_from_slice(&bytes[valid_up_to..]);
                std::str::from_utf8(&bytes[..valid_up_to]).context("File is not valid UTF-8")?
            }
        };

        if at_file_start && !valid_slice.is_empty() {
            at_file_start = false;
            if let Some(stripped) = valid_slice.strip_prefix('\u{FEFF}') {
                valid_slice = stripped;
            }
        }

        let mut rest = valid_slice;
        if pending_cr {
            pending_cr = false;
            acc.finish_line(true);
            if let Some(after_lf) = rest.strip_prefix('\n') {
                rest = after_lf;
            }
            if acc.reached_requested_end() {
                break;
            }
        }

        while !rest.is_empty() {
            if acc.next_line_after_budget.is_some() {
                if !ranges.is_empty() {
                    break;
                }
                // Hand off the unconsumed remainder of this chunk to the fast line-count path.
                let mut saw_any_after_last_nl = acc.in_line;
                acc.in_line = false;
                let mut slice = rest.as_bytes();
                loop {
                    let mut idx = 0;
                    if pending_cr {
                        if slice.first() == Some(&b'\n') {
                            idx = 1;
                        }
                        acc.total_lines = acc.total_lines.saturating_add(1);
                        saw_any_after_last_nl = false;
                        pending_cr = false;
                    }
                    while idx < slice.len() {
                        match slice[idx] {
                            b'\n' => {
                                acc.total_lines = acc.total_lines.saturating_add(1);
                                saw_any_after_last_nl = false;
                                idx += 1;
                            }
                            b'\r' => {
                                if idx + 1 < slice.len() {
                                    if slice[idx + 1] == b'\n' {
                                        idx += 2;
                                    } else {
                                        idx += 1;
                                    }
                                    acc.total_lines = acc.total_lines.saturating_add(1);
                                    saw_any_after_last_nl = false;
                                } else {
                                    pending_cr = true;
                                    saw_any_after_last_nl = false;
                                    idx += 1;
                                }
                            }
                            _ => {
                                saw_any_after_last_nl = true;
                                idx += 1;
                            }
                        }
                    }
                    let next_read = reader.read(&mut read_buf)?;
                    if next_read == 0 {
                        if pending_cr || saw_any_after_last_nl {
                            acc.total_lines = acc.total_lines.saturating_add(1);
                        }
                        break;
                    }
                    slice = &read_buf[..next_read];
                }
                break;
            }

            if let Some(pos) = rest.find(['\n', '\r']) {
                let (segment, tail) = rest.split_at(pos);
                acc.push_segment(segment);
                let tail_bytes = tail.as_bytes();
                if tail_bytes[0] == b'\n' {
                    acc.finish_line(true);
                    rest = &tail[1..];
                } else if tail_bytes.len() == 1 {
                    pending_cr = true;
                    rest = "";
                } else if tail_bytes[1] == b'\n' {
                    acc.finish_line(true);
                    rest = &tail[2..];
                } else {
                    acc.finish_line(true);
                    rest = &tail[1..];
                }
                if acc.reached_requested_end() {
                    break;
                }
            } else {
                acc.push_segment(rest);
                rest = "";
            }
        }

        if acc.reached_requested_end() || acc.next_line_after_budget.is_some() {
            break;
        }
    }

    if let Some(next_line) = acc.next_line_after_budget {
        if !ranges.is_empty() {
            let mut remaining = vec![[next_line, acc.end]];
            remaining.extend_from_slice(acc.remaining);
            acc.output.push_str(&format!(
                "[Partial view: 64 KiB content limit. Continue with ranges: {}]",
                serde_json::to_string(&remaining)?,
            ));
            return Ok(acc.output);
        }
        acc.output.push_str(&format!(
            "[Partial view: showing lines {start}-{last_line} of {total_lines}. read_file returns at most {max_kib} KiB of file content per call. To continue, call read_file with start_line: {next_line}",
            last_line = next_line - 1,
            total_lines = acc.total_lines,
            max_kib = MAX_READ_BYTES / 1024,
        ));
        if let Some(end) = end_line {
            acc.output.push_str(&format!(" and end_line: {end}"));
        }
        acc.output
            .push_str(", or use grep to find a specific section.]");
    }

    Ok(acc.output)
}

/// Authorizes a read outside the project without creating an invisible worktree.
async fn authorize_external_read(
    abs_path: &Path,
    requested_path: &str,
    resolved_path: &str,
    fs: &dyn fs::Fs,
    event_stream: &ToolCallEventStream,
    cx: &mut AsyncApp,
) -> Result<fs::Metadata> {
    let metadata = fs
        .metadata(abs_path)
        .await?
        .with_context(|| format!("{requested_path} not found"))?;
    anyhow::ensure!(
        !metadata.is_dir,
        "{requested_path} 是一个目录,不是文件。请使用 terminal 工具来探索目录内容。"
    );

    let authorize = cx.update(|cx| {
        // Worktree-relative private_files patterns can only see the file name here.
        let is_private = abs_path
            .file_name()
            .and_then(|file_name| file_name.to_str())
            .and_then(|file_name| RelPath::from_unix_str(file_name).ok())
            .is_some_and(|file_name| WorktreeSettings::get_global(cx).is_path_private(file_name));
        anyhow::ensure!(
            !is_private,
            "Cannot read file because its path matches the global `private_files` setting: {requested_path}"
        );

        let settings = AgentSettings::get_global(cx);
        match crate::most_restrictive(
            decide_permission_for_path(ReadFileTool::NAME, requested_path, settings),
            decide_permission_for_path(ReadFileTool::NAME, resolved_path, settings),
        ) {
            ToolPermissionDecision::Allow => Ok(None),
            ToolPermissionDecision::Deny(reason) => Err(anyhow!(reason)),
            ToolPermissionDecision::Confirm => {
                let context = ToolPermissionContext::new(
                    ReadFileTool::NAME,
                    vec![requested_path.to_string()],
                );
                let title = format!("Read {}", MarkdownInlineCode(requested_path));
                Ok(Some(if requested_path == resolved_path {
                    event_stream.authorize(title, context, cx)
                } else {
                    event_stream.authorize_always_prompt(title, context, cx)
                }))
            }
        }
    })?;
    if let Some(authorize) = authorize {
        authorize.await?;
    }

    Ok(metadata)
}

/// Read a file under the global skills directory directly via the filesystem,
/// bypassing project/worktree resolution. Used for skill resources that live
/// outside any worktree.
///
/// Skill resources are expected to be plain text (Markdown, scripts, configs).
/// Image rendering and the action log are intentionally not exercised here —
/// those are project concerns.
fn read_global_skill_file(
    canonical_path: &Path,
    mut content: String,
    input: &ReadFileToolInput,
    event_stream: &ToolCallEventStream,
) -> Result<LanguageModelToolResultContent, LanguageModelToolResultContent> {
    event_stream.update_fields(|update| {
        update.locations(vec![
            acp::ToolCallLocation::new(canonical_path.to_path_buf()).line(input.first_line()),
        ])
    });
    if let Some(ranges) = &input.ranges {
        let result = read_line_range_from_reader(content.as_bytes(), None, None, ranges)
            .map_err(tool_content_err)?;
        input.publish_text(&result, event_stream);
        return Ok(result.into());
    }
    let (start_line, end_line) = (input.start_line, input.end_line);
    // Match the buffer that edit_file opens, which drops the BOM and normalizes line endings,
    // so this output can be copied verbatim into old_text and line anchors.
    if content.starts_with('\u{FEFF}') {
        content.remove(0);
    }
    LineEnding::normalize(&mut content);

    let (raw_text, first_line_number) = if start_line.is_some() || end_line.is_some() {
        // `split_inclusive` keeps each line's terminator attached, so the trailing
        // newline of the last returned line is preserved — matching
        // `Buffer::text_for_range` in the buffer-backed path.
        let (start, end) = resolve_line_range(start_line, end_line);
        let lines: Vec<&str> = content.split_inclusive('\n').collect();
        let start_idx = (start as usize).saturating_sub(1).min(lines.len());
        let end_idx = (end as usize).min(lines.len()).max(start_idx);
        (lines[start_idx..end_idx].concat(), start)
    } else {
        (content, 1)
    };

    let result_text = format_with_line_numbers(&raw_text, first_line_number);

    input.publish_text(&result_text, event_stream);

    Ok(result_text.into())
}

use super::tool_permissions::{
    ResolvedProjectPath, authorize_symlink_access, canonicalize_worktree_roots,
    normalize_windows_tool_path, resolve_external_path, resolve_project_path,
};
use crate::{
    AgentTool, GlobalSkillFiles, ToolCallEventStream, ToolInput, ToolPermissionContext,
    ToolPermissionDecision, decide_permission_for_path,
};

/// Reads the content of the given file in the project.
///
/// - Never attempt to read a path that hasn't been previously mentioned.
/// - If you know the file but not the location, use a targeted grep instead of scanning the file with broad reads.
/// - Read the smallest relevant range (`start_line`, `end_line`). For separate sections of one file, use `ranges` in one call. Never pad or round the bounds.
/// - Reuse unchanged lines already in context, including numbered source from `low_cost_code_search`. `[IN_CONTEXT]` marks lines identical to earlier visible source. Read only missing control flow or dependencies. Omit both bounds only when you need the whole file.
/// - All ranges share a 64 KiB content budget. A partial view gives the next `start_line` or remaining `ranges`.
/// - Lines longer than 2000 characters are truncated with `... (line truncated to 2000 chars)`.
///   Use `terminal` to inspect the full content of very long lines.
/// - This tool supports reading image files. Supported formats: PNG, JPEG, WebP, GIF, BMP, TIFF.
///   Image files are returned as visual content that you can analyze directly.
///
/// Files outside the project can be read with an absolute or `~`-prefixed path.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ReadFileToolInput {
    /// The path of the file to read.
    ///
    /// For files in the project, the first component of the path should always be a root directory in the project. For files outside the project, use an absolute or `~`-prefixed path. On Windows, Git Bash paths such as `/c/project/file.txt` are also supported.
    ///
    /// <example>
    /// If the project has the following root directories:
    ///
    /// - /a/b/directory1
    /// - /c/d/directory2
    ///
    /// If you want to access `file.txt` in `directory1`, you should use the path `directory1/file.txt`.
    /// If you want to access `file.txt` in `directory2`, you should use the path `directory2/file.txt`.
    /// </example>
    ///
    /// <example>
    /// `~/.agents/skills/my-skill/SKILL.md`
    /// </example>
    pub path: String,
    /// Optional line number to start reading on (1-based index)
    #[serde(default, deserialize_with = "deserialize_maybe_stringified")]
    pub start_line: Option<u32>,
    /// Optional line number to end reading on (1-based index, inclusive)
    #[serde(default, deserialize_with = "deserialize_maybe_stringified")]
    pub end_line: Option<u32>,
    /// For separate text sections, pass 1–32 inclusive [start, end] pairs, e.g. [[5,8],[30,42]].
    /// Use positive line numbers and omit start_line and end_line. Lines return once in file order.
    #[serde(
        default,
        deserialize_with = "deserialize_maybe_stringified",
        skip_serializing_if = "Option::is_none"
    )]
    pub ranges: Option<Vec<[u32; 2]>>,
}

pub(crate) fn merge_ranges(ranges: &mut Vec<[u32; 2]>) {
    ranges.sort_unstable();
    ranges.dedup_by(|[start, end], [_, previous_end]| {
        if *start > previous_end.saturating_add(1) {
            return false;
        }
        *previous_end = (*previous_end).max(*end);
        true
    });
}

impl ReadFileToolInput {
    pub(super) fn normalize_ranges(&mut self) -> Result<()> {
        let Some(ranges) = &mut self.ranges else {
            return Ok(());
        };
        anyhow::ensure!(
            self.start_line.is_none() && self.end_line.is_none(),
            "Use either ranges or start_line/end_line, not both"
        );
        anyhow::ensure!((1..=32).contains(&ranges.len()), "Expected 1–32 ranges");
        anyhow::ensure!(
            ranges.iter().all(|[start, end]| *start > 0 && start <= end),
            "Each range must be [start, end] with 1 <= start <= end"
        );
        merge_ranges(ranges);
        Ok(())
    }

    fn first_line(&self) -> Option<u32> {
        self.ranges
            .as_ref()
            .and_then(|ranges| ranges.first())
            .map(|[start, _]| *start)
            .or_else(|| self.start_line.map(|line| line.max(1)))
    }

    fn publish_text(&self, mut text: &str, event_stream: &ToolCallEventStream) {
        let block = |text: &str| -> acp::ToolCallContent {
            MarkdownCodeBlock {
                tag: &self.path,
                text,
            }
            .to_string()
            .into()
        };
        let mut content = Vec::new();
        // The UI's numbered code blocks require consecutive lines.
        if let Some(ranges) = &self.ranges {
            for [start, _] in ranges.iter().skip(1) {
                let Some(offset) = text.find(&format!("\n{start}\t")) else {
                    break;
                };
                let (section, rest) = text.split_at(offset + 1);
                content.push(block(section));
                text = rest;
            }
        }
        content.push(block(text));
        event_stream.update_fields(|update| update.content(content));
    }
}

pub struct ReadFileTool {
    project: Entity<Project>,
    action_log: Entity<ActionLog>,
    publish: bool,
}

impl ReadFileTool {
    pub fn new(
        project: Entity<Project>,
        action_log: Entity<ActionLog>,
        _update_agent_location: bool,
    ) -> Self {
        Self {
            project,
            action_log,
            publish: true,
        }
    }

    pub(crate) fn observed_ranges(text: &str) -> Vec<[u32; 2]> {
        let mut ranges = Vec::<[u32; 2]>::new();
        for (number, _) in complete_read_lines(text) {
            let Ok(line) = u32::try_from(number) else { continue };
            if let Some([_, end]) = ranges.last_mut() && end.checked_add(1) == Some(line) {
                *end = line;
            } else {
                ranges.push([line, line]);
            }
        }
        ranges
    }

    pub(crate) fn complete_ranges(text: &str) -> Option<Vec<[usize; 2]>> {
        let (runs, notice) = read_runs(text, &[]);
        if !notice.is_empty()
            || runs.is_empty()
            || runs.iter().any(|run| run.state != ReadState::New)
        {
            return None;
        }
        Some(runs.into_iter().map(|run| [run.start, run.end]).collect())
    }

    pub(crate) fn incremental_text(text: &str, previous: &[Arc<str>]) -> Option<String> {
        if previous.is_empty() {
            return None;
        }
        let (runs, notice) = read_runs(text, previous);
        if !runs.iter().any(|run| run.state == ReadState::InContext) {
            return None;
        }
        let mut output = String::new();
        for run in runs {
            if run.state == ReadState::InContext {
                output.push_str(&format!("[IN_CONTEXT] L{}-{}\n", run.start, run.end));
            } else {
                output.push_str(run.source);
            }
        }
        output.push_str(notice);
        Some(output)
    }

    pub(super) fn for_context(project: Entity<Project>, action_log: Entity<ActionLog>) -> Self {
        Self {
            project,
            action_log,
            publish: false,
        }
    }
}

impl AgentTool for ReadFileTool {
    type Input = ReadFileToolInput;
    type Output = LanguageModelToolResultContent;

    const NAME: &'static str = "read_file";

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Read
    }

    fn retains_raw_output_in_ui() -> bool {
        false
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        cx: &mut App,
    ) -> SharedString {
        let Ok(mut input) = input else {
            return "Read".into();
        };
        if input.normalize_ranges().is_err() {
            return "Read".into();
        }
        let project = self.project.read(cx);
        let native_path = normalize_windows_tool_path(&input.path, project.path_style(cx));
        let resolved_path = native_path.as_deref().unwrap_or(&input.path);
        let path = project
            .find_project_path(resolved_path, cx)
            .and_then(|project_path| project.short_full_path_for_project_path(&project_path, cx))
            .or_else(|| {
                resolve_external_path(project, Path::new(resolved_path), cx)
                    .map(|_| input.path.clone())
            });
        let Some(path) = path else {
            return "Read".into();
        };
        if let Some(ranges) = &input.ranges {
            let label = ranges
                .iter()
                .map(|[start, end]| format!("L{start}-{end}"))
                .collect::<Vec<_>>()
                .join(", ");
            return format!("Read `{path}` {label}").into();
        }
        match (input.start_line, input.end_line) {
            (Some(start), Some(end)) => {
                format!("Read `{path}` L{}-{}", start, end,)
            }
            (Some(start), None) => {
                format!("Read `{path}` L{}", start)
            }
            _ => format!("Read `{path}`"),
        }
        .into()
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<LanguageModelToolResultContent, LanguageModelToolResultContent>> {
        let project = self.project.clone();
        let action_log = self.action_log.clone();
        cx.spawn(async move |cx| {
            let mut input = input.recv().await.map_err(tool_content_err)?;
            input.normalize_ranges().map_err(tool_content_err)?;
            if let Some(review) = &event_stream.review {
                review.authorize(Self::NAME, Some(&input.path), &project, &event_stream, cx).await.map_err(tool_content_err)?;
            }
            let fs = project.read_with(cx, |project, _cx| project.fs().clone());
            let native_path = project.read_with(cx, |project, cx| {
                normalize_windows_tool_path(&input.path, project.path_style(cx))
            });
            let resolved_path = native_path.as_deref().unwrap_or(&input.path);

            // Fast path: if the model passes a path that resolves under the
            // global skills directory, read it directly. Global skills live
            // outside any worktree, so the standard project-path machinery
            // would refuse them.
            let global_skill_files = cx.update(|cx| GlobalSkillFiles::for_project(&project, cx));
            if !event_stream.project_only && let Some(skill_path) = global_skill_files
                .resolve(Path::new(resolved_path), cx)
                .await
            {
                let content = global_skill_files
                    .load(&skill_path, cx)
                    .await
                    .map_err(tool_content_err)?;
                return read_global_skill_file(&skill_path, content, &input, &event_stream);
            }

            if !project.read_with(cx, |project, _| project.is_local()) {
                return Err(tool_content_err(
                    "The read_file tool is only available for local projects.",
                ));
            }

            let canonical_roots = canonicalize_worktree_roots(&project, &fs, cx).await;

            let external_path = project.read_with(cx, |project, cx| {
                resolve_external_path(project, Path::new(resolved_path), cx)
            });

            let (abs_path, metadata) = if let Some(external_path) = external_path {
                if event_stream.project_only {
                    return Err(tool_content_err("代码检索仅可读取项目内的文件"));
                }
                let metadata = authorize_external_read(
                    &external_path,
                    &input.path,
                    resolved_path,
                    fs.as_ref(),
                    &event_stream,
                    cx,
                )
                .await
                .map_err(tool_content_err)?;
                (external_path, metadata)
            } else {
                let (project_path, symlink_canonical_target) = project
                    .read_with(cx, |project, cx| {
                        let resolved =
                            resolve_project_path(project, resolved_path, &canonical_roots, cx)?;
                        anyhow::Ok(match resolved {
                            ResolvedProjectPath::Safe(path) => (path, None),
                            ResolvedProjectPath::SymlinkEscape {
                                project_path,
                                canonical_target,
                            } => (project_path, Some(canonical_target)),
                        })
                    })
                    .map_err(tool_content_err)?;

                let abs_path = project
                    .read_with(cx, |project, cx| project.absolute_path(&project_path, cx))
                    .ok_or_else(|| anyhow!("Failed to convert {} to absolute path", input.path))
                    .map_err(tool_content_err)?;

                if let Some(review) = &event_stream.review && !review.includes(project_path.worktree_id) {
                    return Err(tool_content_err("只能复核本轮协作目录"));
                }
                if let Some(binding) = event_stream.isolated_member() {
                    let member = binding.files();
                    let relative = project_path.path.as_unix_str().to_owned();
                    let path = abs_path.clone();
                    cx.background_spawn(async move { member.check(&relative, &path) }).await.map_err(tool_content_err)?;
                }
                // Check settings exclusions synchronously
                project
                    .read_with(cx, |_project, cx| {
                        let global_settings = WorktreeSettings::get_global(cx);
                        if global_settings.is_path_excluded(&project_path.path) {
                            anyhow::bail!(
                                "Cannot read file because its path matches the global `file_scan_exclusions` setting: {}",
                                input.path
                            );
                        }

                        if global_settings.is_path_private(&project_path.path) {
                            anyhow::bail!(
                                "Cannot read file because its path matches the global `private_files` setting: {}",
                                input.path
                            );
                        }

                        let worktree_settings =
                            WorktreeSettings::get(Some((&project_path).into()), cx);
                        if worktree_settings.is_path_excluded(&project_path.path) {
                            anyhow::bail!(
                                "Cannot read file because its path matches the worktree `file_scan_exclusions` setting: {}",
                                input.path
                            );
                        }

                        if worktree_settings.is_path_private(&project_path.path) {
                            anyhow::bail!(
                                "Cannot read file because its path matches the worktree `private_files` setting: {}",
                                input.path
                            );
                        }

                        anyhow::Ok(())
                    })
                    .map_err(tool_content_err)?;

                if fs.is_dir(&abs_path).await {
                    return Err(tool_content_err(format!(
                        "{} 是一个目录,不是文件。请使用 terminal 工具来探索目录内容。",
                        input.path
                    )));
                }

                if let Some(canonical_target) = &symlink_canonical_target {
                    if event_stream.project_only {
                        return Err(tool_content_err("代码检索不可读取指向项目外的符号链接"));
                    }
                    let authorize = cx.update(|cx| {
                        authorize_symlink_access(
                            Self::NAME,
                            &input.path,
                            canonical_target,
                            &event_stream,
                            cx,
                        )
                    });
                    authorize.await.map_err(tool_content_err)?;
                }

                let metadata = fs
                    .metadata(&abs_path)
                    .await
                    .map_err(tool_content_err)?
                    .ok_or_else(|| file_not_found(&input.path))?;
                (abs_path, metadata)
            };

            if self.publish {
                event_stream.update_fields(|update| {
                    update.locations(vec![
                        acp::ToolCallLocation::new(abs_path.clone()).line(input.first_line()),
                    ])
                });
            }

            if image_store::is_image_path(&abs_path) {
                if event_stream.project_only {
                    return Err(tool_content_err("代码检索仅支持文本文件"));
                }
                if input.ranges.is_some() {
                    return Err(tool_content_err("ranges is only supported for text files"));
                }
                let bytes = futures::select! {
                    result = fs.load_bytes(&abs_path).fuse() => result.map_err(tool_content_err)?,
                    _ = event_stream.cancelled_by_user().fuse() => {
                        return Err(tool_content_err("File read cancelled by user"));
                    }
                };
                let image = cx
                    .background_spawn(async move { image_store::load_gpui_image_from_bytes(bytes) })
                    .await
                    .map_err(tool_content_err)?;

                let language_model_image = cx
                    .update(|cx| LanguageModelImage::from_image(image, cx))
                    .await
                    .context("processing image")
                    .map_err(tool_content_err)?;

                event_stream.update_fields(|update| {
                    update.content(vec![
                        acp::ContentBlock::Image(acp::ImageContent::new(
                            language_model_image.source.clone(),
                            "image/png",
                        ))
                        .into(),
                    ])
                });

                return Ok(language_model_image.into());
            }

            let read_task = cx.background_spawn({
                let fs = fs.clone();
                let abs_path = abs_path.clone();
                let start_line = input.start_line;
                let end_line = input.end_line;
                let ranges = input.ranges.clone().unwrap_or_default();
                let review = event_stream.review.clone();
                async move {
                    if let Some(review) = review { review.check_absolute(&abs_path)?; }
                    let reader = fs.open_sync(&abs_path).await?;
                    read_line_range_from_reader(reader, start_line, end_line, &ranges)
                }
            });

            let result_text = futures::select! {
                result = read_task.fuse() => result.map_err(tool_content_err)?,
                _ = event_stream.cancelled_by_user().fuse() => {
                    return Err(tool_content_err("File read cancelled by user"));
                }
            };

            if let Some(review) = &event_stream.review {
                review.record_read(&abs_path, &result_text);
            }
            action_log.update(cx, |log, _| {
                log.record_file_read(abs_path.clone(), Some(metadata.mtime));
            });

            if self.publish {
                input.publish_text(&result_text, &event_stream);
            }

            Ok(result_text.into())
        })
    }

    fn replay(
        &self,
        mut input: Self::Input,
        _output: Self::Output,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Result<()> {
        input.normalize_ranges()?;
        let project = self.project.read(cx);
        let native_path = normalize_windows_tool_path(&input.path, project.path_style(cx));
        let resolved_path = native_path.as_deref().unwrap_or(&input.path);
        let path = Path::new(resolved_path);
        let abs_path = if project.path_style(cx).is_absolute(path) {
            Some(path.to_path_buf())
        } else {
            project
                .find_project_path(resolved_path, cx)
                .and_then(|project_path| project.absolute_path(&project_path, cx))
        };
        // Restore only the location link; completed plain-text read cards are not
        // expandable in the UI, so wrapping the full file text into a Markdown code
        // block would retain a duplicate copy in `AcpThread::entries`.
        if let Some(abs_path) = abs_path {
            event_stream.update_fields(|update| {
                update.locations(vec![
                    acp::ToolCallLocation::new(abs_path).line(input.first_line()),
                ])
            });
        }

        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use fs::Fs as _;
    use gpui::{AppContext, TestAppContext, UpdateGlobal as _};
    use project::{FakeFs, Project};
    use serde_json::json;
    use settings::{SettingsStore, SplicingVec};
    use std::path::PathBuf;
    use std::sync::Arc;
    use util::path;

    #[gpui::test]
    async fn test_read_directory_path(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "some_dir": {}
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project, action_log, true));
        let (event_stream, _) = ToolCallEventStream::test();

        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "root/some_dir".to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                };
                tool.run(ToolInput::resolved(input), event_stream, cx)
            })
            .await;
        assert_eq!(
            error_text(result.unwrap_err()),
            "root/some_dir 是一个目录,不是文件。请使用 terminal 工具来探索目录内容。"
        );
    }

    #[gpui::test]
    async fn test_read_nonexistent_file(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root"), json!({})).await;
        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project, action_log, true));
        let (event_stream, _) = ToolCallEventStream::test();

        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "root/nonexistent_file.txt".to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                };
                tool.run(ToolInput::resolved(input), event_stream, cx)
            })
            .await;
        assert_eq!(
            error_text(result.unwrap_err()),
            "root/nonexistent_file.txt 未找到"
        );
    }

    #[gpui::test]
    async fn test_read_small_file(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "small_file.txt": "This is a small file content"
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project, action_log, true));
        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "root/small_file.txt".into(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                };
                tool.run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;
        assert_eq!(
            result.unwrap(),
            "1\tThis is a small file content".into()
        );
    }

    #[gpui::test]
    async fn test_read_large_file(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "large_file.rs": (0..2000).map(|i| format!("struct Test{} {{\n    a: u32,\n    b: usize,\n}}", i)).collect::<Vec<_>>().join("\n")
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project, action_log, true));
        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "root/large_file.rs".into(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                };
                tool.clone().run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await
            .unwrap();
        let content = result.to_str().unwrap();

        // The 64 KiB page ends inside `struct Test1448`, after its `a` field on line 5794.
        assert!(content.starts_with("1\tstruct Test0 {\n2\t    a: u32,\n"));
        assert!(content.ends_with(
            "5794\t    a: u32,\n[Partial view: showing lines 1-5794 of 8000. read_file returns at most 64 KiB of file content per call. To continue, call read_file with start_line: 5795, or use grep to find a specific section.]"
        ));

        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "root/large_file.rs".into(),
                    ranges: None,
                    start_line: Some(5795),
                    end_line: None,
                };
                tool.run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await
            .unwrap();
        let content = result.to_str().unwrap();

        assert!(content.starts_with("5795\t    b: usize,\n5796\t}\n"));
        assert!(content.ends_with("8000\t}"));
    }

    // The full-file response should still tag the code block
    // with the file path so the markdown renderer can resolve the file's
    // language for syntax highlighting.
    #[gpui::test]
    async fn test_full_file_response_keeps_path_tag(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "small_file.rs": "fn main() {}"
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project, action_log, true));
        let (event_stream, mut rx) = ToolCallEventStream::test();

        cx.update(|cx| {
            let input = ReadFileToolInput {
                path: "root/small_file.rs".into(),
                ranges: None,
                start_line: None,
                end_line: None,
            };
            tool.clone()
                .run(ToolInput::resolved(input), event_stream, cx)
        })
        .await
        .unwrap();

        let _location_update = rx.expect_update_fields().await;
        let content_update = rx.expect_update_fields().await;
        let content_blocks = content_update.content.take().expect("预期内容更新");
        let acp::ToolCallContent::Content(content) =
            content_blocks.first().expect("预期至少一个内容块")
        else {
            panic!("预期 ContentBlock,实际为:{:?}", content_blocks.first());
        };
        let acp::ContentBlock::Text(text) = &content.content else {
            panic!("预期文本内容块,实际为:{:?}", content.content);
        };

        assert!(
            text.text.starts_with("```root/small_file.rs\n"),
            "完整文件响应必须使用文件路径作为代码块标签;实际第一行为:{:?}",
            text.text.lines().next()
        );
    }

    // When a worktree is named "foo" and contains a subdirectory also named "foo",
    // read_file({"path": "foo/test.txt"}) should return the file at the worktree
    // root (as the tool schema promises), not the one inside the foo/ subdirectory.
    #[gpui::test]
    async fn test_read_file_worktree_root_not_shadowed_by_subdir(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/foo"),
            json!({
                "test.txt": "root content",
                "foo": {
                    "test.txt": "subdir content"
                }
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/foo").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project, action_log, true));

        // The tool schema says the first component must be the worktree root name,
        // so "foo/test.txt" means test.txt at the root of the "foo" worktree.
        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "foo/test.txt".into(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                };
                tool.run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;
        assert_eq!(result.unwrap(), "1\troot content".into());
    }

    #[gpui::test]
    async fn test_read_file_with_line_range(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "multiline.txt": "Line 1\nLine 2\nLine 3\nLine 4\nLine 5"
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project, action_log, true));
        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "root/multiline.txt".to_string(),
                    ranges: None,
                    start_line: Some(2),
                    end_line: Some(4),
                };
                tool.run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;
        assert_eq!(
            result.unwrap(),
            "2\tLine 2\n3\tLine 3\n4\tLine 4\n".into()
        );
    }

    #[gpui::test]
    async fn test_read_file_line_range_input_formats(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "multiline.txt": "Line 1\nLine 2\nLine 3"
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project, action_log, true));

        let run = |input: serde_json::Value, cx: &mut TestAppContext| {
            cx.update(|cx| {
                tool.clone()
                    .run(ToolInput::ready(input), ToolCallEventStream::test().0, cx)
            })
        };

        // Numeric bounds read the requested range.
        let line_range = "2\tLine 2\n3\tLine 3";
        let result = run(
            json!({ "path": "root/multiline.txt", "start_line": 2, "end_line": 3 }),
            cx,
        )
        .await;
        assert_eq!(result.unwrap(), line_range.into());

        // Quoted numeric bounds read the same range.
        let result = run(
            json!({ "path": "root/multiline.txt", "start_line": "2", "end_line": "3" }),
            cx,
        )
        .await;
        assert_eq!(result.unwrap(), line_range.into());

        // Omitted bounds read the whole file.
        let whole_file = "1\tLine 1\n2\tLine 2\n3\tLine 3";
        let result = run(json!({ "path": "root/multiline.txt" }), cx).await;
        assert_eq!(result.unwrap(), whole_file.into());

        // Null bounds read the whole file, same as omitted.
        let result = run(
            json!({ "path": "root/multiline.txt", "start_line": null, "end_line": null }),
            cx,
        )
        .await;
        assert_eq!(result.unwrap(), whole_file.into());

        // Strings that are not valid line numbers are rejected.
        for invalid_line in ["abc", "-1", "1.5", ""] {
            let result = run(
                json!({ "path": "root/multiline.txt", "start_line": invalid_line }),
                cx,
            )
            .await;
            assert!(
                result.is_err(),
                "start_line {invalid_line:?} should be rejected"
            );
        }
    }

    #[gpui::test]
    async fn test_read_file_line_range_edge_cases(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "multiline.txt": "Line 1\nLine 2\nLine 3\nLine 4\nLine 5"
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project, action_log, true));

        // start_line of 0 should be treated as 1
        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "root/multiline.txt".to_string(),
                    ranges: None,
                    start_line: Some(0),
                    end_line: Some(2),
                };
                tool.clone().run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;
        assert_eq!(result.unwrap(), "1\tLine 1\n2\tLine 2\n".into());

        // end_line of 0 should result in at least 1 line
        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "root/multiline.txt".to_string(),
                    ranges: None,
                    start_line: Some(1),
                    end_line: Some(0),
                };
                tool.clone().run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;
        assert_eq!(result.unwrap(), "1\tLine 1\n".into());

        // when start_line > end_line, should still return at least 1 line
        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "root/multiline.txt".to_string(),
                    ranges: None,
                    start_line: Some(3),
                    end_line: Some(2),
                };
                tool.clone().run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;
        assert_eq!(result.unwrap(), "3\tLine 3\n".into());
    }

    fn error_text(content: LanguageModelToolResultContent) -> String {
        match content {
            LanguageModelToolResultContent::Text(text) => text.to_string(),
            other => panic!("预期文本错误,得到: {other:?}"),
        }
    }

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
    }

    fn single_pixel_png() -> Vec<u8> {
        vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ]
    }

    #[gpui::test]
    async fn test_read_file_security(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());

        fs.insert_tree(
            path!("/"),
            json!({
                "project_root": {
                    "allowed_file.txt": "This file is in the project",
                    ".mysecrets": "SECRET_KEY=abc123",
                    ".secretdir": {
                        "config": "special configuration"
                    },
                    ".mymetadata": "custom metadata",
                    "subdir": {
                        "normal_file.txt": "Normal file content",
                        "special.privatekey": "private key content",
                        "data.mysensitive": "sensitive data"
                    }
                },
                "outside_project": {
                    "sensitive_file.txt": "This file is outside the project"
                }
            }),
        )
        .await;

        cx.update(|cx| {
            use gpui::UpdateGlobal;
            use settings::SettingsStore;
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.worktree.file_scan_exclusions = Some(SplicingVec::from(vec![
                        "**/.secretdir".to_string(),
                        "**/.mymetadata".to_string(),
                    ]));
                    settings.project.worktree.private_files = Some(
                        vec![
                            "**/.mysecrets".to_string(),
                            "**/*.privatekey".to_string(),
                            "**/*.mysensitive".to_string(),
                        ]
                        .into(),
                    );
                });
            });
        });

        let project = Project::test(fs.clone(), [path!("/project_root").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project, action_log, true));

        // Reading a file within the project should succeed
        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "project_root/allowed_file.txt".to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                };
                tool.clone().run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;
        assert!(result.is_ok(), "read_file_tool 应能读取工作树内的文件");

        // Reading files that match file_scan_exclusions should fail
        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "project_root/.secretdir/config".to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                };
                tool.clone().run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;
        assert!(
            result.is_err(),
            "read_file_tool 在尝试读取 .secretdir 中的文件时应报错(file_scan_exclusions)"
        );

        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "project_root/.mymetadata".to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                };
                tool.clone().run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;
        assert!(
            result.is_err(),
            "read_file_tool 在尝试读取 .mymetadata 文件时应报错(file_scan_exclusions)"
        );

        // Reading private files should fail
        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "project_root/.mysecrets".to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                };
                tool.clone().run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;
        assert!(
            result.is_err(),
            "read_file_tool 在尝试读取 .mysecrets 时应报错(private_files)"
        );

        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "project_root/subdir/special.privatekey".to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                };
                tool.clone().run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;
        assert!(
            result.is_err(),
            "read_file_tool 在尝试读取 .privatekey 文件时应报错(private_files)"
        );

        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "project_root/subdir/data.mysensitive".to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                };
                tool.clone().run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;
        assert!(
            result.is_err(),
            "read_file_tool 在尝试读取 .mysensitive 文件时应报错(private_files)"
        );

        // Reading a normal file should still work, even with private_files configured
        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "project_root/subdir/normal_file.txt".to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                };
                tool.clone().run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;
        assert!(result.is_ok(), "应能读取普通文件");
        assert_eq!(result.unwrap(), "1\tNormal file content".into());

        // Path traversal attempts with .. should fail
        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "project_root/../outside_project/sensitive_file.txt".to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                };
                tool.run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;
        assert!(
            result.is_err(),
            "read_file_tool 在尝试读取解析到工作树之外的相对路径时应报错"
        );
    }

    #[gpui::test]
    async fn test_read_image_symlink_requires_authorization(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root"), json!({})).await;
        fs.insert_tree(path!("/outside"), json!({})).await;
        fs.insert_file(path!("/outside/secret.png"), single_pixel_png())
            .await;
        fs.insert_symlink(
            path!("/root/secret.png"),
            PathBuf::from("/outside/secret.png"),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project, action_log, true));

        let (event_stream, mut event_rx) = ToolCallEventStream::test();
        let read_task = cx.update(|cx| {
            tool.run(
                ToolInput::resolved(ReadFileToolInput {
                    path: "root/secret.png".to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                }),
                event_stream,
                cx,
            )
        });

        let authorization = event_rx.expect_authorization().await;
        assert!(
            authorization
                .tool_call
                .title
                .value()
                .is_some_and(|title| title.contains("指向项目外部")),
            "读取图像前应收到符号链接逃逸授权"
        );
        authorization
            .response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp::PermissionOptionId::new("allow"),
                acp::PermissionOptionKind::AllowOnce,
            ))
            .unwrap();

        let result = read_task.await;
        assert!(result.is_ok());
    }

    #[gpui::test]
    async fn test_read_file_with_multiple_worktree_settings(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());

        // Create first worktree with its own private_files setting
        fs.insert_tree(
            path!("/worktree1"),
            json!({
                "src": {
                    "main.rs": "fn main() { println!(\"Hello from worktree1\"); }",
                    "secret.rs": "const API_KEY: &str = \"secret_key_1\";",
                    "config.toml": "[database]\nurl = \"postgres://localhost/db1\""
                },
                "tests": {
                    "test.rs": "mod tests { fn test_it() {} }",
                    "fixture.sql": "CREATE TABLE users (id INT, name VARCHAR(255));"
                },
                ".weft": {
                    "settings.json": r#"{
                        "file_scan_exclusions": ["**/fixture.*"],
                        "private_files": ["**/secret.rs", "**/config.toml"]
                    }"#
                }
            }),
        )
        .await;

        // Create second worktree with different private_files setting
        fs.insert_tree(
            path!("/worktree2"),
            json!({
                "lib": {
                    "public.js": "export function greet() { return 'Hello from worktree2'; }",
                    "private.js": "const SECRET_TOKEN = \"private_token_2\";",
                    "data.json": "{\"api_key\": \"json_secret_key\"}"
                },
                "docs": {
                    "README.md": "# Public Documentation",
                    "internal.md": "# Internal Secrets and Configuration"
                },
                ".weft": {
                    "settings.json": r#"{
                        "file_scan_exclusions": ["**/internal.*"],
                        "private_files": ["**/private.js", "**/data.json"]
                    }"#
                }
            }),
        )
        .await;

        // Set global settings
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.worktree.file_scan_exclusions = Some(SplicingVec::from(vec![
                        "**/.git".to_string(),
                        "**/node_modules".to_string(),
                    ]));
                    settings.project.worktree.private_files =
                        Some(vec!["**/.env".to_string()].into());
                });
            });
        });

        let project = Project::test(
            fs.clone(),
            [path!("/worktree1").as_ref(), path!("/worktree2").as_ref()],
            cx,
        )
        .await;

        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project.clone(), action_log.clone(), true));

        // Test reading allowed files in worktree1
        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "worktree1/src/main.rs".to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                };
                tool.clone().run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await
            .unwrap();

        assert_eq!(
            result,
            "1\tfn main() { println!(\"Hello from worktree1\"); }".into()
        );

        // Test reading private file in worktree1 should fail
        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "worktree1/src/secret.rs".to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                };
                tool.clone().run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        assert!(result.is_err());
        assert!(
            error_text(result.unwrap_err()).contains("worktree `private_files` setting"),
            "错误信息应提及工作树的 private_files 设置"
        );

        // Test reading excluded file in worktree1 should fail
        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "worktree1/tests/fixture.sql".to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                };
                tool.clone().run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        assert!(result.is_err());
        assert!(
            error_text(result.unwrap_err()).contains("worktree `file_scan_exclusions` setting"),
            "错误信息应提及工作树的 file_scan_exclusions 设置"
        );

        // Test reading allowed files in worktree2
        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "worktree2/lib/public.js".to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                };
                tool.clone().run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await
            .unwrap();

        assert_eq!(
            result,
            "1\texport function greet() { return 'Hello from worktree2'; }".into()
        );

        // Test reading private file in worktree2 should fail
        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "worktree2/lib/private.js".to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                };
                tool.clone().run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        assert!(result.is_err());
        assert!(
            error_text(result.unwrap_err()).contains("worktree `private_files` setting"),
            "错误信息应提及工作树的 private_files 设置"
        );

        // Test reading excluded file in worktree2 should fail
        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "worktree2/docs/internal.md".to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                };
                tool.clone().run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        assert!(result.is_err());
        assert!(
            error_text(result.unwrap_err()).contains("worktree `file_scan_exclusions` setting"),
            "错误信息应提及工作树的 file_scan_exclusions 设置"
        );

        // Test that files allowed in one worktree but not in another are handled correctly
        // (e.g., config.toml is private in worktree1 but doesn't exist in worktree2)
        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "worktree1/src/config.toml".to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                };
                tool.clone().run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        assert!(result.is_err());
        assert!(
            error_text(result.unwrap_err()).contains("worktree `private_files` setting"),
            "Config.toml 应被 worktree1 的 private_files 设置阻止"
        );
    }

    #[gpui::test]
    async fn test_read_file_symlink_escape_requests_authorization(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "project": {
                    "src": { "main.rs": "fn main() {}" }
                },
                "external": {
                    "secret.txt": "SECRET_KEY=abc123"
                }
            }),
        )
        .await;

        fs.create_symlink(
            path!("/root/project/secret_link.txt").as_ref(),
            PathBuf::from("../external/secret.txt"),
        )
        .await
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root/project").as_ref()], cx).await;
        cx.executor().run_until_parked();

        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project.clone(), action_log, true));

        let (event_stream, mut event_rx) = ToolCallEventStream::test();
        let task = cx.update(|cx| {
            tool.clone().run(
                ToolInput::resolved(ReadFileToolInput {
                    path: "project/secret_link.txt".to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                }),
                event_stream,
                cx,
            )
        });

        let auth = event_rx.expect_authorization().await;
        let title = auth.tool_call.title.value().expect("期望的授权标题");
        assert!(title.contains("指向项目外部"), "标题: {title}");

        auth.response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp::PermissionOptionId::new("allow"),
                acp::PermissionOptionKind::AllowOnce,
            ))
            .unwrap();

        let result = task.await;
        assert!(result.is_ok(), "批准后应成功: {result:?}");
    }

    #[gpui::test]
    async fn test_read_file_symlink_escape_denied(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "project": {
                    "src": { "main.rs": "fn main() {}" }
                },
                "external": {
                    "secret.txt": "SECRET_KEY=abc123"
                }
            }),
        )
        .await;

        fs.create_symlink(
            path!("/root/project/secret_link.txt").as_ref(),
            PathBuf::from("../external/secret.txt"),
        )
        .await
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root/project").as_ref()], cx).await;
        cx.executor().run_until_parked();

        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project.clone(), action_log, true));

        let (event_stream, mut event_rx) = ToolCallEventStream::test();
        let task = cx.update(|cx| {
            tool.clone().run(
                ToolInput::resolved(ReadFileToolInput {
                    path: "project/secret_link.txt".to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                }),
                event_stream,
                cx,
            )
        });

        let auth = event_rx.expect_authorization().await;
        drop(auth);

        let result = task.await;
        assert!(result.is_err(), "授权被拒绝时工具应失败");
    }

    #[gpui::test]
    async fn test_read_file_symlink_escape_private_path_no_authorization(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "project": {
                    "src": { "main.rs": "fn main() {}" }
                },
                "external": {
                    "secret.txt": "SECRET_KEY=abc123"
                }
            }),
        )
        .await;

        fs.create_symlink(
            path!("/root/project/secret_link.txt").as_ref(),
            PathBuf::from("../external/secret.txt"),
        )
        .await
        .unwrap();

        cx.update(|cx| {
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.worktree.private_files =
                        Some(vec!["**/secret_link.txt".to_string()].into());
                });
            });
        });

        let project = Project::test(fs.clone(), [path!("/root/project").as_ref()], cx).await;
        cx.executor().run_until_parked();

        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project.clone(), action_log, true));

        let (event_stream, mut event_rx) = ToolCallEventStream::test();
        let result = cx
            .update(|cx| {
                tool.clone().run(
                    ToolInput::resolved(ReadFileToolInput {
                        path: "project/secret_link.txt".to_string(),
                        ranges: None,
                        start_line: None,
                        end_line: None,
                    }),
                    event_stream,
                    cx,
                )
            })
            .await;

        assert!(result.is_err(), "预期 read_file 在私有路径上失败");
        let error = error_text(result.unwrap_err());
        assert!(
            error.contains("private_files"),
            "预期私有文件验证错误,得到: {error}"
        );

        let event = event_rx.try_recv();
        assert!(
            !matches!(
                event,
                Ok(Ok(crate::thread::ThreadEvent::ToolCallAuthorization(_)))
            ),
            "读取前验证失败时不应请求授权",
        );
    }

    #[gpui::test]
    async fn test_read_global_skill_file(cx: &mut TestAppContext) {
        init_test(cx);

        // Set up a project that does NOT contain the skills tree, plus a
        // global skill file outside the worktree.
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;

        let skill_md_path = agent_skills::global_skills_dir()
            .join("my-skill")
            .join("references")
            .join("spec.md");
        fs.create_dir(skill_md_path.parent().unwrap())
            .await
            .unwrap();
        fs.insert_file(&skill_md_path, b"# Spec\n\nReference body.".to_vec())
            .await;

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project, action_log, true));

        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: skill_md_path.to_string_lossy().into_owned(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                };
                tool.run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        let content = result.unwrap();
        let LanguageModelToolResultContent::Text(text) = content else {
            panic!("预期文本内容");
        };
        assert_eq!(
            text.as_ref(),
            "1\t# Spec\n2\t\n3\tReference body."
        );
    }

    #[gpui::test]
    async fn test_read_global_skill_file_with_line_range(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root"), json!({})).await;

        let skill_md_path = agent_skills::global_skills_dir()
            .join("my-skill")
            .join("references")
            .join("long.md");
        fs.create_dir(skill_md_path.parent().unwrap())
            .await
            .unwrap();
        fs.insert_file(
            &skill_md_path,
            b"line one\nline two\nline three\nline four\n".to_vec(),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project, action_log, true));

        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: skill_md_path.to_string_lossy().into_owned(),
                    ranges: None,
                    start_line: Some(2),
                    end_line: Some(3),
                };
                tool.run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        let LanguageModelToolResultContent::Text(text) = result.unwrap() else {
            panic!("预期文本内容");
        };
        // Mirrors the buffer-backed path: lines 2-3 inclusive, WITH trailing
        // newline of the last returned line.
        assert_eq!(text.as_ref(), "2\tline two\n3\tline three\n");
    }

    #[gpui::test]
    async fn test_read_global_skill_file_line_range_zero_start(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root"), json!({})).await;

        let skill_md_path = agent_skills::global_skills_dir()
            .join("my-skill")
            .join("references")
            .join("long.md");
        fs.create_dir(skill_md_path.parent().unwrap())
            .await
            .unwrap();
        fs.insert_file(
            &skill_md_path,
            b"Line 1\nLine 2\nLine 3\nLine 4\nLine 5".to_vec(),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project, action_log, true));

        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: skill_md_path.to_string_lossy().into_owned(),
                    ranges: None,
                    start_line: Some(0),
                    end_line: Some(2),
                };
                tool.run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        let LanguageModelToolResultContent::Text(text) = result.unwrap() else {
            panic!("预期文本内容");
        };
        assert_eq!(text.as_ref(), "1\tLine 1\n2\tLine 2\n");
    }

    #[gpui::test]
    async fn test_read_global_skill_file_line_range_zero_end(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root"), json!({})).await;

        let skill_md_path = agent_skills::global_skills_dir()
            .join("my-skill")
            .join("references")
            .join("long.md");
        fs.create_dir(skill_md_path.parent().unwrap())
            .await
            .unwrap();
        fs.insert_file(
            &skill_md_path,
            b"Line 1\nLine 2\nLine 3\nLine 4\nLine 5".to_vec(),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project, action_log, true));

        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: skill_md_path.to_string_lossy().into_owned(),
                    ranges: None,
                    start_line: Some(1),
                    end_line: Some(0),
                };
                tool.run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        let LanguageModelToolResultContent::Text(text) = result.unwrap() else {
            panic!("预期文本内容");
        };
        assert_eq!(text.as_ref(), "1\tLine 1\n");
    }

    #[gpui::test]
    async fn test_read_global_skill_file_line_range_inverted(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root"), json!({})).await;

        let skill_md_path = agent_skills::global_skills_dir()
            .join("my-skill")
            .join("references")
            .join("long.md");
        fs.create_dir(skill_md_path.parent().unwrap())
            .await
            .unwrap();
        fs.insert_file(
            &skill_md_path,
            b"Line 1\nLine 2\nLine 3\nLine 4\nLine 5".to_vec(),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project, action_log, true));

        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: skill_md_path.to_string_lossy().into_owned(),
                    ranges: None,
                    start_line: Some(3),
                    end_line: Some(2),
                };
                tool.run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        let LanguageModelToolResultContent::Text(text) = result.unwrap() else {
            panic!("预期文本内容");
        };
        assert_eq!(text.as_ref(), "3\tLine 3\n");
    }

    #[gpui::test]
    async fn test_read_global_skill_file_line_range_crlf(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root"), json!({})).await;

        let skill_md_path = agent_skills::global_skills_dir()
            .join("my-skill")
            .join("references")
            .join("long.md");
        fs.create_dir(skill_md_path.parent().unwrap())
            .await
            .unwrap();
        fs.insert_file(
            &skill_md_path,
            b"line one\r\nline two\r\nline three\r\n".to_vec(),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project, action_log, true));

        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: skill_md_path.to_string_lossy().into_owned(),
                    ranges: None,
                    start_line: Some(1),
                    end_line: Some(2),
                };
                tool.run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        let LanguageModelToolResultContent::Text(text) = result.unwrap() else {
            panic!("预期文本内容");
        };
        assert_eq!(text.as_ref(), "1\tline one\n2\tline two\n");
    }

    #[gpui::test]
    async fn test_read_outside_project_honors_deny_policy(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.tool_permissions.tools.insert(
                "read_file".into(),
                agent_settings::ToolRules {
                    default: Some(settings::ToolPermissionMode::Deny),
                    ..Default::default()
                },
            );
            AgentSettings::override_global(settings, cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root"), json!({})).await;
        fs.create_dir(path!("/etc").as_ref()).await.unwrap();
        fs.insert_file(path!("/etc/secret"), b"top secret".to_vec())
            .await;

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project, action_log, true));

        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: path!("/etc/secret").to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                };
                tool.run(
                    ToolInput::resolved(input),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        assert!(result.is_err(), "拒绝策略应阻止读取项目外路径");
    }

    fn numbered(chunks: &[&str], start_line: u32) -> String {
        let mut output = String::new();
        write_lines_numbered(&mut output, chunks.iter().copied(), start_line);
        output
    }

    #[test]
    fn test_write_lines_numbered_keeps_short_lines() {
        assert_eq!(numbered(&["short line\n"], 1), "1\tshort line\n");
    }

    #[test]
    fn test_write_lines_numbered_truncates_long_line() {
        let long_line = format!("{}\n", "a".repeat(2500));
        assert_eq!(
            numbered(&[&long_line], 1),
            format!(
                "1\t{}{}\n",
                "a".repeat(MAX_LINE_LEN),
                LINE_TRUNCATION_MARKER
            )
        );
    }

    #[test]
    fn test_write_lines_numbered_truncates_line_across_chunks() {
        let chunk = "b".repeat(1200);
        assert_eq!(
            numbered(&[&chunk, &chunk, "\n"], 5),
            format!(
                "5\t{}{}\n",
                "b".repeat(MAX_LINE_LEN),
                LINE_TRUNCATION_MARKER
            )
        );
    }

    #[test]
    fn test_write_lines_numbered_counts_chars_not_bytes() {
        let exact_line = format!("{}\n", "あ".repeat(MAX_LINE_LEN));
        assert_eq!(
            numbered(&[&exact_line], 1),
            format!("1\t{}", exact_line)
        );

        let long_line = format!("{}\n", "あ".repeat(MAX_LINE_LEN + 10));
        assert_eq!(
            numbered(&[&long_line], 1),
            format!(
                "1\t{}{}\n",
                "あ".repeat(MAX_LINE_LEN),
                LINE_TRUNCATION_MARKER
            )
        );
    }

    #[gpui::test]
    async fn test_read_file_truncates_long_lines(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let long_content = format!("line 1\n{}\nline 3\n", "x".repeat(2500));
        fs.insert_tree(
            path!("/root"),
            json!({
                "long.txt": long_content
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project, action_log, true));
        let (event_stream, _) = ToolCallEventStream::test();

        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "root/long.txt".to_string(),
                    ranges: None,
                    start_line: Some(1),
                    end_line: Some(3),
                };
                tool.run(ToolInput::resolved(input), event_stream, cx)
            })
            .await
            .expect("read_file should succeed");

        let text = match result {
            LanguageModelToolResultContent::Text(text) => text,
            _ => panic!("expected text result"),
        };
        assert!(text.contains("1\tline 1\n"));
        assert!(text.contains(LINE_TRUNCATION_MARKER));
        assert!(text.contains("3\tline 3\n"));
        assert!(!text.contains(&"x".repeat(2500)));
    }

    #[gpui::test]
    async fn test_read_file_does_not_open_buffer_or_external_worktree(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "hello.txt": "\u{FEFF}line 1\r\nline 2\r\nline 3\r\n"
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project.clone(), action_log.clone(), true));

        let output = cx
            .update(|cx| {
                tool.run(
                    ToolInput::resolved(ReadFileToolInput {
                        path: "root/hello.txt".to_string(),
                        ranges: None,
                        start_line: Some(1),
                        end_line: Some(2),
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await
            .unwrap();

        assert_eq!(output.to_str(), Some("1\tline 1\n2\tline 2\n"));
        assert!(
            project.read_with(cx, |project, cx| {
                project
                    .find_project_path("root/hello.txt", cx)
                    .and_then(|path| project.get_open_buffer(&path, cx))
                    .is_none()
            }),
            "read_file must not open a resident Buffer"
        );
        assert!(
            action_log.read_with(cx, |log, _| {
                log.file_read_time(&PathBuf::from(path!("/root/hello.txt")))
                    .is_some()
            }),
            "read_file should record mtime in action_log"
        );
        assert!(
            !action_log.read_with(cx, |log, cx| log.has_changed_files(cx)),
            "read_file must not mark file as changed"
        );
    }

    #[test]
    fn test_read_line_range_from_reader_chunk_boundaries_cr_only_and_huge_single_line() {
        // 1. Huge single line (> 64 KiB, no newline) with multibyte UTF-8 characters crossing 32 KiB chunk boundary
        let mut huge_line = "a".repeat(32 * 1024 - 1);
        huge_line.push('中'); // 3-byte UTF-8 char straddling the 32 KiB boundary
        huge_line.push_str(&"b".repeat(40 * 1024));
        let out = read_line_range_from_reader(
            Box::new(std::io::Cursor::new(huge_line.into_bytes())),
            None,
            None,
            &[],
        )
        .unwrap();
        assert!(out.starts_with("1\t"));
        assert!(out.ends_with(LINE_TRUNCATION_MARKER));

        // 2. Standalone \r line endings crossing the 32 KiB chunk boundary and \r\n straddling the boundary
        let mut cr_data = String::new();
        cr_data.push_str(&"x".repeat(32 * 1024 - 1));
        cr_data.push_str("\r\nline2\rline3\r");
        let out = read_line_range_from_reader(
            Box::new(std::io::Cursor::new(cr_data.into_bytes())),
            Some(2),
            Some(3),
            &[],
        )
        .unwrap();
        assert_eq!(out, "2\tline2\n3\tline3\n");

        // 3. Budget truncation mid-chunk accurately counts total remaining lines across chunks
        let mut many_lines = String::new();
        for i in 1..=2500 {
            many_lines.push_str(&format!("line-{i:04}-payload-0123456789abcdef\n"));
        }
        let out = read_line_range_from_reader(
            Box::new(std::io::Cursor::new(many_lines.into_bytes())),
            None,
            None,
            &[],
        )
        .unwrap();
        assert!(
            out.contains("of 2500."),
            "expected total_lines=2500 in partial view note, got tail: {:?}",
            &out[out.len().saturating_sub(200)..]
        );
    }
}
