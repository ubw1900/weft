use crate::tools::TgrepIndexStore;
use crate::tools::embedding_model::embedding_model;
use crate::tools::tool_permissions::{normalize_windows_tool_path, resolve_external_path};
use crate::{
    AgentTool, Thread, ToolCallEventStream, ToolInput, ToolPermissionContext, ToolPermissionDecision,
    decide_permission_for_path,
};
use acp_thread::MentionUri;
use agent_client_protocol::v2::schema as acp;
use agent_settings::{AgentSettings, ToolRules};
use anyhow::Result;
use collections::{HashMap, HashSet};
use futures::FutureExt as _;
use gpui::{App, Entity, SharedString, Task, WeakEntity};
use project::{Project, ProjectPath, WorktreeSettings};
use schemars::JsonSchema;
use semble_core::{
    StaticEmbedder,
    search::{MatchSource, MatchedFile, ReadRange, rank_chunks},
};
use serde::{Deserialize, Serialize};
use settings::Settings;
use std::{
    ops::RangeInclusive,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tgrep::{FileResult, ResultLine, SearchOutputMode, SearchRequest, SearchScope, WorktreeIndex};
use util::markdown::{MarkdownCodeBlock, MarkdownInlineCode};
use util::paths::PathStyle;
use util::rel_path::RelPath;

/// Searches file contents in the project for a regex or literal text.
///
/// - Local file contents only, not paths. Respects `.gitignore`, includes hidden files, skips binary files and files over 64 MiB. Narrow with `path` or `glob`.
/// - `pattern` selects matches; `rankBy` selects which to show. In `content` mode use `rankBy` even for exact symbols, one file or alternatives joined by `|`. Specify definitions, tests or examples when wanted.
/// - Omit `rankBy` only for non-content modes or exhaustive searches where one missed match matters (deletion/migration checks, bulk edits, all callers, impact audits). Use boundaries (`\b`) or qualifiers, `files_with_matches` if paths suffice, and follow every `nextOffset`.
/// - With `rankBy`, up to 10 matching lines stay in search order with reading hints. Otherwise the first 20,000 matching lines compete across files for up to 10 chunks per page, grouped by file in order of first appearance. Low scores are dropped even on later pages; never infer completeness.
/// - Results show a path and `N: text` per match. With `rankBy`, `(L120-168)` suggests `read_file` bounds from syntax. If absent, choose bounds from the hits. Ranked results show one representative per chunk; `+L130` or `+3 matches` identifies other hits by line or count. Use suggested bounds by default; narrow unrelated code or expand for specific missing control flow or dependencies.
/// - `[already read]` matches source still in context from `read_file` or `low_cost_code_search`. Reuse it directly. `[unread: L131-159,L181-200]` lists only the missing lines; use `read_file` with `ranges: [[131,159],[181,200]]` if needed.
/// - `N- text` marks surrounding lines, not matches. Use `read_file` for complete functions or control flow.
/// - Content output is limited to 64 KiB including notices; other modes allow 1,000,000 bytes before notices. Long content lines show at most 500 characters around the match (`rankBy` prefers a whole identifier), with omitted text marked; use read_file for complete lines.
/// - DO NOT use HTML entities solely to escape characters in the tool parameters.
#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GrepToolInput {
    /// A regex (Rust `regex` syntax; lookaround and backreferences also work), or literal text when `literal` is true.
    /// Do NOT put a path here; it is only matched against file contents.
    pub pattern: String,
    /// Describe the trigger, object, and intended behavior in English (e.g., "restore windows when the application starts"), not just the symbol in `pattern`.
    /// Required by default in `content` mode unless every match is needed. Translate to English regardless of the conversation or pattern language; other languages are rejected.
    #[serde(default)]
    pub rank_by: Option<String>,
    /// A file or directory to search, starting with one of the project's root directory names (for example "backend/src"),
    /// or an absolute path inside one of the project's root directories. For paths outside the project,
    /// use an absolute or `~`-prefixed path. On Windows, Git Bash paths such as `/c/project` are also supported.
    /// External searches follow `read_file` permissions.
    /// When omitted, all project root directories are searched.
    #[serde(default)]
    pub path: Option<String>,
    /// Only search files whose path relative to its project root matches this glob, for example "*.rs" or "src/**/*.{ts,tsx}".
    /// Prefix with `!` to exclude matching files instead.
    #[serde(default)]
    pub glob: Option<String>,
    /// Treat `pattern` as literal text instead of a regex. Prefer this for exact identifiers.
    #[serde(default)]
    pub literal: bool,
    /// Match case-insensitively. Defaults to false. When true, do not list case variants in `pattern`: `camera` already matches `Camera`.
    #[serde(default)]
    pub ignore_case: bool,
    /// `content` (default): matching lines, to find code, inspect call sites, and locate relevant files.
    /// `files_with_matches`: `path:line` once per file, with the 1-based first matching line and no code, to list every file that contains a symbol or text.
    /// `count`: `path:count`, counting matching lines in each complete file, not individual occurrences. Use it to compare totals across files, only when you need the numbers.
    #[serde(default)]
    pub output_mode: GrepOutputMode,
    /// Matching lines to skip in content mode, files in other modes, or code chunks when `rankBy` ranks the results. Defaults to 0.
    /// To continue, pass the returned `nextOffset`, which accounts for byte truncation, and keep the other parameters unchanged.
    /// Unranked results are in root/path/line order. The order is stable while files and indexes are unchanged; restart at 0 after changes.
    #[serde(default)]
    pub offset: usize,
    /// Maximum matching lines in content mode, files in other modes, or code chunks when `rankBy` ranks the results. Defaults to 100; must be greater than 0.
    /// Ranked pages have at most 10 code chunks whatever the limit, so omit it when ranking. Byte limits may return fewer.
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GrepOutputMode {
    #[default]
    Content,
    FilesWithMatches,
    Count,
}

impl GrepToolInput {
    fn limit(&self) -> u32 {
        self.limit.unwrap_or(DEFAULT_LIMIT)
    }

    fn ranking_query(&self) -> Option<&str> {
        self.rank_by
            .as_deref()
            .filter(|query| self.output_mode == GrepOutputMode::Content && !query.trim().is_empty())
    }
}

const DEFAULT_LIMIT: u32 = 100;
/// Models often pass a line-sized `limit`, and too many ranked chunks cost more than unranked lines.
const MAX_RANKED_CHUNKS: u32 = 10;
/// Results this short are cheaper to read than to rank.
const MAX_UNRANKED_LINES: usize = 10;
// Omit fragmented hints rather than listing only some of the missing lines.
const MAX_READ_HINT_BYTES: usize = 96;
// shortcut: matches past this many lines in path order are not ranked, raise it if broad patterns miss relevant files.
const MAX_RANKED_LINES: usize = 20_000;
/// Shared across roots; a broad query must not pin thousands of complete files.
const MAX_SOURCE_BYTES: usize = 16 * 1024 * 1024;
const MAX_LINE_CHARS: usize = 500;
const MAX_OUTPUT_BYTES: usize = 1_000_000;
const MAX_CONTENT_OUTPUT_BYTES: usize = 64 * 1024;
// Keep pagination and cropping notices inside the content output budget.
const CONTENT_NOTICE_BYTES: usize = 512;
/// Shared with the UI so both range notes and older `(+K ...)` notes are skipped as non-code.
pub const GREP_CHUNK_NOTE_PREFIX: &str = "  (";

pub struct GrepTool {
    project: Entity<Project>,
    thread: WeakEntity<Thread>,
}

impl GrepTool {
    pub fn new(project: Entity<Project>, thread: WeakEntity<Thread>) -> Self {
        Self { project, thread }
    }
}

struct FileReads {
    mtime: fs::MTime,
    outputs: Vec<Arc<str>>,
}

struct ReadHint {
    mtime: fs::MTime,
    text: String,
}

impl FileReads {
    fn in_context(thread: &Thread, cx: &App) -> HashMap<PathBuf, Self> {
        let project = thread.project().read(cx);
        let log = thread.action_log().read(cx);
        let mut reads = HashMap::default();
        for (path, text) in thread.file_reads_in_context(None) {
            let native = normalize_windows_tool_path(path, project.path_style(cx));
            let path = native.as_deref().unwrap_or(path);
            let Some(path) = project
                .find_project_path(path, cx)
                .and_then(|path| project.absolute_path(&path, cx))
                .or_else(|| resolve_external_path(project, Path::new(path), cx))
            else {
                continue;
            };
            let Some(mtime) = log.file_read_time(&path) else {
                continue;
            };
            reads
                .entry(path)
                .or_insert_with(|| Self {
                    mtime,
                    outputs: Vec::new(),
                })
                .outputs
                .push(text);
        }
        reads
    }

    fn read_hint(&self, file: &FileResult, range: &RangeInclusive<usize>) -> Option<ReadHint> {
        // Never reopen a file just for a hint when the search source budget was exhausted.
        let source = file.source.as_deref()?;
        let first = range.start().checked_sub(1)?;
        let count = range.end().checked_sub(first)?;
        let mut missing = source
            .lines()
            .skip(first)
            .take(count)
            .map(Some)
            .collect::<Vec<_>>();
        if count == 0 || missing.len() != count {
            return None;
        }
        let mut remaining = count;
        for output in self.outputs.iter().rev() {
            for (number, text) in super::read_file_tool::complete_read_lines(output) {
                if number > *range.end() {
                    break;
                }
                if let Some(index) = number.checked_sub(*range.start())
                    && let Some(line) = missing.get_mut(index)
                    && *line == Some(text)
                {
                    *line = None;
                    remaining -= 1;
                    if remaining == 0 {
                        return Some(ReadHint {
                            mtime: self.mtime,
                            text: " [already read]".into(),
                        });
                    }
                }
            }
        }
        if remaining == count {
            return None;
        }

        let mut text = String::from(" [unread: ");
        let mut start = *range.start();
        for run in missing.chunk_by(|left, right| left.is_some() == right.is_some()) {
            let end = start + run.len() - 1;
            if matches!(run.first(), Some(Some(_))) {
                text.push_str(&format!("L{start}"));
                if start != end {
                    text.push_str(&format!("-{end}"));
                }
                text.push(',');
                if text.len() > MAX_READ_HINT_BYTES {
                    return None;
                }
            }
            start = end + 1;
        }
        text.pop();
        text.push(']');
        Some(ReadHint {
            mtime: self.mtime,
            text,
        })
    }
}

/// One project root to search.
struct SearchTarget {
    root_name: String,
    abs_path: PathBuf,
    index: Arc<WorktreeIndex>,
    index_loaded: Option<async_channel::Receiver<()>>,
    scope: SearchScope,
    global_settings: WorktreeSettings,
    worktree_settings: WorktreeSettings,
    external_read_rules: Option<ToolRules>,
}

impl SearchTarget {
    /// Paths hidden by the `file_scan_exclusions` and `private_files` settings.
    fn is_excluded(&self, rel_path: &str) -> bool {
        RelPath::from_unix_str(rel_path).map_or(true, |path| {
            let excluded = self.global_settings.is_path_excluded(path)
                || self.global_settings.is_path_private(path)
                || self.worktree_settings.is_path_excluded(path)
                || self.worktree_settings.is_path_private(path);
            let restricted = self.external_read_rules.as_ref().is_some_and(|rules| {
                let full_path = self.abs_path.join(rel_path).to_string_lossy().into_owned();
                let normalized = crate::tool_permissions::normalize_path(&full_path);
                rules
                    .always_deny
                    .iter()
                    .chain(&rules.always_confirm)
                    .any(|rule| rule.is_match(&full_path) || rule.is_match(&normalized))
            });
            excluded || restricted
        })
    }
}

/// Sets the flag when dropped, which stops a search running in the background.
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl AgentTool for GrepTool {
    type Input = GrepToolInput;
    type Output = String;

    const NAME: &'static str = "grep";

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Search
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        match input {
            Ok(input) => {
                let pattern = MarkdownInlineCode(&input.pattern);
                let case_info = if input.ignore_case {
                    " (忽略大小写)"
                } else {
                    ""
                };
                format!("搜索 {pattern}{case_info}")
            }
            Err(_) => "搜索文件内容".into(),
        }
        .into()
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        let project = self.project.clone();
        let settings = AgentSettings::get_global(cx);
        let before_context = settings.grep_context_before;
        let after_context = settings.grep_context_after;
        cx.spawn(async move |cx| {
            let input = input.recv().await.map_err(|e| e.to_string())?;
            if input.limit == Some(0) {
                return Err("`limit` must be greater than 0".to_string());
            }
            // The ranking model only understands English well.
            if input.rank_by.as_deref().is_some_and(|query| {
                query
                    .chars()
                    .any(|char| char.is_alphabetic() && !char.is_ascii())
            }) {
                return Err(
                    "`rankBy` must be written in English. Translate it and search again; `pattern` can stay in any language."
                        .to_string(),
                );
            }
            let native_path = input.path.as_deref().and_then(|path| {
                project.read_with(cx, |project, cx| {
                    normalize_windows_tool_path(path, project.path_style(cx))
                })
            });
            let search_path = native_path.as_deref().or(input.path.as_deref());
            let external_path = search_path.and_then(|path| {
                project.read_with(cx, |project, cx| {
                    resolve_external_path(project, Path::new(path), cx)
                })
            });
            if event_stream.project_only
                && let Some(path) = search_path.filter(|path| !matches!(*path, "" | "." | "./"))
            {
                project.read_with(cx, |project, cx| {
                    super::low_cost_code_search_tool::check_project_path(project, path, cx)
                })?;
            }
            let external_target = if let Some(abs_path) = external_path {
                let requested_path = input.path.as_deref().unwrap();
                let fs = project.read_with(cx, |project, _| project.fs().clone());
                let metadata = fs
                    .metadata(&abs_path)
                    .await
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| format!("{requested_path} not found"))?;
                let (settings, rules, authorize) = cx.update(|cx| {
                    let settings = WorktreeSettings::get_global(cx).clone();
                    let name = abs_path.file_name().and_then(|name| name.to_str());
                    if name
                        .and_then(|name| RelPath::from_unix_str(name).ok())
                        .is_some_and(|name| {
                            settings.is_path_private(name) || settings.is_path_excluded(name)
                        })
                    {
                        return Err(format!(
                            "Cannot search excluded or private path: {requested_path}"
                        ));
                    }
                    let agent_settings = AgentSettings::get_global(cx);
                    let mut rules = agent_settings
                        .tool_permissions
                        .tools
                        .get("read_file")
                        .cloned();
                    if let Some(rules) = &mut rules {
                        let normalized = crate::tool_permissions::normalize_path(requested_path);
                        let native = search_path.unwrap_or(requested_path);
                        let normalized_native = crate::tool_permissions::normalize_path(native);
                        rules.always_confirm.retain(|rule| {
                            !rule.is_match(requested_path)
                                && !rule.is_match(&normalized)
                                && !rule.is_match(native)
                                && !rule.is_match(&normalized_native)
                        });
                    }
                    let decision = crate::most_restrictive(
                        decide_permission_for_path("read_file", requested_path, agent_settings),
                        decide_permission_for_path(
                            "read_file",
                            search_path.unwrap_or(requested_path),
                            agent_settings,
                        ),
                    );
                    let authorize = match decision {
                        ToolPermissionDecision::Allow => None,
                        ToolPermissionDecision::Deny(reason) => return Err(reason),
                        ToolPermissionDecision::Confirm => {
                            let context = ToolPermissionContext::new(
                                "read_file",
                                vec![requested_path.to_string()],
                            );
                            Some(event_stream.authorize_always_prompt(
                                format!("Search {}", MarkdownInlineCode(requested_path)),
                                context,
                                cx,
                            ))
                        }
                    };
                    Ok((settings, rules, authorize))
                })?;
                if let Some(authorize) = authorize {
                    authorize.await.map_err(|error| error.to_string())?;
                }
                let (root, scope) = if metadata.is_dir {
                    (abs_path, SearchScope::Root)
                } else {
                    let name = abs_path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .ok_or_else(|| format!("Cannot search {requested_path}"))?
                        .to_string();
                    let parent = abs_path
                        .parent()
                        .ok_or_else(|| format!("Cannot search {requested_path}"))?
                        .to_path_buf();
                    (parent, SearchScope::File(name))
                };
                Some(SearchTarget {
                    root_name: root.to_string_lossy().into_owned(),
                    index: Arc::new(WorktreeIndex::new(
                        root.clone(),
                        &paths::data_dir().join("tgrep-index"),
                    )),
                    abs_path: root,
                    index_loaded: None,
                    scope,
                    global_settings: settings.clone(),
                    worktree_settings: settings,
                    external_read_rules: if metadata.is_dir { rules } else { None },
                })
            } else {
                None
            };
            let restrict_external_files = external_target.as_ref().is_some_and(|target| {
                target.external_read_rules.as_ref().is_some_and(|rules| {
                    !rules.always_deny.is_empty() || !rules.always_confirm.is_empty()
                })
            });
            let targets = Arc::new(match external_target {
                Some(target) => vec![target],
                None => cx.update(|cx| resolve_targets(&project, search_path, cx))?,
            });
            let ranking = input.ranking_query().map(str::to_owned);

            let cancel = CancelOnDrop(Arc::new(AtomicBool::new(false)));
            let request = SearchRequest {
                pattern: input.pattern.clone(),
                fixed_strings: input.literal,
                ignore_case: input.ignore_case,
                before_context,
                after_context,
                globs: input.glob.iter().cloned().collect(),
                hidden: true,
                output_mode: match input.output_mode {
                    GrepOutputMode::Content => SearchOutputMode::Content,
                    GrepOutputMode::FilesWithMatches => SearchOutputMode::FilesWithMatches,
                    GrepOutputMode::Count => SearchOutputMode::Count,
                },
                offset: input.offset,
                limit: input.limit() as usize,
                ..SearchRequest::default()
            };
            let executor = cx.background_executor().clone();
            let rank_matches = ranking.is_some();
            let run_search = {
                let executor = executor.clone();
                let cancel = cancel.0.clone();
                move |request: SearchRequest| {
                    let targets = targets.clone();
                    let cancel = cancel.clone();
                    executor.spawn(async move {
                        // An index that could not be loaded falls back to
                        // scanning the filesystem.
                        for target in targets.iter() {
                            if let Some(loaded) = &target.index_loaded {
                                let _ = loaded.recv().await;
                            }
                        }
                        search_targets(&targets, request, rank_matches, &cancel)
                    })
                }
            };
            let ranked_limit = input.limit().min(MAX_RANKED_CHUNKS) as usize;
            let results = {
                let cancel = cancel.0.clone();
                let search = async {
                    if let Some(query) = ranking {
                        let mut results = run_search(SearchRequest {
                            offset: 0,
                            limit: MAX_RANKED_LINES,
                            ..request.clone()
                        })
                        .await?;
                        let matched_lines = results.matched_lines();
                        if matched_lines == 0 {
                            return Ok(results);
                        }
                        // Decide before pagination so every offset uses the same unit (lines or chunks).
                        let model = if matched_lines <= MAX_UNRANKED_LINES {
                            None
                        } else {
                            Some(cx.update(embedding_model).await.map_err(|error| {
                                anyhow::anyhow!("Failed to load the ranking model: {error:#}")
                            })?)
                        };
                        let reads = self.thread.upgrade().map_or_else(HashMap::default, |thread| {
                            thread.read_with(cx, FileReads::in_context)
                        });
                        let fs = project.read_with(cx, |project, _| project.fs().clone());
                        return executor
                            .spawn(async move {
                                if let Some(model) = model {
                                    results = rank_results(
                                        results,
                                        &model,
                                        &query,
                                        &request,
                                        ranked_limit,
                                        &cancel,
                                        &reads,
                                    )?;
                                } else {
                                    if request.offset > 0 || matched_lines > request.limit {
                                        results.select_line_page(&request, matched_lines);
                                    }
                                    results.add_snippet_ranges(&query, &cancel, &reads)?;
                                }
                                results.verify_read_times(fs.as_ref()).await;
                                Ok(results)
                            })
                            .await;
                    }
                    run_search(request).await
                };
                let mut search = std::pin::pin!(search.fuse());
                futures::select! {
                    results = search => results.map_err(|error| format!("{error:#}"))?,
                    _ = event_stream.cancelled_by_user().fuse() => {
                        return Err("Search cancelled by user".to_string());
                    }
                }
            };
            drop(cancel);

            let (mut output, status) = render_results(&results, &input, after_context);
            if event_stream.project_only && let Some(thread) = self.thread.upgrade() {
                thread.update(cx, |thread, _| {
                    thread.context_search_greps.record(&input, &results, status);
                });
            }
            if restrict_external_files {
                let notice = "\n\n[External directory search excludes files matching read_file deny or unapproved confirm rules.]";
                output.text.push_str(notice);
                output.content.push(acp::ToolCallContent::from(acp::ContentBlock::Text(
                    acp::TextContent::new(notice),
                )));
            }
            if !output.content.is_empty() {
                event_stream.update_fields(|update| {
                    update.content(output.content).locations(output.locations)
                });
            }
            Ok(output.text)
        })
    }
}

/// Resolve the requested `path` to the roots, and the part of each root, to search.
fn resolve_targets(
    project: &Entity<Project>,
    path: Option<&str>,
    cx: &mut App,
) -> Result<Vec<SearchTarget>, String> {
    if !project.read(cx).is_local() {
        return Err("The grep tool is only available for local projects.".to_string());
    }
    let requested = path
        .map(|path| path.replace('\\', "/"))
        .map(|path| path.trim_matches('/').to_string())
        .filter(|path| !path.is_empty() && path != ".");
    let absolute = path
        .filter(|path| project.read(cx).path_style(cx).is_absolute(Path::new(path)))
        .and_then(|path| project.read(cx).find_project_path(path, cx));

    let worktrees = project.read(cx).visible_worktrees(cx).collect::<Vec<_>>();
    let mut selected = Vec::new();
    for worktree in &worktrees {
        let snapshot = worktree.read(cx);
        let root_name = snapshot.root_name_str().to_string();
        let scope = match &requested {
            None => SearchScope::Root,
            Some(path) => {
                let rest = if let Some(project_path) = &absolute {
                    if project_path.worktree_id != snapshot.id() {
                        continue;
                    }
                    project_path.path.as_unix_str()
                } else if *path == root_name {
                    ""
                } else if let Some(rest) = path.strip_prefix(&format!("{root_name}/")) {
                    rest
                } else {
                    continue;
                };
                let rel_path = RelPath::new(Path::new(rest), PathStyle::Unix)
                    .map_err(|error| format!("Invalid path {path:?}: {error}"))?;
                if rel_path.is_empty() {
                    SearchScope::Root
                } else {
                    match snapshot.entry_for_path(&rel_path) {
                        Some(entry) if entry.is_dir() => {
                            SearchScope::Directory(rel_path.as_unix_str().to_string())
                        }
                        Some(_) => SearchScope::File(rel_path.as_unix_str().to_string()),
                        None => {
                            return Err(format!("Path {path:?} does not exist in the project."));
                        }
                    }
                }
            }
        };
        selected.push((worktree.clone(), root_name, scope));
    }
    if selected.is_empty() {
        let root_names = worktrees
            .iter()
            .map(|worktree| worktree.read(cx).root_name_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(match path {
            Some(path) if !worktrees.is_empty() => format!(
                "Path {path:?} was not found in the current project. It must start with a project root directory name ({root_names}) or be an absolute path inside one."
            ),
            _ => "The project has no directories to search.".to_string(),
        });
    }

    let store = TgrepIndexStore::global(cx);
    let global_settings = WorktreeSettings::get_global(cx).clone();
    let mut targets = Vec::with_capacity(selected.len());
    for (worktree, root_name, mut scope) in selected {
        let snapshot = worktree.read(cx);
        let worktree_id = snapshot.id();
        let is_single_file = snapshot.is_single_file();
        let mut abs_path = snapshot.abs_path().to_path_buf();
        let worktree_settings = WorktreeSettings::get(
            Some(
                (&ProjectPath {
                    worktree_id,
                    path: RelPath::empty_arc(),
                })
                    .into(),
            ),
            cx,
        )
        .clone();
        let (index, index_loaded) = if is_single_file {
            // A single-file worktree is scanned from its parent directory
            // rather than indexing that whole directory.
            let file_name = abs_path
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_string)
                .ok_or_else(|| format!("Cannot search {}", abs_path.display()))?;
            scope = SearchScope::File(file_name);
            abs_path.pop();
            (
                Arc::new(WorktreeIndex::new(
                    abs_path.clone(),
                    &paths::data_dir().join("tgrep-index"),
                )),
                None,
            )
        } else {
            let (index, loaded) = store.update(cx, |store, cx| {
                store.index_for_worktree(project, &worktree, cx)
            });
            (index, Some(loaded))
        };
        targets.push(SearchTarget {
            root_name,
            abs_path,
            index,
            index_loaded,
            scope,
            global_settings: global_settings.clone(),
            worktree_settings,
            external_read_rules: None,
        });
    }
    targets.sort_by(|left, right| {
        left.root_name
            .cmp(&right.root_name)
            .then_with(|| left.abs_path.cmp(&right.abs_path))
    });
    Ok(targets)
}

struct TargetResults {
    root_name: String,
    abs_path: PathBuf,
    files: Vec<FileResult>,
    snippets: Vec<Snippet>,
}

struct Snippet {
    file_index: usize,
    match_index: usize,
    ranked_end: Option<usize>,
    note: Option<String>,
    // Only compact notes whose other hits are all representatives on the complete page.
    visible_range: Option<ReadRange>,
    read_hint: Option<ReadHint>,
}

impl TargetResults {
    fn snippet(&self, file_index: usize, line_index: usize) -> Option<&Snippet> {
        self.snippets.iter().find(|snippet| {
            snippet.file_index == file_index && snippet.match_index == line_index
        })
    }

    fn matched_file<'a>(&self, file: &'a FileResult) -> MatchedFile<'a> {
        let (lines, spans) = file
            .lines
            .iter()
            .filter(|line| line.is_match)
            .map(|line| (line.line_number, line.first_match))
            .unzip();
        MatchedFile {
            source: match file.source.as_deref() {
                Some(text) => MatchSource::Text(text),
                None => MatchSource::Reload(tgrep::read_search_source),
            },
            relative_path: file.path.clone(),
            absolute_path: self.abs_path.join(&file.path),
            lines,
            spans,
        }
    }
}

struct SearchResults {
    targets: Vec<TargetResults>,
    limit_reached: bool,
    ranked_from: Option<RankedFrom>,
}

/// The matches a ranked page was chosen from.
struct RankedFrom {
    lines: usize,
    files: usize,
    chunks: usize,
    limit_reached: bool,
}

impl SearchResults {
    fn select_line_page(&mut self, request: &SearchRequest, matched_lines: usize) {
        let mut skip = request.offset;
        let mut remaining = request.limit;
        self.limit_reached = matched_lines > skip.saturating_add(remaining);
        for target in &mut self.targets {
            target.files.retain_mut(|file| {
                let skipped = skip.min(file.matched_lines);
                skip -= skipped;
                let keep = remaining.min(file.matched_lines - skipped);
                if keep == 0 {
                    return false;
                }
                remaining -= keep;
                tgrep::select_matches(file, skipped, keep, request);
                true
            });
        }
    }

    async fn verify_read_times(&mut self, fs: &dyn fs::Fs) {
        let mut versions = HashMap::default();
        for target in &mut self.targets {
            for snippet in &mut target.snippets {
                let Some(hint) = &snippet.read_hint else {
                    continue;
                };
                let Some(file) = target.files.get(snippet.file_index) else {
                    snippet.read_hint = None;
                    continue;
                };
                let path = target.abs_path.join(&file.path);
                let current = if let Some(version) = versions.get(&path) {
                    *version
                } else {
                    let version = match fs.metadata(&path).await {
                        Ok(metadata) => metadata.map(|metadata| metadata.mtime),
                        Err(error) => {
                            log::debug!("Cannot verify prior read of {}: {error}", path.display());
                            None
                        }
                    };
                    versions.insert(path, version);
                    version
                };
                if current != Some(hint.mtime) {
                    snippet.read_hint = None;
                }
            }
        }
    }

    fn add_snippet_ranges(
        &mut self,
        query: &str,
        cancel: &AtomicBool,
        reads: &HashMap<PathBuf, FileReads>,
    ) -> Result<()> {
        for target in &mut self.targets {
            for (file_index, file) in target.files.iter().enumerate() {
                anyhow::ensure!(!cancel.load(Ordering::Relaxed), "search cancelled");
                let matched = target.matched_file(file);
                let mut shown_ranges = Vec::new();
                for (line, range) in matched.snippet_ranges(query)? {
                    let bounds = range.bounds();
                    if shown_ranges.contains(bounds) {
                        continue;
                    }
                    shown_ranges.push(bounds.clone());
                    let match_index = file.lines.partition_point(|row| row.line_number < line);
                    let (note, read_hint) =
                        chunk_note(bounds, std::iter::empty(), &file.lines, || {
                            reads.get(&matched.absolute_path)?.read_hint(file, bounds)
                        });
                    target.snippets.push(Snippet {
                        file_index,
                        match_index,
                        ranked_end: None,
                        visible_range: note.as_ref().map(|_| range),
                        note,
                        read_hint,
                    });
                }
            }
        }
        Ok(())
    }

    fn matched_lines(&self) -> usize {
        self.targets
            .iter()
            .flat_map(|target| &target.files)
            .map(|file| file.matched_lines)
            .sum()
    }
}

/// Search the targets in order, sharing one offset and result limit.
fn search_targets(
    targets: &[SearchTarget],
    mut request: SearchRequest,
    rank_matches: bool,
    cancel: &AtomicBool,
) -> Result<SearchResults> {
    if rank_matches {
        request.source_budget = Some(Arc::new(AtomicUsize::new(MAX_SOURCE_BYTES)));
    }
    let limit = request.limit;
    let mut entries = 0;
    let mut results = Vec::new();
    let mut limit_reached = false;
    for target in targets {
        request.scope = target.scope.clone();
        request.limit = limit - entries;
        let mut output = target.index.search(
            &request,
            &|rel_path: &str| target.is_excluded(rel_path),
            cancel,
        )?;
        // The syntax lookup and long-line crop must point at the same occurrence.
        if rank_matches {
            for line in output.files.iter_mut().flat_map(|file| &mut file.lines) {
                if line.is_match {
                    line.first_match = line.ranking_span(&request.pattern);
                }
            }
        }
        request.offset -= output.skipped_entries;
        entries += match request.output_mode {
            SearchOutputMode::Content => output
                .files
                .iter()
                .map(|file| file.matched_lines)
                .sum::<usize>(),
            SearchOutputMode::FilesWithMatches | SearchOutputMode::Count => output.files.len(),
        };
        results.push(TargetResults {
            root_name: target.root_name.clone(),
            abs_path: target.abs_path.clone(),
            files: output.files,
            snippets: Vec::new(),
        });
        if output.limit_reached {
            limit_reached = true;
            break;
        }
    }
    Ok(SearchResults {
        targets: results,
        limit_reached,
        ranked_from: None,
    })
}

/// Keep rank order until the byte cutoff so `nextOffset` resumes at the first omitted chunk.
fn rank_results(
    results: SearchResults,
    embedder: &StaticEmbedder,
    query: &str,
    request: &SearchRequest,
    limit: usize,
    cancel: &AtomicBool,
    reads: &HashMap<PathBuf, FileReads>,
) -> Result<SearchResults> {
    let offset = request.offset;
    let files = results
        .targets
        .iter()
        .flat_map(|target| target.files.iter().map(move |file| (target, file)))
        .collect::<Vec<_>>();
    let matched = files
        .iter()
        .map(|(target, file)| target.matched_file(file))
        .collect::<Vec<_>>();
    let ranked = rank_chunks(
        embedder,
        query,
        &matched,
        offset..offset.saturating_add(limit),
        cancel,
    )?;
    anyhow::ensure!(!cancel.load(Ordering::Relaxed), "search cancelled");
    let page = &ranked.chunks;
    let context_range = |line: usize| {
        line.saturating_sub(request.before_context)..=line.saturating_add(request.after_context)
    };
    let mut targets = Vec::new();
    let mut shown_ranges = Vec::new();
    for group in page.chunk_by(|left, right| left.file == right.file) {
        let Some((target, file)) = group.first().and_then(|chunk| files.get(chunk.file)) else {
            continue;
        };
        let mut lines = Vec::new();
        let mut snippets = Vec::with_capacity(group.len());
        for chunk in group {
            let first_row = lines.len();
            let context = context_range(chunk.line);
            let first = file
                .lines
                .partition_point(|line| line.line_number < *context.start());
            for line in file
                .lines
                .iter()
                .skip(first)
                .take_while(|line| line.line_number <= *context.end())
            {
                let is_match = line.line_number == chunk.line;
                // Assign overlaps to the nearest representative, even if the file recurs later in rank order.
                if !is_match
                    && page
                        .iter()
                        .filter(|other| {
                            other.file == chunk.file
                                && context_range(other.line).contains(&line.line_number)
                        })
                        .min_by_key(|other| other.line.abs_diff(line.line_number))
                        .is_some_and(|nearest| nearest.line != chunk.line)
                {
                    continue;
                }
                lines.push(ResultLine {
                    is_match,
                    ..line.clone()
                });
            }
            let displayed = &lines[first_row..];
            let match_index =
                first_row + displayed.partition_point(|line| line.line_number < chunk.line);
            let (note, visible_range, read_hint) = if let Some(scope) = &chunk.read_range
                && !shown_ranges.contains(&(chunk.file, scope.bounds()))
            {
                let range = scope.bounds();
                shown_ranges.push((chunk.file, range));
                let first = file
                    .lines
                    .partition_point(|line| line.line_number < *range.start());
                let others = file.lines[first..]
                    .iter()
                    .take_while(|line| line.line_number <= *range.end())
                    .filter(|line| line.is_match && line.line_number != chunk.line)
                    .map(|line| line.line_number);
                let all_visible = others.clone().all(|number| {
                    page.iter()
                        .any(|other| other.file == chunk.file && other.line == number)
                });
                let (note, read_hint) = chunk_note(range, others, displayed, || {
                    let path = &matched.get(chunk.file)?.absolute_path;
                    reads.get(path)?.read_hint(file, range)
                });
                let visible_range = (all_visible && note.is_some()).then(|| scope.clone());
                (note, visible_range, read_hint)
            } else if chunk.read_range.is_none() {
                let others = chunk
                    .lines
                    .iter()
                    .copied()
                    .filter(|line| *line != chunk.line);
                (format_chunk_note(None, others), None, None)
            } else {
                (None, None, None)
            };
            snippets.push(Snippet {
                file_index: 0,
                match_index,
                ranked_end: Some(lines.len()),
                note,
                visible_range,
                read_hint,
            });
        }
        targets.push(TargetResults {
            root_name: target.root_name.clone(),
            abs_path: target.abs_path.clone(),
            files: vec![FileResult {
                path: file.path.clone(),
                source: None,
                matched_lines: group.len(),
                lines,
                first_match_line: file.first_match_line,
            }],
            snippets,
        });
    }
    Ok(SearchResults {
        targets,
        limit_reached: ranked.has_more,
        ranked_from: Some(RankedFrom {
            lines: results.matched_lines(),
            files: files.len(),
            chunks: ranked.total,
            limit_reached: results.limit_reached,
        }),
    })
}

struct RenderedResults {
    text: String,
    content: Vec<acp::ToolCallContent>,
    locations: Vec<acp::ToolCallLocation>,
}

#[derive(Default)]
struct RenderStatus {
    shown_entries: usize,
    output_full: bool,
    lines_truncated: bool,
}

#[derive(Default)]
struct GrepHistoryEntry {
    query: String,
    covered: usize,
    complete: bool,
    ranked: bool,
    hits: Vec<HistoryHit>,
}

struct HistoryHit {
    location: String,
    preview: Option<(String, usize, String)>,
}

#[derive(Default)]
pub(crate) struct GrepHistory {
    entries: Vec<GrepHistoryEntry>,
    omitted: bool,
}

impl GrepHistory {
    const MAX_BYTES: usize = 1024;
    const OMITTED: &'static str = "\n[Some queries omitted]";
    const ENTRY_OVERHEAD: usize = "\n [no matches]".len();

    fn record(&mut self, input: &GrepToolInput, results: &SearchResults, status: RenderStatus) {
        // Quote model-supplied fields so even multiline regexes stay on a single line.
        let mut query = format!("{:?}", input.pattern);
        if results.ranked_from.is_some()
            && let Some(rank_by) = input.ranking_query()
        {
            query.push_str(&format!(" rankBy={rank_by:?}"));
        }
        if let Some(path) = input.path.as_deref()
            && !matches!(path, "" | "." | "./")
        {
            query.push_str(&format!(" path={path:?}"));
        }
        if let Some(glob) = &input.glob {
            query.push_str(&format!(" glob={glob:?}"));
        }
        if input.literal {
            query.push_str(" literal");
        }
        if input.ignore_case {
            query.push_str(" ignoreCase");
        }
        query.push_str(match input.output_mode {
            GrepOutputMode::Content => "",
            GrepOutputMode::FilesWithMatches => " files_with_matches",
            GrepOutputMode::Count => " count",
        });
        let mut reserved = Self::OMITTED.len();
        for entry in &mut self.entries {
            if entry.query == query {
                entry.include_page(input, results, status);
                return;
            }
            reserved += entry.query.len() + Self::ENTRY_OVERHEAD;
        }
        if reserved + query.len() + Self::ENTRY_OVERHEAD > Self::MAX_BYTES {
            self.omitted = true;
            return;
        }
        let mut entry = GrepHistoryEntry {
            query,
            ..Default::default()
        };
        entry.include_page(input, results, status);
        self.entries.push(entry);
    }

    pub(crate) fn render(&self, read_ranges: &HashMap<String, Vec<[usize; 2]>>) -> String {
        // Keep search coverage even when locations or previews don't fit.
        let mut remaining = Self::MAX_BYTES - Self::OMITTED.len();
        let mut omitted = self.omitted;
        let mut rows = Vec::new();
        for entry in &self.entries {
            let status = if entry.ranked {
                "ranked"
            } else if !entry.complete {
                "partial"
            } else if entry.covered == 0 {
                "no matches"
            } else {
                "complete"
            };
            let mut header = format!("\n{} [{status}", entry.query);
            if !entry.complete && entry.covered > 0 {
                header.push_str(&format!(", nextOffset={}", entry.covered));
            }
            let mut reserved = header.len() + 1;
            if entry.covered > 0 {
                reserved += format!(", {0}/{0} shown", entry.covered).len();
            }
            if reserved > remaining {
                omitted = true;
                continue;
            }
            remaining -= reserved;
            rows.push((entry, header));
        }

        let mut history = String::new();
        let mut previews = Vec::new();
        for (entry, header) in rows {
            let mut locations = String::new();
            let mut shown = 0;
            for hit in &entry.hits {
                if hit.location.len() > remaining {
                    break;
                }
                remaining -= hit.location.len();
                locations.push_str(&hit.location);
                shown += 1;
                if let Some(preview) = &hit.preview {
                    previews.push(preview);
                }
            }
            history.push_str(&header);
            if shown < entry.covered {
                history.push_str(&format!(", {shown}/{} shown", entry.covered));
            }
            history.push(']');
            history.push_str(&locations);
        }
        if omitted {
            history.push_str(Self::OMITTED);
        }
        let mut seen = HashSet::default();
        for (path, line, text) in previews {
            if read_ranges.get(path).is_some_and(|ranges| {
                ranges.iter().any(|[start, end]| start <= line && line <= end)
            }) || !seen.insert((path, line)) {
                continue;
            }
            let preview = format!("\n  {}:{line}: {text}", path.escape_debug());
            if history.len() + preview.len() <= Self::MAX_BYTES {
                history.push_str(&preview);
            }
        }
        debug_assert!(history.len() <= Self::MAX_BYTES && !history.contains("\n\n"));
        history
    }
}

impl GrepHistoryEntry {
    fn include_page(
        &mut self,
        input: &GrepToolInput,
        results: &SearchResults,
        status: RenderStatus,
    ) {
        // Even the final ranked page can omit low-scoring matches.
        self.ranked |= results.ranked_from.is_some();
        if input.offset > self.covered || self.complete {
            return;
        }
        let skip = self.covered - input.offset;
        let end = input.offset.saturating_add(status.shown_entries);
        self.complete = end >= self.covered && !results.limit_reached && !status.output_full;
        if self.hits.len() == self.covered {
            let mut remaining = GrepHistory::MAX_BYTES
                - self.hits.iter().map(|hit| hit.location.len()).sum::<usize>();
            let mut last_file = None;
            let separator = if input.output_mode == GrepOutputMode::Count {
                '='
            } else {
                ':'
            };
            for (root, path, value, text) in results
                .history_hits(input.output_mode)
                .take(status.shown_entries)
                .skip(skip)
            {
                let location = if last_file == Some((root, path)) {
                    format!(",{value}")
                } else {
                    format!(
                        " {}/{}{separator}{value}",
                        root.escape_debug(),
                        path.escape_debug()
                    )
                };
                if location.len() > remaining {
                    break;
                }
                remaining -= location.len();
                let preview = text
                    .filter(|text| {
                        text.len() <= GrepHistory::MAX_BYTES && !text.contains(['\n', '\r'])
                    })
                    .map(|text| (format!("{root}/{path}"), value, text.to_owned()));
                self.hits.push(HistoryHit { location, preview });
                last_file = Some((root, path));
            }
        }
        self.covered = self.covered.max(end);
    }
}

impl SearchResults {
    fn history_hits(
        &self,
        mode: GrepOutputMode,
    ) -> impl Iterator<Item = (&str, &str, usize, Option<&str>)> {
        self.targets.iter().flat_map(move |target| {
            target.files.iter().flat_map(move |file| {
                let summary = match mode {
                    GrepOutputMode::Content => None,
                    GrepOutputMode::FilesWithMatches => Some(file.first_match_line),
                    GrepOutputMode::Count => Some(file.matched_lines),
                };
                let matches = file
                    .lines
                    .iter()
                    .filter(move |line| summary.is_none() && line.is_match)
                    .map(|line| (line.line_number, Some(line.text.as_str())));
                summary
                    .into_iter()
                    .map(|value| (value, None))
                    .chain(matches)
                    .map(move |(value, text)| {
                        (target.root_name.as_str(), file.path.as_str(), value, text)
                    })
            })
        })
    }
}

struct SelectedFile<'a> {
    target: &'a TargetResults,
    file_index: usize,
    file: &'a FileResult,
    show_header: bool,
    lines: Vec<usize>,
}

fn render_results(
    results: &SearchResults,
    input: &GrepToolInput,
    after_context: usize,
) -> (RenderedResults, RenderStatus) {
    let mut output = RenderedResults {
        text: String::new(),
        content: Vec::new(),
        locations: Vec::new(),
    };
    let status = if input.output_mode == GrepOutputMode::Content {
        render_content_results(results, after_context, &mut output)
    } else {
        let mut status = RenderStatus::default();
        'targets: for target in &results.targets {
            for file in &target.files {
                let display_path = format!("{}/{}", target.root_name, file.path);
                let output_line = match input.output_mode {
                    GrepOutputMode::FilesWithMatches => {
                        format!("{display_path}:{}", file.first_match_line)
                    }
                    GrepOutputMode::Count => format!("{display_path}:{}", file.matched_lines),
                    _ => display_path,
                };
                if !push_output_line(&mut output.text, &output_line, MAX_OUTPUT_BYTES) {
                    status.output_full = true;
                    break 'targets;
                }
                status.shown_entries += 1;
                output.locations.push(
                    acp::ToolCallLocation::new(target.abs_path.join(&file.path)).line(
                        (input.output_mode == GrepOutputMode::FilesWithMatches)
                            .then_some(file.first_match_line as u32),
                    ),
                );
            }
        }
        status
    };

    let mut notices = Vec::new();
    if status.shown_entries == 0 {
        output.text = if status.output_full {
            "The first result does not fit the output byte budget. Narrow the search path.".into()
        } else if input.offset > 0 {
            format!("No more results at offset {}", input.offset)
        } else {
            "No matches found".into()
        };
    } else {
        if status.output_full {
            notices.push(if input.output_mode == GrepOutputMode::Content {
                "64 KiB content budget reached".to_string()
            } else {
                "1MB limit reached".to_string()
            });
        }
        let next_offset = (results.limit_reached || status.output_full)
            .then(|| input.offset + status.shown_entries);
        if let Some(ranked_from) = &results.ranked_from {
            let file_unit = if ranked_from.files == 1 {
                "file"
            } else {
                "files"
            };
            notices.push(format!(
                "Ranked: {}/{} chunks, {} matches, {} {file_unit}",
                status.shown_entries, ranked_from.chunks, ranked_from.lines, ranked_from.files
            ));
            if ranked_from.limit_reached {
                notices.push(format!("Only first {MAX_RANKED_LINES} matches ranked"));
            }
            if let Some(next_offset) = next_offset {
                notices.push(format!("nextOffset={next_offset}"));
            }
        } else if let Some(next_offset) = next_offset {
            if !status.output_full {
                let unit = match input.output_mode {
                    GrepOutputMode::Content => "matching lines",
                    GrepOutputMode::FilesWithMatches | GrepOutputMode::Count => "files",
                };
                notices.push(format!("{} {unit} shown", status.shown_entries));
            }
            notices.push(format!(
                "More results; nextOffset={next_offset}. Keep other search parameters unchanged"
            ));
        }
        if status.lines_truncated {
            notices.push(format!(
                "Long lines cropped to {MAX_LINE_CHARS} chars; use read_file for full lines"
            ));
        }
        if results.ranked_from.is_some() {
            notices.push("Omit rankBy for all.".to_string());
        }
    }
    if !notices.is_empty() {
        let notice = format!("\n\n[{}]", notices.join(". "));
        output.text.push_str(&notice);
        if input.output_mode == GrepOutputMode::Content {
            output
                .content
                .push(acp::ToolCallContent::from(acp::ContentBlock::Text(
                    acp::TextContent::new(notice),
                )));
        }
    }
    if input.output_mode != GrepOutputMode::Content || output.content.is_empty() {
        output
            .content
            .push(acp::ToolCallContent::from(acp::ContentBlock::Text(
                acp::TextContent::new(output.text.clone()),
            )));
    }
    (output, status)
}

fn compact_read_ranges(results: &SearchResults) -> HashMap<PathBuf, Vec<&RangeInclusive<usize>>> {
    let mut files = HashMap::default();
    for target in &results.targets {
        if target.snippets.is_empty() {
            continue;
        }
        for (index, file) in target.files.iter().enumerate() {
            let (hits, ranges) = files
                .entry(target.abs_path.join(&file.path))
                .or_insert_with(|| (Vec::new(), Vec::new()));
            for line in &file.lines {
                if line.is_match {
                    hits.push(line.line_number);
                }
            }
            for snippet in &target.snippets {
                if snippet.file_index == index
                    && let Some(range) = &snippet.visible_range
                {
                    ranges.push((range, snippet.read_hint.is_some()));
                }
            }
        }
    }
    files
        .into_iter()
        .map(|(path, (mut hits, mut ranges))| {
            // A local hit must not displace the guards or handlers of a complete scope.
            ranges.sort_by_key(|(scope, _)| {
                let bounds = scope.bounds();
                (
                    matches!(scope, ReadRange::Local(_)),
                    bounds.end().saturating_sub(*bounds.start()),
                )
            });
            let mut kept: Vec<&RangeInclusive<usize>> = Vec::new();
            for (scope, has_hint) in ranges {
                let range = scope.bounds();
                if has_hint || hits.iter().any(|line| range.contains(line)) {
                    kept.push(range);
                    hits.retain(|line| !range.contains(line));
                }
            }
            (path, kept)
        })
        .collect()
}

fn render_content_results(
    results: &SearchResults,
    after_context: usize,
    output: &mut RenderedResults,
) -> RenderStatus {
    let mut status = RenderStatus::default();
    let mut remaining = MAX_CONTENT_OUTPUT_BYTES - CONTENT_NOTICE_BYTES;
    let mut selected_files: Vec<SelectedFile<'_>> = Vec::new();

    'targets: for target in &results.targets {
        for (file_index, file) in target.files.iter().enumerate() {
            // Only ranked pages can revisit a file, and they contain at most MAX_RANKED_CHUNKS runs.
            let previous = if results.ranked_from.is_some() {
                selected_files.iter().rposition(|selected| {
                    selected.target.abs_path == target.abs_path && selected.file.path == file.path
                })
            } else {
                None
            };
            let header_bytes = if previous.is_some() {
                0
            } else {
                let separator = if selected_files.is_empty() { 0 } else { 2 };
                target.root_name.len() + 1 + file.path.len() + separator
            };
            let mut selected = SelectedFile {
                target,
                file_index,
                file,
                show_header: previous.is_none(),
                lines: Vec::new(),
            };
            for (index, line) in file
                .lines
                .iter()
                .enumerate()
                .filter(|(_, line)| line.is_match)
            {
                // Commit a match and its context together so a byte cutoff never leaves orphan rows.
                let start = selected.lines.len();
                // Ranked context is already assigned to the nearest representative, not the first.
                let snippet = target.snippet(file_index, index);
                let end = if let Some(end) = snippet.and_then(|snippet| snippet.ranked_end) {
                    end
                } else {
                    let mut end = index + 1;
                    while let Some(next) = file.lines.get(end)
                        && !next.is_match
                        && next.line_number > line.line_number
                        && next.line_number <= line.line_number + after_context
                    {
                        end += 1;
                    }
                    end
                };
                let needed = file.lines[start..end]
                    .iter()
                    .map(|line| 1 + content_line_bytes(line))
                    .sum::<usize>()
                    + snippet
                        .and_then(|snippet| snippet.note.as_ref())
                        .map_or(0, |note| 1 + note.len())
                    + if start == 0 { header_bytes } else { 0 };
                if needed > remaining {
                    status.output_full = true;
                    break;
                }
                remaining -= needed;
                selected.lines.extend(start..end);
                status.shown_entries += 1;
            }
            if !selected.lines.is_empty() {
                let insert_at = previous.map_or(selected_files.len(), |index| index + 1);
                selected_files.insert(insert_at, selected);
            }
            if status.output_full {
                break 'targets;
            }
        }
    }

    // A byte-limited prefix may omit a representative we would otherwise rely on.
    let compact = (!status.output_full).then(|| compact_read_ranges(results));
    for selected in selected_files {
        let display_path = format!("{}/{}", selected.target.root_name, selected.file.path);
        let abs_path = selected.target.abs_path.join(&selected.file.path);
        let kept_ranges = compact.as_ref().and_then(|files| files.get(&abs_path));
        if selected.show_header {
            if !output.text.is_empty() {
                output.text.push_str("\n\n");
            }
            output.text.push_str(&display_path);
        }
        for block in selected.lines.chunk_by(|left, right| {
            selected.file.lines[*left].line_number + 1 == selected.file.lines[*right].line_number
        }) {
            let mut snippet = String::new();
            for &index in block {
                let line = &selected.file.lines[index];
                let (line_text, truncated) = truncate_line(&line.text, line.first_match);
                status.lines_truncated |= truncated;
                let separator = if line.is_match { ':' } else { '-' };
                output
                    .text
                    .push_str(&format!("\n{}{separator} {line_text}", line.line_number));
                if let Some(snippet) = selected.target.snippet(selected.file_index, index)
                    && let Some(note) = &snippet.note
                {
                    if let (Some(scope), Some(kept)) = (&snippet.visible_range, kept_ranges) {
                        let range = scope.bounds();
                        if kept.contains(&range) {
                            output.text.push_str(&format!(
                                "\n{GREP_CHUNK_NOTE_PREFIX}L{}-{})",
                                range.start(),
                                range.end()
                            ));
                        }
                    } else {
                        output.text.push('\n');
                        output.text.push_str(note);
                    }
                    // Spend only leftover bytes so hints never displace matches or change pagination.
                    if let Some(hint) = &snippet.read_hint
                        && remaining >= hint.text.len()
                    {
                        output.text.push_str(&hint.text);
                        remaining -= hint.text.len();
                    }
                }
                snippet.push_str(&line_text);
                snippet.push('\n');
            }
            push_snippet(
                &mut output.content,
                &mut output.locations,
                &display_path,
                &abs_path,
                (
                    selected.file.lines[block[0]].line_number,
                    selected.file.lines[block[block.len() - 1]].line_number,
                ),
                &snippet,
            );
        }
    }
    status
}

fn content_line_bytes(line: &ResultLine) -> usize {
    let (text, _) = truncate_line(&line.text, line.first_match);
    line.line_number.to_string().len() + 2 + text.len()
}

fn chunk_note(
    range: &RangeInclusive<usize>,
    other_matches: impl Iterator<Item = usize> + Clone,
    displayed: &[ResultLine],
    read_hint: impl FnOnce() -> Option<ReadHint>,
) -> (Option<String>, Option<ReadHint>) {
    let fully_shown = displayed
        .iter()
        .filter(|line| range.contains(&line.line_number))
        .filter(|line| line.text.chars().nth(MAX_LINE_CHARS).is_none())
        .map(|line| line.line_number)
        .eq(range.clone());
    let bounds = (!fully_shown).then_some(range);
    (
        format_chunk_note(bounds, other_matches),
        bounds.and_then(|_| read_hint()),
    )
}

fn format_chunk_note(
    bounds: Option<&RangeInclusive<usize>>,
    other_matches: impl Iterator<Item = usize> + Clone,
) -> Option<String> {
    let more = other_matches.clone().count();
    if bounds.is_none() && more == 0 {
        return None;
    }

    let mut note = String::from(GREP_CHUNK_NOTE_PREFIX);
    if let Some(range) = bounds {
        note.push_str(&format!("L{}-{}", range.start(), range.end()));
    }
    if more > 0 {
        if bounds.is_some() {
            note.push_str(", ");
        }
        let unit = if more == 1 { "match" } else { "matches" };
        let count = format!("+{more} {unit}");
        // Give exact locations when they fit in the same byte budget as the count.
        let start = note.len();
        for line in other_matches {
            note.push(if note.len() == start { '+' } else { ',' });
            note.push_str(&format!("L{line}"));
            if note.len() - start > count.len() {
                note.truncate(start);
                note.push_str(&count);
                break;
            }
        }
    }
    note.push(')');
    Some(note)
}

fn push_output_line(output: &mut String, line: &str, max_bytes: usize) -> bool {
    let separator_bytes = usize::from(!output.is_empty());
    if output.len() + separator_bytes + line.len() > max_bytes {
        return false;
    }
    if separator_bytes > 0 {
        output.push('\n');
    }
    output.push_str(line);
    true
}

fn truncate_line(
    text: &str,
    first_match: Option<(usize, usize)>,
) -> (std::borrow::Cow<'_, str>, bool) {
    let Some((head_end, _)) = text.char_indices().nth(MAX_LINE_CHARS) else {
        return (text.into(), false);
    };
    let (start, end) = if let Some((match_start, match_end)) = first_match {
        let match_chars = text[match_start..match_end]
            .chars()
            .take(MAX_LINE_CHARS)
            .count();
        let before = (MAX_LINE_CHARS - match_chars).min(100);
        let start = text[..match_start]
            .char_indices()
            .rev()
            .take(before)
            .last()
            .map_or(match_start, |(index, _)| index);
        match text[start..].char_indices().nth(MAX_LINE_CHARS) {
            Some((end, _)) => (start, start + end),
            None => (
                text.char_indices()
                    .rev()
                    .nth(MAX_LINE_CHARS - 1)
                    .map_or(0, |(index, _)| index),
                text.len(),
            ),
        }
    } else {
        (0, head_end)
    };
    let prefix = if start > 0 { "... " } else { "" };
    let suffix = if end < text.len() {
        " ... [truncated]"
    } else {
        ""
    };
    (
        format!("{prefix}{}{suffix}", &text[start..end]).into(),
        true,
    )
}

fn push_link(
    content: &mut Vec<acp::ToolCallContent>,
    locations: &mut Vec<acp::ToolCallLocation>,
    display_path: &str,
    abs_path: &Path,
    start_line: usize,
    end_line: usize,
) {
    let label = if start_line == end_line {
        format!("L{start_line}")
    } else {
        format!("L{start_line}-{end_line}")
    };
    let uri = MentionUri::Selection {
        abs_path: Some(abs_path.to_path_buf()),
        line_range: (start_line as u32 - 1)..=(end_line as u32 - 1),
        column: None,
    };
    content.push(acp::ToolCallContent::from(acp::ContentBlock::ResourceLink(
        acp::ResourceLink::new(format!("{display_path}#{label}"), uri.to_uri().to_string()),
    )));
    // ACP numbers lines from 1.
    locations
        .push(acp::ToolCallLocation::new(abs_path.to_path_buf()).line(Some(start_line as u32)));
}

fn push_snippet(
    content: &mut Vec<acp::ToolCallContent>,
    locations: &mut Vec<acp::ToolCallLocation>,
    display_path: &str,
    abs_path: &Path,
    (start_line, end_line): (usize, usize),
    snippet: &str,
) {
    push_link(
        content,
        locations,
        display_path,
        abs_path,
        start_line,
        end_line,
    );
    // Use a fence longer than any backtick run in the snippet so matches
    // containing code fences don't break the rendering.
    content.push(acp::ToolCallContent::from(acp::ContentBlock::Text(
        acp::TextContent::new(
            MarkdownCodeBlock {
                tag: "",
                text: snippet.trim_end_matches('\n'),
            }
            .to_string(),
        ),
    )));
}
