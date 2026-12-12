use crate::tools::TgrepIndexStore;
use crate::tools::embedding_model::embedding_model;
use crate::tools::tool_permissions::{normalize_windows_tool_path, resolve_external_path};
use crate::{
    AgentTool, ToolCallEventStream, ToolInput, ToolPermissionContext, ToolPermissionDecision,
    decide_permission_for_path,
};
use acp_thread::MentionUri;
use agent_client_protocol::v2::schema as acp;
use agent_settings::{AgentSettings, ToolRules};
use anyhow::Result;
use futures::FutureExt as _;
use gpui::{App, Entity, SharedString, Task};
use project::{Project, ProjectPath, WorktreeSettings};
use schemars::JsonSchema;
use semble_core::{
    StaticEmbedder,
    search::{MatchedFile, rank_chunks},
};
use serde::{Deserialize, Serialize};
use settings::Settings;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tgrep::{FileResult, ResultLine, SearchOutputMode, SearchRequest, SearchScope, WorktreeIndex};
use util::markdown::{MarkdownCodeBlock, MarkdownInlineCode};
use util::paths::PathStyle;
use util::rel_path::RelPath;

/// Searches file contents in the project for a regex or literal text.
///
/// - Use it for exact text or regex matches in file contents, such as the definition of a symbol whose name you know, every occurrence of it, or all of its call sites. Never use it to search for paths; only file contents are searched.
/// - Respects `.gitignore` and includes hidden files; skips binary files and files over 64 MiB. Only works for local projects.
/// - `pattern` decides what can be found; `rankBy` decides what you see, keeping only the top 5 most relevant code chunks when more than 5 lines match. In `content` mode, set `rankBy` by default:
///   - Use `rankBy` even for exact symbols, a single file, or alternatives joined by `|`. Describe the trigger, object, and intended behavior rather than repeating the symbol. Say explicitly if you want a definition, test, or example. For broad searches join likely terms with `|` and set `ignoreCase`, e.g. `restore.*(window|workspace)|reopen|last_session` with "restore windows when the application starts".
///   - Omit `rankBy` ONLY for exhaustive searches where missing a single match would make your edit or conclusion wrong — specifically: (1) verifying code/symbols were completely deleted or migrated with no remaining references, (2) bulk edits/refactoring such as renaming a symbol, changing a signature, or updating every call site, (3) exhaustive impact or completeness audits, or (4) non-`content` modes (`files_with_matches`, `count`). Narrow exhaustive patterns with `\b` word boundaries or qualifiers such as `index\.`, or use `files_with_matches` when file names are enough, and follow `nextOffset` until there are no more results.
///   - Up to 5 matching lines are returned directly. Otherwise the first 20,000 matching lines compete across all files, with at most 5 chunks per page, possibly all from one file. Much lower scores are omitted even from later pages. Never infer completeness from ranked results.
/// - Narrow searches with `path` or `glob`.
/// - Content results show a path followed by `N: text` for matching lines. A path can recur in ranked order. Each ranked chunk shows one matching line; `(+K more matching lines in LA-B)` gives the range to read if needed.
/// - There is no `context` parameter; for surrounding code, complete functions, or control flow, use read_file near the returned line.
/// - Content output is limited to 64 KiB including notices; other modes allow 1,000,000 bytes before notices. Long content lines show at most 500 characters around the first match, with omitted text marked; use read_file for complete lines.
/// - DO NOT use HTML entities solely to escape characters in the tool parameters.
#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GrepToolInput {
    /// A regex (Rust `regex` syntax; lookaround and backreferences also work), or literal text when `literal` is true.
    /// Do NOT put a path here; it is only matched against file contents.
    pub pattern: String,
    /// Describe the trigger, object, and intended behavior in English (e.g., "restore windows when the application starts"), not just the symbol in `pattern`.
    /// Default to setting this in `content` mode — including single-file `path` searches, exact names, and `|` patterns — unless you need every match (deletion verification, bulk edits/renames, or exhaustive audits).
    /// MUST be written in English, whatever language the conversation, the code comments, or `pattern` use; translate it if needed. Any other language is rejected.
    /// Only used in `content` mode; omit it in `files_with_matches` and `count` modes. When more than 5 lines match (within a single file or across files), the code chunks (such as functions) around the matches are ranked by relevance and at most the top 5 chunks are returned per page:
    /// highest scores first regardless of file, one representative matching line per chunk. Chunks far less relevant than the best one are dropped.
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
    /// `content` (default): only matching lines, to find code, inspect matches, call sites, or more matching locations, and to find the most relevant files.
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
    /// Ranked pages have at most 5 code chunks whatever the limit, so omit it when ranking. Byte limits may return fewer.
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
const MAX_RANKED_CHUNKS: u32 = 5;
/// Results this short are cheaper to read than to rank.
const MAX_UNRANKED_LINES: usize = 5;
// shortcut: matches past this many lines in path order are not ranked, raise it if broad patterns miss relevant files.
const MAX_RANKED_LINES: usize = 20_000;
const MAX_LINE_CHARS: usize = 500;
const MAX_OUTPUT_BYTES: usize = 1_000_000;
const MAX_CONTENT_OUTPUT_BYTES: usize = 64 * 1024;
// Keep pagination and cropping notices inside the content output budget.
const CONTENT_NOTICE_BYTES: usize = 512;
/// Starts the line below a ranked line that notes its chunk's other matching lines. Content lines
/// start with their line number instead.
pub const GREP_CHUNK_NOTE_PREFIX: &str = "  (+";

pub struct GrepTool {
    project: Entity<Project>,
}

impl GrepTool {
    pub fn new(project: Entity<Project>) -> Self {
        Self { project }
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
                        search_targets(&targets, request, &cancel)
                    })
                }
            };
            let ranked_limit = input.limit().min(MAX_RANKED_CHUNKS) as usize;
            let search = {
                let cancel = cancel.0.clone();
                async move {
                    if let Some(query) = ranking {
                        let results = run_search(SearchRequest {
                            offset: 0,
                            limit: MAX_RANKED_LINES,
                            ..request.clone()
                        })
                        .await?;
                        if results.matched_lines() > MAX_UNRANKED_LINES {
                            let model = cx.update(embedding_model).await.map_err(|error| {
                                anyhow::anyhow!("Failed to load the ranking model: {error:#}")
                            })?;
                            return executor
                                .spawn(async move {
                                    rank_results(
                                        results,
                                        &model,
                                        &query,
                                        &request,
                                        ranked_limit,
                                        &cancel,
                                    )
                                })
                                .await;
                        }
                        if request.offset == 0 && results.matched_lines() <= request.limit {
                            return Ok(results);
                        }
                    }
                    run_search(request).await
                }
            };
            let mut search = std::pin::pin!(search.fuse());
            let results = futures::select! {
                results = search => results.map_err(|error| format!("{error:#}"))?,
                _ = event_stream.cancelled_by_user().fuse() => {
                    return Err("Search cancelled by user".to_string());
                }
            };
            drop(cancel);

            let mut output = render_results(&results, &input);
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
    /// The matching lines of the chunk each line of the only file represents, when ranked results
    /// give every file its own target. Empty for unranked results.
    chunk_lines: Vec<Vec<usize>>,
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
    /// Chunks far less relevant than the best one, left out of every page.
    omitted: usize,
    limit_reached: bool,
}

impl SearchResults {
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
    cancel: &AtomicBool,
) -> Result<SearchResults> {
    let limit = request.limit;
    let mut entries = 0;
    let mut results = Vec::new();
    let mut limit_reached = false;
    for target in targets {
        request.scope = target.scope.clone();
        request.limit = limit - entries;
        let output = target.index.search(
            &request,
            &|rel_path: &str| target.is_excluded(rel_path),
            cancel,
        )?;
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
            chunk_lines: Vec::new(),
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

/// Only adjacent chunks may share a header: byte-limited output must be a
/// prefix of the ranked page for `nextOffset` to resume at the right chunk.
fn rank_results(
    results: SearchResults,
    embedder: &StaticEmbedder,
    query: &str,
    request: &SearchRequest,
    limit: usize,
    cancel: &AtomicBool,
) -> Result<SearchResults> {
    let offset = request.offset;
    let files = results
        .targets
        .iter()
        .flat_map(|target| target.files.iter().map(move |file| (target, file)))
        .collect::<Vec<_>>();
    let matched = files
        .iter()
        .map(|(target, file)| {
            let (lines, spans) = file
                .lines
                .iter()
                .filter(|line| line.is_match)
                .map(|line| (line.line_number, line.ranking_span(&request.pattern)))
                .unzip();
            MatchedFile {
                relative_path: file.path.clone(),
                absolute_path: target.abs_path.join(&file.path),
                lines,
                spans,
            }
        })
        .collect::<Vec<_>>();
    let ranked = rank_chunks(embedder, query, &matched, cancel)?;
    anyhow::ensure!(!cancel.load(Ordering::Relaxed), "search cancelled");
    let mut page = Vec::<(usize, Vec<ResultLine>, Vec<Vec<usize>>)>::new();
    for chunk in ranked.chunks.iter().skip(offset).take(limit) {
        let Some((_, file)) = files.get(chunk.file) else {
            continue;
        };
        let Some(line) = file
            .lines
            .iter()
            .find(|line| line.line_number == chunk.line)
        else {
            continue;
        };
        match page
            .last_mut()
            .filter(|(position, _, _)| *position == chunk.file)
        {
            Some((_, lines, chunk_lines)) => {
                lines.push(line.clone());
                chunk_lines.push(chunk.lines.clone());
            }
            None => page.push((chunk.file, vec![line.clone()], vec![chunk.lines.clone()])),
        }
    }
    let targets = page
        .into_iter()
        .filter_map(|(position, lines, chunk_lines)| {
            let (target, file) = files.get(position)?;
            Some(TargetResults {
                root_name: target.root_name.clone(),
                abs_path: target.abs_path.clone(),
                files: vec![FileResult {
                    path: file.path.clone(),
                    matched_lines: lines.len(),
                    lines,
                    first_match_line: file.first_match_line,
                }],
                chunk_lines,
            })
        })
        .collect();
    Ok(SearchResults {
        targets,
        limit_reached: offset.saturating_add(limit) < ranked.chunks.len(),
        ranked_from: Some(RankedFrom {
            lines: results.matched_lines(),
            files: files.len(),
            chunks: ranked.total,
            omitted: ranked.total - ranked.chunks.len(),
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

struct SelectedFile<'a> {
    target: &'a TargetResults,
    file: &'a FileResult,
    lines: Vec<usize>,
}

fn render_results(results: &SearchResults, input: &GrepToolInput) -> RenderedResults {
    let mut output = RenderedResults {
        text: String::new(),
        content: Vec::new(),
        locations: Vec::new(),
    };
    let status = if input.output_mode == GrepOutputMode::Content {
        render_content_results(results, &mut output)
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
        if let Some(ranked_from) = &results.ranked_from {
            let file_unit = if ranked_from.files == 1 {
                "file"
            } else {
                "files"
            };
            notices.push(format!(
                "Ranked by relevance to rankBy, one matching line per chunk, from {} matching lines in {} code chunks of {} {file_unit}",
                ranked_from.lines, ranked_from.chunks, ranked_from.files
            ));
            if ranked_from.omitted > 0 {
                notices.push(format!(
                    "{} code chunks far less relevant than the best one were omitted",
                    ranked_from.omitted
                ));
            }
            notices.push("Omit rankBy to see every match".to_string());
            if ranked_from.limit_reached {
                notices.push(format!(
                    "Only the first {MAX_RANKED_LINES} matching lines were ranked; narrow path, glob or pattern to cover the rest"
                ));
            }
        }
        if status.output_full {
            notices.push(if input.output_mode == GrepOutputMode::Content {
                "64 KiB content budget reached".to_string()
            } else {
                "1MB limit reached".to_string()
            });
        } else if results.limit_reached {
            let unit = match input.output_mode {
                GrepOutputMode::Content if results.ranked_from.is_some() => "code chunks",
                GrepOutputMode::Content => "matching lines",
                GrepOutputMode::FilesWithMatches | GrepOutputMode::Count => "files",
            };
            notices.push(format!("{} {unit} shown", status.shown_entries));
        }
        if results.limit_reached || status.output_full {
            let next_offset = input.offset + status.shown_entries;
            notices.push(format!(
                "More results; nextOffset={next_offset}. Keep other search parameters unchanged"
            ));
        }
        if status.lines_truncated {
            notices.push(format!(
                "Long lines cropped to {MAX_LINE_CHARS} chars; use read_file for full lines"
            ));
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
    output
}

fn render_content_results(results: &SearchResults, output: &mut RenderedResults) -> RenderStatus {
    let mut status = RenderStatus::default();
    let mut remaining = MAX_CONTENT_OUTPUT_BYTES - CONTENT_NOTICE_BYTES;
    let mut selected_files = Vec::new();

    'targets: for target in &results.targets {
        for file in &target.files {
            let display_path = format!("{}/{}", target.root_name, file.path);
            let header_bytes = display_path.len() + if selected_files.is_empty() { 0 } else { 2 };
            let mut selected = SelectedFile {
                target,
                file,
                lines: Vec::new(),
            };
            for (index, line) in file
                .lines
                .iter()
                .enumerate()
                .filter(|(_, line)| line.is_match)
            {
                let needed = 1
                    + content_line_bytes(line)
                    + chunk_note(target, index).map_or(0, |note| 1 + note.len())
                    + if selected.lines.is_empty() {
                        header_bytes
                    } else {
                        0
                    };
                if needed > remaining {
                    status.output_full = true;
                    break;
                }
                remaining -= needed;
                selected.lines.push(index);
                status.shown_entries += 1;
            }
            if !selected.lines.is_empty() {
                selected_files.push(selected);
            }
            if status.output_full {
                break 'targets;
            }
        }
    }

    for selected in selected_files {
        let display_path = format!("{}/{}", selected.target.root_name, selected.file.path);
        let abs_path = selected.target.abs_path.join(&selected.file.path);
        if !output.text.is_empty() {
            output.text.push_str("\n\n");
        }
        output.text.push_str(&display_path);
        for block in selected.lines.chunk_by(|left, right| {
            selected.file.lines[*left].line_number + 1 == selected.file.lines[*right].line_number
        }) {
            let mut snippet = String::new();
            for &index in block {
                let line = &selected.file.lines[index];
                let (line_text, truncated) = truncate_line(&line.text, line.first_match);
                status.lines_truncated |= truncated;
                output
                    .text
                    .push_str(&format!("\n{}: {line_text}", line.line_number));
                if let Some(note) = chunk_note(selected.target, index) {
                    output.text.push('\n');
                    output.text.push_str(&note);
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

/// Notes the other matching lines of the chunk that a ranked line represents.
fn chunk_note(target: &TargetResults, line_index: usize) -> Option<String> {
    let lines = target.chunk_lines.get(line_index)?;
    let (first, last) = (lines.first()?, lines.last()?);
    let more = lines.len() - 1;
    let unit = if more == 1 { "line" } else { "lines" };
    (more > 0)
        .then(|| format!("{GREP_CHUNK_NOTE_PREFIX}{more} more matching {unit} in L{first}-{last})"))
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
