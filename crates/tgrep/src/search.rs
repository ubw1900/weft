use std::borrow::Cow;
use std::fs::File;
use std::io::{self, Read as _};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anyhow::{Context as _, Result};
use rayon::prelude::*;
use tgrep_core::encoding::{self, EncodingMode};
use tgrep_core::filetypes::{self, TypeOp};
use tgrep_core::hybrid::HybridIndex;
use tgrep_core::query::{self, QueryPlan};
use tgrep_core::walker;

use crate::glob_filter::{GlobDecision, GlobFilter};
use crate::matching::{
    self, Emit, FileMatches, LineCursor, LineSlice, MatchOptions, MatcherConfig, SearchMatcher,
};

/// Files larger than this are skipped, as `tgrep` does by default.
pub const MAX_FILE_SIZE: u64 = 64 * 1024 * 1024;

/// Bytes checked up front for NUL bytes so binary files without recognized
/// extensions bail out before running regex scans or decoding.
const BINARY_SNIFF_LEN: usize = 8192;

/// Files searched per parallel batch. Results are merged in path order after
/// each batch, so a search can stop as soon as it has enough entries.
const BATCH_SIZE: usize = 64;

/// The part of a root a search covers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SearchScope {
    #[default]
    Root,
    /// A directory below the root, as a `/`-separated relative path.
    Directory(String),
    /// A single file below the root, as a `/`-separated relative path.
    File(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchOutputMode {
    #[default]
    Content,
    FilesWithMatches,
    Count,
}

#[derive(Clone, Debug, Default)]
pub struct SearchRequest {
    pub pattern: String,
    pub fixed_strings: bool,
    pub ignore_case: bool,
    pub word_regexp: bool,
    pub multiline: bool,
    /// ripgrep-style globs matched against root-relative paths; `!` excludes.
    pub globs: Vec<String>,
    /// ripgrep file type names, e.g. `rust`.
    pub file_types: Vec<String>,
    pub hidden: bool,
    pub before_context: usize,
    pub after_context: usize,
    /// Remaining bytes for retaining decoded sources across parallel workers and roots.
    pub source_budget: Option<Arc<AtomicUsize>>,
    pub max_count: Option<usize>,
    pub scope: SearchScope,
    pub output_mode: SearchOutputMode,
    /// Matching lines to skip for content output, or matching files for other modes.
    pub offset: usize,
    /// Maximum matching lines for content output, or matching files for other modes.
    pub limit: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResultLine {
    /// 1-based line number.
    pub line_number: usize,
    pub text: String,
    pub is_match: bool,
    /// Byte range of the first match in the decoded line, if selected for this page.
    pub first_match: Option<(usize, usize)>,
}

impl ResultLine {
    /// Prefer a whole identifier over an earlier substring, as in `cleaned = self.clean()`.
    pub fn ranking_span(&self, pattern: &str) -> Option<(usize, usize)> {
        let (start, end) = self.first_match?;
        // Only a plain identifier can be searched again without reinterpreting the regex.
        if pattern.is_empty()
            || !pattern
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return self.first_match;
        }
        let identifier = |ch: char| ch.is_alphanumeric() || matches!(ch, '_' | '$');
        let whole = |start, end| {
            self.text
                .get(..start)
                .is_some_and(|text| !text.ends_with(identifier))
                && self
                    .text
                    .get(end..)
                    .is_some_and(|text| !text.starts_with(identifier))
        };
        if whole(start, end) {
            return self.first_match;
        }
        self.text
            .get(end..)?
            .match_indices(pattern)
            .map(|(offset, hit)| (end + offset, end + offset + hit.len()))
            .find(|&(start, end)| whole(start, end))
            .or(self.first_match)
    }
}

#[derive(Clone, Debug)]
pub struct FileResult {
    /// `/`-separated path relative to the searched root.
    pub path: String,
    /// Matching and context lines in line order.
    pub lines: Vec<ResultLine>,
    /// Decoded file contents when requested and within the shared source budget.
    pub source: Option<String>,
    /// 1-based first matching line in the complete file, before pagination.
    pub first_match_line: usize,
    pub matched_lines: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// Candidates came from the trigram index.
    Index,
    /// Candidates came from walking the filesystem.
    Scan,
}

#[derive(Debug)]
pub struct SearchOutput {
    pub files: Vec<FileResult>,
    /// Number of entries skipped toward [`SearchRequest::offset`].
    pub skipped_entries: usize,
    /// Whether the search stopped at [`SearchRequest::limit`] after confirming another entry.
    pub limit_reached: bool,
    pub backend: Backend,
}

/// A compiled request, shared by the index and scan paths.
pub(crate) struct PreparedSearch<'a> {
    request: &'a SearchRequest,
    matcher: SearchMatcher,
    match_options: MatchOptions,
    glob_filter: GlobFilter,
    type_filter: filetypes::TypeFilter,
}

impl<'a> PreparedSearch<'a> {
    pub(crate) fn new(request: &'a SearchRequest) -> Result<Self> {
        let patterns = [request.pattern.clone()];
        let matcher = matching::build_search_matcher(
            &patterns,
            &MatcherConfig {
                case_insensitive: request.ignore_case,
                fixed_string: request.fixed_strings,
                word_boundary: request.word_regexp,
                multiline: request.multiline,
                ..MatcherConfig::default()
            },
        )?;
        let (before_context, after_context) = if request.output_mode == SearchOutputMode::Content {
            (request.before_context, request.after_context)
        } else {
            (0, 0)
        };
        let match_options = MatchOptions {
            multiline: request.multiline,
            before_context,
            after_context,
            max_count: match request.output_mode {
                // No file can contribute more than the skipped prefix and one page.
                // One extra match distinguishes a full final page from a continuation.
                SearchOutputMode::Content if !request.multiline => {
                    let page_end = request.offset.saturating_add(request.limit).saturating_add(1);
                    Some(request.max_count.map_or(page_end, |max| max.min(page_end)))
                }
                SearchOutputMode::Content => request.max_count,
                SearchOutputMode::FilesWithMatches => Some(1),
                SearchOutputMode::Count => None,
            },
            ..MatchOptions::default()
        };
        let glob_filter =
            GlobFilter::new(&request.globs, &[], false).context("invalid glob pattern")?;
        let type_ops = request
            .file_types
            .iter()
            .cloned()
            .map(TypeOp::Select)
            .collect::<Vec<_>>();
        let type_filter = filetypes::build_type_filter(&type_ops)?;
        Ok(Self {
            request,
            matcher,
            match_options,
            glob_filter,
            type_filter,
        })
    }

    fn query_plan(&self) -> Result<QueryPlan> {
        let patterns = [self.request.pattern.clone()];
        if self.matcher.is_standard() || self.request.fixed_strings {
            query::build_multi_pattern_plan(
                &patterns,
                self.request.fixed_strings,
                self.request.ignore_case,
            )
            .map_err(|error| anyhow::anyhow!(error))
        } else {
            Ok(query::build_relaxed_multi_pattern_plan(
                &patterns,
                self.request.ignore_case,
            ))
        }
    }

    /// Path filters for candidates found by the index or a walk. Globs take
    /// precedence over file types, as in ripgrep.
    fn admits(&self, rel_path: &str, exclude: &(dyn Fn(&str) -> bool + Sync)) -> bool {
        let in_scope = match &self.request.scope {
            SearchScope::Root => true,
            SearchScope::Directory(dir) => rel_path
                .strip_prefix(dir.as_str())
                .is_some_and(|rest| rest.starts_with('/')),
            SearchScope::File(file) => rel_path == file,
        };
        if !in_scope || exclude(rel_path) {
            return false;
        }
        if !self.request.hidden && rel_path.split('/').any(|part| part.starts_with('.')) {
            return false;
        }
        match self.glob_filter.decide(rel_path) {
            GlobDecision::Exclude => false,
            GlobDecision::Include => true,
            GlobDecision::Unmatched => self.type_filter.matches(rel_path),
        }
    }

    /// Candidate paths from the index, sorted for stable results.
    pub(crate) fn index_candidates(
        &self,
        index: &HybridIndex,
        exclude: &(dyn Fn(&str) -> bool + Sync),
    ) -> Result<Vec<String>> {
        let plan = self.query_plan()?;
        let prefix = match &self.request.scope {
            SearchScope::Root => String::new(),
            SearchScope::Directory(dir) => format!("{dir}/"),
            SearchScope::File(file) => file.clone(),
        };
        let (ids, reader) = index.execute_query_with_masks_in(&plan, &prefix);
        let mut paths = ids
            .into_iter()
            .filter_map(|id| index.resolve_path(id, &reader))
            .filter(|path| self.admits(path, exclude))
            .collect::<Vec<_>>();
        paths.sort_unstable();
        Ok(paths)
    }

    /// Candidate paths from walking the filesystem, sorted for stable
    /// results. Honors ignore rules and skips binary extensions and
    /// oversized files, like the index build.
    pub(crate) fn scan_candidates(
        &self,
        root: &Path,
        excluded_dirs: &[std::path::PathBuf],
        exclude: &(dyn Fn(&str) -> bool + Sync),
    ) -> Vec<String> {
        if let SearchScope::File(file) = &self.request.scope {
            return if exclude(file) {
                Vec::new()
            } else {
                vec![file.clone()]
            };
        }
        let walk_root = match &self.request.scope {
            SearchScope::Directory(dir) => root.join(dir),
            _ => root.to_path_buf(),
        };
        let walk = walker::walk_dir(
            &walk_root,
            &walker::WalkOptions {
                include_hidden: self.request.hidden,
                exclude_dirs: vec![".git".to_string()],
                exclude_paths: excluded_dirs.to_vec(),
                ..walker::WalkOptions::default()
            },
        );
        let mut paths = walk
            .files
            .iter()
            .filter_map(|path| walker::index_key(path.strip_prefix(root).ok()?))
            .filter(|path| self.admits(path, exclude))
            .collect::<Vec<_>>();
        paths.sort_unstable();
        paths
    }

    /// Search candidates in order until the requested result limit is exceeded.
    pub(crate) fn search(
        &self,
        root: &Path,
        candidates: &[String],
        backend: Backend,
        cancel: &AtomicBool,
    ) -> Result<SearchOutput> {
        let mut files = Vec::new();
        let mut entries = 0;
        let mut skipped_entries = 0;
        let mut limit_reached = false;
        let explicit = matches!(self.request.scope, SearchScope::File(_));
        'batches: for batch in candidates.chunks(BATCH_SIZE) {
            if cancel.load(Ordering::Relaxed) {
                anyhow::bail!("search cancelled");
            }
            let results = crate::thread_pool().install(|| {
                batch
                    .par_iter()
                    .map(|path| self.search_file(root, path, explicit))
                    .collect::<Vec<_>>()
            });
            for result in results {
                let Some(mut file) = result else {
                    continue;
                };
                let file_entries = match self.request.output_mode {
                    SearchOutputMode::Content => file.matched_lines,
                    SearchOutputMode::FilesWithMatches | SearchOutputMode::Count => 1,
                };
                let skip = (self.request.offset - skipped_entries).min(file_entries);
                skipped_entries += skip;
                if skip == file_entries {
                    continue;
                }
                let available = file_entries - skip;
                let keep = available.min(self.request.limit - entries);
                if keep > 0 {
                    if self.request.output_mode == SearchOutputMode::Content {
                        select_matches(&mut file, skip, keep, self.request);
                    }
                    entries += keep;
                    files.push(file);
                }
                if keep < available {
                    limit_reached = true;
                    break 'batches;
                }
            }
        }
        Ok(SearchOutput {
            files,
            skipped_entries,
            limit_reached,
            backend,
        })
    }

    fn search_file(&self, root: &Path, rel_path: &str, explicit: bool) -> Option<FileResult> {
        let abs_path = root.join(rel_path);
        if !explicit && walker::is_binary_extension(&abs_path) {
            return None;
        }
        let bytes = read_file_bytes(&abs_path).ok()?;

        let decoded = encoding::decode_bytes(&bytes, EncodingMode::Auto);
        let slice = decoded.as_ref();
        // Binary files are skipped silently, as in a ripgrep directory search.
        // Sniff the head first so unrecognized binary files exit before regex
        // matching or UTF-8 validation.
        let sniff_len = slice.len().min(BINARY_SNIFF_LEN);
        if memchr::memchr(0, &slice[..sniff_len]).is_some() {
            return None;
        }

        let fast_result = if !self.request.multiline
            && let Some(prescan) = self.matcher.bytes_prescan()
        {
            let result = self.search_bytes_fast(rel_path, slice, prescan, sniff_len)?;
            if self.request.output_mode != SearchOutputMode::Content
                || self
                    .request
                    .source_budget
                    .as_ref()
                    .is_none_or(|budget| budget.load(Ordering::Relaxed) < slice.len())
            {
                return Some(result);
            }
            Some(result)
        } else {
            if slice.len() > sniff_len && memchr::memchr(0, &slice[sniff_len..]).is_some() {
                return None;
            }
            None
        };
        let text = match decoded {
            Cow::Owned(transcoded) => String::from_utf8(transcoded)
                .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()),
            Cow::Borrowed(borrowed) if borrowed.len() == bytes.len() => String::from_utf8(bytes)
                .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()),
            Cow::Borrowed(borrowed) => String::from_utf8_lossy(borrowed).into_owned(),
        };
        if let Some(mut result) = fast_result {
            result.source = self.retain_source(text);
            return Some(result);
        }
        let found = FileMatches::find(&text, &self.matcher, &self.match_options)
            .map_err(|error| log::warn!("tgrep: cannot search {rel_path}: {error}"))
            .ok()?;
        let first_match_line = found.first_match_line_number()?;
        if self.request.output_mode != SearchOutputMode::Content {
            return Some(FileResult {
                path: rel_path.to_string(),
                lines: Vec::new(),
                source: None,
                first_match_line,
                matched_lines: found.matched_lines(),
            });
        }
        let mut lines = Vec::new();
        found
            .for_each(&self.match_options, &self.matcher, |emit| {
                match emit {
                    Emit::Match {
                        line_number,
                        content,
                        spans,
                        hidden: false,
                        ..
                    } => lines.push(ResultLine {
                        line_number,
                        text: content.into_owned(),
                        is_match: true,
                        first_match: spans.first().copied(),
                    }),
                    Emit::Match { .. } => {}
                    Emit::Context {
                        line_number,
                        content,
                        ..
                    } => lines.push(ResultLine {
                        line_number,
                        text: content.to_string(),
                        is_match: false,
                        first_match: None,
                    }),
                }
                anyhow::Ok(())
            })
            .map_err(|error| log::warn!("tgrep: cannot search {rel_path}: {error}"))
            .ok()?;
        Some(FileResult {
            path: rel_path.to_string(),
            lines,
            first_match_line,
            matched_lines: found.matched_lines(),
            source: self.retain_source(text),
        })
    }

    fn retain_source(&self, text: String) -> Option<String> {
        self.request
            .source_budget
            .as_ref()?
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                remaining.checked_sub(text.capacity())
            })
            .ok()?;
        Some(text)
    }

    /// Fast path for line-oriented standard regex searches: scans raw bytes
    /// directly without whole-file UTF-8 validation or building a `LineIndex`.
    fn search_bytes_fast(
        &self,
        rel_path: &str,
        slice: &[u8],
        prescan: &regex::bytes::Regex,
        sniff_len: usize,
    ) -> Option<FileResult> {
        let mut matches = prescan.find_iter(slice).peekable();
        matches.peek()?;

        // Only scan the tail for NUL bytes once the prescan confirms a possible match.
        if slice.len() > sniff_len && memchr::memchr(0, &slice[sniff_len..]).is_some() {
            return None;
        }

        let max_count = self.match_options.max_count;
        if max_count == Some(0) {
            return None;
        }

        let mut cursor = LineCursor::new(slice);
        let mut last_emitted = None;
        let mut first_match_line = None;
        let mut matched_lines = 0usize;
        let collect_content = self.request.output_mode == SearchOutputMode::Content;
        let mut context = collect_content.then(|| ContextEmitter::new(slice, &self.match_options));

        for matched in matches {
            let keep_going = cursor
                .for_each_line_in_span(matched.start(), matched.end(), &mut last_emitted, |line| {
                    let line_text = decode_line(&slice[line.start..line.text_end]);
                    if let Some(emitter) = context.as_mut() {
                        if let Some(span) = self.matcher.find_first_span(&line_text)? {
                            first_match_line.get_or_insert(line.idx + 1);
                            matched_lines += 1;
                            emitter.emit_match(line, line_text, span);
                            if max_count.is_some_and(|max| matched_lines >= max) {
                                return Ok(false);
                            }
                        }
                    } else if self.matcher.is_match(&line_text)? {
                        first_match_line.get_or_insert(line.idx + 1);
                        matched_lines += 1;
                        if max_count.is_some_and(|max| matched_lines >= max) {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                })
                .map_err(|error| log::warn!("tgrep: cannot search {rel_path}: {error}"))
                .ok()?;
            if !keep_going {
                break;
            }
        }

        let first_match_line = first_match_line?;
        let lines = context.map_or_else(Vec::new, ContextEmitter::finish);
        Some(FileResult {
            path: rel_path.to_string(),
            lines,
            source: None,
            first_match_line,
            matched_lines,
        })
    }
}

fn read_file_bytes(path: &Path) -> io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_FILE_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a searchable file",
        ));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_FILE_SIZE + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file exceeds search limit",
        ));
    }
    Ok(bytes)
}

/// Reload a match outside the retention budget with the same BOM handling as search.
pub fn read_search_source(path: &Path) -> io::Result<String> {
    let bytes = read_file_bytes(path)?;
    Ok(encoding::decode_owned_with_fixups(bytes, EncodingMode::Auto).0)
}

fn decode_line(bytes: &[u8]) -> Cow<'_, str> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Cow::Borrowed(text),
        Err(_) => String::from_utf8_lossy(bytes),
    }
}

struct ContextEmitter<'a> {
    bytes: &'a [u8],
    options: &'a MatchOptions,
    lines: Vec<ResultLine>,
    last_emitted: Option<usize>,
    pending_after: Option<(usize, usize, usize)>,
}

impl<'a> ContextEmitter<'a> {
    fn new(bytes: &'a [u8], options: &'a MatchOptions) -> Self {
        Self {
            bytes,
            options,
            lines: Vec::new(),
            last_emitted: None,
            pending_after: None,
        }
    }

    fn emit_match(&mut self, line: LineSlice, line_text: Cow<'_, str>, first_match: (usize, usize)) {
        if self.pending_after.is_some() && line.idx > 0 {
            self.flush_after_up_to(line.idx - 1);
        }
        self.emit_before(line);
        self.lines.push(ResultLine {
            line_number: line.idx + 1,
            text: line_text.into_owned(),
            is_match: true,
            first_match: Some(first_match),
        });
        self.last_emitted = Some(line.idx);
        if self.options.after_context > 0 && line.raw_end < self.bytes.len() {
            self.pending_after = Some((
                line.idx + 1,
                line.raw_end + 1,
                line.idx.saturating_add(self.options.after_context),
            ));
        }
    }

    fn flush_after_up_to(&mut self, max_line_idx: usize) {
        let Some((mut idx, mut pos, end_idx)) = self.pending_after.take() else {
            return;
        };
        let limit = end_idx.min(max_line_idx);
        while idx <= limit && pos < self.bytes.len() {
            let raw_end = memchr::memchr(b'\n', &self.bytes[pos..])
                .map_or(self.bytes.len(), |off| pos + off);
            let mut text_end = raw_end;
            if text_end > pos && self.bytes[text_end - 1] == b'\r' {
                text_end -= 1;
            }
            if self.last_emitted.is_none_or(|last| idx > last) {
                self.lines.push(ResultLine {
                    line_number: idx + 1,
                    text: decode_line(&self.bytes[pos..text_end]).into_owned(),
                    is_match: false,
                    first_match: None,
                });
                self.last_emitted = Some(idx);
            }
            idx += 1;
            pos = if raw_end < self.bytes.len() {
                raw_end + 1
            } else {
                self.bytes.len()
            };
        }
    }

    fn emit_before(&mut self, line: LineSlice) {
        if self.options.before_context == 0 || line.idx == 0 {
            return;
        }
        let first_before = line.idx.saturating_sub(self.options.before_context);
        let min_unemitted = self.last_emitted.map_or(0, |last| last + 1);
        let start_idx = first_before.max(min_unemitted);
        if start_idx >= line.idx {
            return;
        }
        let count = line.idx - start_idx;
        let mut cursor = line.start;
        for _ in 0..count {
            let prev_nl = cursor.saturating_sub(1);
            cursor = memchr::memrchr(b'\n', &self.bytes[..prev_nl]).map_or(0, |nl| nl + 1);
        }
        let mut pos = cursor;
        for idx in start_idx..line.idx {
            let raw_end = memchr::memchr(b'\n', &self.bytes[pos..])
                .map_or(self.bytes.len(), |off| pos + off);
            let mut text_end = raw_end;
            if text_end > pos && self.bytes[text_end - 1] == b'\r' {
                text_end -= 1;
            }
            self.lines.push(ResultLine {
                line_number: idx + 1,
                text: decode_line(&self.bytes[pos..text_end]).into_owned(),
                is_match: false,
                first_match: None,
            });
            self.last_emitted = Some(idx);
            pos = if raw_end < self.bytes.len() {
                raw_end + 1
            } else {
                self.bytes.len()
            };
        }
    }

    fn finish(mut self) -> Vec<ResultLine> {
        self.flush_after_up_to(usize::MAX);
        self.lines
    }
}

/// Keep a page of matching lines and their existing context without searching again.
pub fn select_matches(file: &mut FileResult, skip: usize, keep: usize, request: &SearchRequest) {
    let mut seen = 0;
    let mut kept = 0;
    let mut first_line = None;
    let mut end_line = 0;
    for line in &mut file.lines {
        if line.is_match {
            if seen >= skip && kept < keep {
                kept += 1;
                first_line.get_or_insert(line.line_number);
                end_line = line.line_number.saturating_add(request.after_context);
            } else {
                line.is_match = false;
                line.first_match = None;
            }
            seen += 1;
        }
    }
    if let Some(first_line) = first_line {
        let start_line = first_line.saturating_sub(request.before_context);
        file.lines
            .retain(|line| line.line_number >= start_line && line.line_number <= end_line);
    } else {
        file.lines.clear();
    }
    file.matched_lines = kept;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_search(
        prepared: &PreparedSearch<'_>,
        rel_path: &str,
        raw_bytes: &[u8],
    ) -> Option<FileResult> {
        let (text, _) = encoding::decode_owned_with_fixups(raw_bytes.to_vec(), EncodingMode::Auto);
        if memchr::memchr(0, text.as_bytes()).is_some() {
            return None;
        }
        let found = FileMatches::find(&text, &prepared.matcher, &prepared.match_options).ok()?;
        let first_match_line = found.first_match_line_number()?;
        if prepared.request.output_mode != SearchOutputMode::Content {
            return Some(FileResult {
                path: rel_path.to_string(),
                lines: Vec::new(),
                source: None,
                first_match_line,
                matched_lines: found.matched_lines(),
            });
        }
        let mut lines = Vec::new();
        found
            .for_each(&prepared.match_options, &prepared.matcher, |emit| {
                match emit {
                    Emit::Match {
                        line_number,
                        content,
                        spans,
                        hidden: false,
                        ..
                    } => lines.push(ResultLine {
                        line_number,
                        text: content.into_owned(),
                        is_match: true,
                        first_match: spans.first().copied(),
                    }),
                    Emit::Match { .. } => {}
                    Emit::Context {
                        line_number,
                        content,
                        ..
                    } => lines.push(ResultLine {
                        line_number,
                        text: content.to_string(),
                        is_match: false,
                        first_match: None,
                    }),
                }
                anyhow::Ok(())
            })
            .ok()?;
        Some(FileResult {
            path: rel_path.to_string(),
            lines,
            first_match_line,
            matched_lines: found.matched_lines(),
            source: None,
        })
    }

    #[test]
    fn ranking_keeps_regex_spans_and_prefers_whole_identifiers() {
        let line = ResultLine {
            line_number: 1,
            text: "sender.send()".into(),
            is_match: true,
            first_match: Some((0, 4)),
        };
        assert_eq!(line.ranking_span("send"), Some((7, 11)));
        assert_eq!(line.ranking_span("^send"), Some((0, 4)));
    }

    #[test]
    fn fast_bytes_path_matches_reference_across_modes_and_context() {
        let content = b"alpha\nbeta hit\ngamma\ndelta hit\nepsilon\nzeta\neta hit\ntheta\r\niota hit\r\nkappa";
        let patterns = [
            "hit",
            "^beta",
            "hit$",
            "^zeta$",
            "[^a]hit",
            r"\bhit\b",
            "ALPHA",
        ];

        for pattern in patterns {
            for ignore_case in [false, true] {
                for output_mode in [
                    SearchOutputMode::Content,
                    SearchOutputMode::FilesWithMatches,
                    SearchOutputMode::Count,
                ] {
                    for context_lines in [0, 1, 2, 3] {
                        if output_mode != SearchOutputMode::Content && context_lines > 0 {
                            continue;
                        }
                        for max_count in [None, Some(1), Some(2)] {
                            let request = SearchRequest {
                                pattern: pattern.to_string(),
                                ignore_case,
                                output_mode,
                                before_context: context_lines,
                                after_context: context_lines,
                                max_count,
                                limit: 100,
                                ..SearchRequest::default()
                            };
                            let prepared = PreparedSearch::new(&request).unwrap();
                            let prescan = prepared
                                .matcher
                                .bytes_prescan()
                                .expect("pattern should use bytes_prescan");
                            let fast = prepared.search_bytes_fast(
                                "sample.txt",
                                content,
                                prescan,
                                content.len().min(BINARY_SNIFF_LEN),
                            );
                            let expected = reference_search(&prepared, "sample.txt", content);
                            assert_eq!(
                                fast.as_ref().map(|r| (r.first_match_line, r.matched_lines, &r.lines)),
                                expected
                                    .as_ref()
                                    .map(|r| (r.first_match_line, r.matched_lines, &r.lines)),
                                "mismatch for pattern={pattern:?} ci={ignore_case} mode={output_mode:?} ctx={context_lines} max={max_count:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn search_file_handles_boms_and_late_nul_bytes() {
        let dir = std::env::temp_dir().join(format!("tgrep-search-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // UTF-8 BOM
        std::fs::write(dir.join("utf8_bom.txt"), b"\xEF\xBB\xBFhello\nworld\n").unwrap();
        // UTF-16LE BOM ("hello\nworld\n")
        let mut utf16 = vec![0xFF, 0xFE];
        for unit in "hello\nworld\n".encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        std::fs::write(dir.join("utf16.txt"), &utf16).unwrap();
        // Late NUL byte past BINARY_SNIFF_LEN must still be skipped as binary.
        let mut late_nul = vec![b'a'; BINARY_SNIFF_LEN + 64];
        late_nul[..5].copy_from_slice(b"hello");
        late_nul[BINARY_SNIFF_LEN + 10] = 0;
        std::fs::write(dir.join("late_nul.txt"), &late_nul).unwrap();

        let request = SearchRequest {
            pattern: "^hello$".to_string(),
            limit: 10,
            ..SearchRequest::default()
        };
        let prepared = PreparedSearch::new(&request).unwrap();

        let bom_hit = prepared.search_file(&dir, "utf8_bom.txt", false).unwrap();
        assert_eq!(bom_hit.first_match_line, 1);
        assert_eq!(bom_hit.lines[0].text, "hello");

        let utf16_hit = prepared.search_file(&dir, "utf16.txt", false).unwrap();
        assert_eq!(utf16_hit.first_match_line, 1);
        assert_eq!(utf16_hit.lines[0].text, "hello");

        assert!(prepared.search_file(&dir, "late_nul.txt", false).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
