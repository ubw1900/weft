use crate::tools::tool_permissions::normalize_windows_tool_path;
use crate::{AgentTool, ToolCallEventStream, ToolInput};
use acp_thread::MentionUri;
use agent_client_protocol::v2::schema as acp;
use anyhow::{Result, anyhow};
use futures::FutureExt as _;
use globset::{GlobBuilder, GlobMatcher};
use gpui::{App, AppContext, Entity, SharedString, Task};
use language_model::LanguageModelToolResultContent;
use project::{Project, ProjectPath, WorktreeSettings};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::Settings;
use std::fmt::Write;
use std::{cmp, path::PathBuf, sync::Arc};
use util::{markdown::MarkdownInlineCode, paths::PathStyle, rel_path::RelPath};

/// Find files in the project whose paths match a glob pattern.
///
/// - Patterns not starting with `**/` are automatically prepended with `**/`, so "*.rs" finds Rust files at any depth and "src/*.ts" finds `.ts` files directly inside any `src` directory.
/// - `*` and `?` never match `/`; use `**` to match across directories. Braces such as "*.{ts,tsx}" are supported.
/// - Only files are returned, not directories. Respects `.gitignore`.
/// - Use `path` to search only inside one directory.
/// - Results are sorted by modification time, most recent first.
/// - Prefer the `grep` tool to this tool when searching for symbols unless you have specific information about paths.
/// - Results are paginated with 50 matches per page. Use the optional 'offset' parameter to request subsequent pages.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct FindPathToolInput {
    /// The glob to match against file paths, for example "*.rs", "**/Cargo.toml" or "src/**/*.{ts,tsx}".
    ///
    /// <example>
    /// If the project has the following files:
    ///
    /// - directory1/a/something.txt
    /// - directory2/a/things.txt
    /// - directory3/a/other.txt
    ///
    /// You can get back the first two paths by providing a glob of "*thing*.txt"
    /// </example>
    pub glob: String,
    /// The directory to search in, starting with one of the project's root directory names (for example "backend/src"),
    /// or an absolute path inside one of the project's root directories.
    /// When omitted, all project root directories are searched.
    #[serde(default)]
    pub path: Option<String>,
    /// Optional starting position for paginated results (0-based).
    /// When not provided, starts from the beginning.
    #[serde(default)]
    pub offset: usize,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FindPathToolOutput {
    Success {
        offset: usize,
        current_matches_page: Vec<PathBuf>,
        all_matches_len: usize,
    },
    Error {
        error: String,
    },
}

impl From<FindPathToolOutput> for LanguageModelToolResultContent {
    fn from(output: FindPathToolOutput) -> Self {
        match output {
            FindPathToolOutput::Success {
                offset,
                current_matches_page,
                all_matches_len,
            } => {
                if current_matches_page.is_empty() {
                    "No matches found".into()
                } else {
                    let mut llm_output = format!("Found {} total matches.", all_matches_len);
                    if all_matches_len > RESULTS_PER_PAGE {
                        write!(
                            &mut llm_output,
                            "\nShowing results {}-{} (provide 'offset' parameter for more results):",
                            offset + 1,
                            offset + current_matches_page.len()
                        )
                        .ok();
                    }

                    for mat in current_matches_page {
                        write!(&mut llm_output, "\n{}", mat.display()).ok();
                    }

                    llm_output.into()
                }
            }
            FindPathToolOutput::Error { error } => error.into(),
        }
    }
}

const RESULTS_PER_PAGE: usize = 50;

pub struct FindPathTool {
    project: Entity<Project>,
}

impl FindPathTool {
    pub fn new(project: Entity<Project>) -> Self {
        Self { project }
    }
}

impl AgentTool for FindPathTool {
    type Input = FindPathToolInput;
    type Output = FindPathToolOutput;

    const NAME: &'static str = "find_path";

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Search
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        let mut title = "Find paths".to_string();
        if let Ok(input) = input {
            title.push_str(&format!(" matching “`{}`”", input.glob));
            if let Some(path) = input.path.as_deref().filter(|path| !path.is_empty()) {
                title.push_str(&format!(" in {}", MarkdownInlineCode(path)));
            }
        }
        title.into()
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        let project = self.project.clone();
        cx.spawn(async move |cx| {
            let input = input.recv().await.map_err(|e| FindPathToolOutput::Error {
                error: e.to_string(),
            })?;

            if let Some(review) = &event_stream.review {
                review.authorize(Self::NAME, input.path.as_deref(), &project, &event_stream, cx)
                    .await.map_err(|error| FindPathToolOutput::Error { error })?;
            }
            let search_paths_task = cx.update(|cx| {
                search_paths(&input.glob, input.path.as_deref(), project, event_stream.project_only,
                    event_stream.isolated_member().map(|binding| binding.files()), event_stream.review.clone(), cx)
            });

            let matches = futures::select! {
                result = search_paths_task.fuse() => result.map_err(|e| FindPathToolOutput::Error { error: e.to_string() })?,
                _ = event_stream.cancelled_by_user().fuse() => {
                    return Err(FindPathToolOutput::Error { error: "Path search cancelled by user".to_string() });
                }
            };
            let paginated_matches: &[PathBuf] = &matches[cmp::min(input.offset, matches.len())
                ..cmp::min(input.offset + RESULTS_PER_PAGE, matches.len())];

            event_stream.update_fields(|update| {
                update
                    .title(if paginated_matches.is_empty() {
                        "No matches".to_string()
                    } else if paginated_matches.len() == 1 {
                        "1 match".to_string()
                    } else {
                        format!("{} matches", paginated_matches.len())
                    })
                    .content(
                        paginated_matches
                            .iter()
                            .map(|path| {
                                let uri = MentionUri::File {
                                    abs_path: path.clone(),
                                };
                                acp::ToolCallContent::from(acp::ContentBlock::ResourceLink(
                                    acp::ResourceLink::new(
                                        path.to_string_lossy(),
                                        uri.to_uri().to_string(),
                                    ),
                                ))
                            })
                            .collect::<Vec<_>>(),
                    )
            });

            if let Some(review) = &event_stream.review {
                for path in paginated_matches { review.record_location(path, 0); }
            }
            Ok(FindPathToolOutput::Success {
                offset: input.offset,
                current_matches_page: paginated_matches.to_vec(),
                all_matches_len: matches.len(),
            })
        })
    }
}

/// Compiles `glob` the way it is documented: prefixed with `**/` unless it already starts with it,
/// and with `*` and `?` not matching `/`.
fn build_glob_matcher(glob: &str, path_style: PathStyle) -> Result<GlobMatcher> {
    let mut glob = glob.trim().to_string();
    if path_style.is_windows() {
        glob = glob.replace('\\', "/");
    }
    let mut glob = glob.trim_start_matches("./");
    // Sometimes models try to search for "". In this case, return all files in the project.
    if glob.is_empty() {
        glob = "*";
    }
    let glob = if glob.starts_with("**/") {
        glob.to_string()
    } else {
        format!("**/{glob}")
    };
    Ok(GlobBuilder::new(&glob)
        .literal_separator(true)
        .backslash_escape(path_style.is_posix())
        .build()
        .map_err(|err| anyhow!("Invalid glob: {err}"))?
        .compile_matcher())
}

/// The project directory that `path` names.
fn resolve_search_directory(project: &Project, path: &str, cx: &App) -> Result<ProjectPath> {
    let native_path = normalize_windows_tool_path(path, project.path_style(cx));
    let project_path = project
        .find_project_path(native_path.as_deref().unwrap_or(path), cx)
        .ok_or_else(|| {
            anyhow!(
                "Path {path:?} was not found in the project. It must start with a project root directory name or be an absolute path inside one."
            )
        })?;
    match project.entry_for_path(&project_path, cx) {
        Some(entry) if entry.is_dir() => Ok(project_path),
        Some(_) => Err(anyhow!("{path} is not a directory.")),
        None => Err(anyhow!("Path {path:?} does not exist in the project.")),
    }
}

fn search_paths(
    glob: &str,
    path: Option<&str>,
    project: Entity<Project>,
    project_only: bool,
    member: Option<crate::collaboration::MemberFiles>,
    review: Option<Arc<crate::collaboration::Review>>,
    cx: &mut App,
) -> Task<Result<Vec<PathBuf>>> {
    let path_style = project.read(cx).path_style(cx);
    let matcher = match build_glob_matcher(glob, path_style) {
        Ok(matcher) => matcher,
        Err(err) => return Task::ready(Err(err)),
    };
    let directory = match path
        .map(|path| path.trim().trim_end_matches(['/', '\\']))
        .filter(|path| !path.is_empty() && *path != ".")
    {
        Some(path) => match resolve_search_directory(project.read(cx), path, cx) {
            Ok(project_path) => Some(project_path),
            Err(err) => return Task::ready(Err(err)),
        },
        None => None,
    };
    if let (Some(review), Some(directory)) = (&review, &directory)
        && !review.includes(directory.worktree_id)
    {
        return Task::ready(Err(anyhow!("只能在本轮协作目录中查找路径")));
    }
    let global_settings = WorktreeSettings::get_global(cx).clone();
    let snapshots: Vec<_> = project
        .read(cx)
        .worktrees(cx)
        .filter(|worktree| !project_only || worktree.read(cx).is_visible())
        .filter(|worktree| review.as_ref().is_none_or(|review| review.includes(worktree.read(cx).id())))
        .filter(|worktree| {
            directory
                .as_ref()
                .is_none_or(|directory| directory.worktree_id == worktree.read(cx).id())
        })
        .map(|worktree| {
            let snapshot = worktree.read(cx).snapshot();
            let worktree_settings = WorktreeSettings::get(
                Some(
                    (&ProjectPath {
                        worktree_id: snapshot.id(),
                        path: RelPath::empty_arc(),
                    })
                        .into(),
                ),
                cx,
            )
            .clone();
            (snapshot, worktree_settings)
        })
        .collect();

    let directory = directory.map_or_else(RelPath::empty_arc, |directory| directory.path);

    cx.background_spawn(async move {
        let mut results = Vec::new();
        for (snapshot, worktree_settings) in snapshots {
            if let Some(review) = &review {
                review.check_path(directory.as_unix_str(), &snapshot.absolutize(&directory))?;
            }
            let mut member_search = member.as_ref().map(|member| member.search(&snapshot.absolutize(RelPath::empty()))).transpose()?;
            for entry in snapshot.traverse_from_path(true, false, false, &directory) {
                // The traversal continues past the directory's subtree.
                if !entry.path.starts_with(&directory) {
                    break;
                }
                // Same visibility rules as `list_directory` and `grep`.
                if (project_only && entry.is_external)
                    || global_settings.is_path_private(&entry.path)
                    || global_settings.is_path_excluded(&entry.path)
                    || worktree_settings.is_path_private(&entry.path)
                    || worktree_settings.is_path_excluded(&entry.path)
                {
                    continue;
                }
                // Matching the path from the root directory name accepts globs written relative to
                // the searched directory too, since every glob starts with `**/`.
                let display_path = snapshot.root_name().join(&entry.path);
                if matcher.is_match(display_path.as_unix_str()) {
                    if let Some(search) = member_search.as_mut()
                        && !search.allows(entry.path.as_unix_str(), false)?
                    {
                        continue;
                    }
                    if review.as_ref().is_some_and(|review| !review.allows_search(entry.path.as_unix_str())) {
                        continue;
                    }
                    let modified = entry.mtime.map(|mtime| mtime.timestamp_for_user());
                    results.push((modified, snapshot.absolutize(&entry.path)));
                }
            }
        }
        // Most recently modified first; files without a modification time last.
        results.sort_by(|(left_modified, left_path), (right_modified, right_path)| {
            right_modified
                .cmp(left_modified)
                .then_with(|| left_path.cmp(right_path))
        });

        Ok(results.into_iter().map(|(_, path)| path).collect())
    })
}

#[cfg(test)]
mod test {
    use super::*;
    use gpui::{TestAppContext, UpdateGlobal};
    use project::{FakeFs, Project};
    use settings::SettingsStore;
    use util::path;

    #[gpui::test]
    async fn test_find_path_tool(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/root",
            serde_json::json!({
                "apple": {
                    "banana": {
                        "carrot": "1",
                    },
                    "bandana": {
                        "carbonara": "2",
                    },
                    "endive": "3"
                }
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let carrot = PathBuf::from(path!("/root/apple/banana/carrot"));
        let carbonara = PathBuf::from(path!("/root/apple/bandana/carbonara"));
        let endive = PathBuf::from(path!("/root/apple/endive"));

        for glob in ["root/**/car*", "**/car*", "car*", "apple/**/car*"] {
            assert_eq!(
                find_sorted(&project, glob, None, cx).await.unwrap(),
                [carrot.clone(), carbonara.clone()],
                "glob {glob:?}"
            );
        }

        // `*` does not match `/`.
        assert_eq!(
            find_sorted(&project, "apple/*", None, cx).await.unwrap(),
            [endive.clone()]
        );
        assert_eq!(
            find_sorted(&project, "root/*", None, cx).await.unwrap(),
            Vec::<PathBuf>::new()
        );
        // A bare file name matches at any depth.
        assert_eq!(
            find_sorted(&project, "carrot", None, cx).await.unwrap(),
            [carrot.clone()]
        );
        // Only whole names match, and directories are never returned.
        assert_eq!(
            find_sorted(&project, "rot", None, cx).await.unwrap(),
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            find_sorted(&project, "banana", None, cx).await.unwrap(),
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            find_sorted(&project, "", None, cx).await.unwrap(),
            [carrot, carbonara, endive]
        );
    }

    #[gpui::test]
    async fn test_find_path_in_directory(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            serde_json::json!({
                "apple": {
                    "banana": {
                        "carrot": "1",
                    },
                    "bandana": {
                        "carbonara": "2",
                    },
                    "endive": "3"
                },
                "apple_pie": "4"
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let carrot = PathBuf::from(path!("/root/apple/banana/carrot"));

        for path in [
            "root/apple/banana",
            "root/apple/banana/",
            "apple/banana",
            path!("/root/apple/banana"),
        ] {
            assert_eq!(
                find_sorted(&project, "*", Some(path), cx).await.unwrap(),
                [carrot.clone()],
                "path {path:?}"
            );
        }
        // Globs are matched relative to the directory, or from the root directory name.
        for glob in ["carr*", "banana/car*", "root/apple/banana/*"] {
            assert_eq!(
                find_sorted(&project, glob, Some("root/apple"), cx)
                    .await
                    .unwrap(),
                [carrot.clone()],
                "glob {glob:?}"
            );
        }
        // `apple_pie` shares the directory's name as a prefix but is outside it.
        assert_eq!(
            find_sorted(&project, "*", Some("root/apple"), cx)
                .await
                .unwrap()
                .len(),
            3
        );

        let error = find_sorted(&project, "*", Some("root/missing"), cx)
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("not found") || message.contains("does not exist"),
            "{message}"
        );
        let error = find_sorted(&project, "*", Some("root/apple/endive"), cx)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not a directory"), "{error}");
    }

    #[gpui::test]
    async fn test_find_path_sorts_by_modification_time(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            serde_json::json!({
                "a.rs": "",
                "b.rs": "",
                "c.rs": "",
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        fs.insert_file(path!("/root/b.rs"), b"changed".to_vec())
            .await;
        cx.run_until_parked();

        let matches = cx
            .update(|cx| search_paths("*.rs", None, project.clone(), false, None, None, cx))
            .await
            .unwrap();
        assert_eq!(matches[0], PathBuf::from(path!("/root/b.rs")));
        assert_eq!(matches.len(), 3);
    }

    async fn find_sorted(
        project: &Entity<Project>,
        glob: &str,
        path: Option<&str>,
        cx: &mut TestAppContext,
    ) -> Result<Vec<PathBuf>> {
        let mut matches = cx
            .update(|cx| search_paths(glob, path, project.clone(), false, None, None, cx))
            .await?;
        matches.sort();
        Ok(matches)
    }

    #[gpui::test]
    async fn test_find_path_hides_private_files(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.worktree.private_files = Some(
                        vec!["**/.env".to_string(), "**/secrets".to_string()].into(),
                    );
                });
            });
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            serde_json::json!({
                ".env": "KEY=1",
                "main.rs": "fn main() {}",
                "secrets": { "key.rs": "secret" }
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let matches = cx
            .update(|cx| search_paths("**/*.*", None, project.clone(), false, None, None, cx))
            .await
            .unwrap();
        assert_eq!(matches, &[PathBuf::from(path!("/root/main.rs"))]);
    }

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
    }
}
