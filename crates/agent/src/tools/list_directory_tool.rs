use super::tool_permissions::{
    ResolvedProjectPath, authorize_symlink_access, canonicalize_worktree_roots,
    resolve_project_path,
};
use crate::{AgentTool, GlobalSkillFiles, ToolCallEventStream, ToolInput};
use agent_client_protocol::v2::schema as acp;
use anyhow::{Context as _, Result, anyhow};
use gpui::{App, AppContext, AsyncApp, Entity, SharedString, Task};
use project::{Project, ProjectPath, WorktreeSettings};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::Settings;
use std::fmt::Write;
use std::path::Path;
use std::sync::Arc;
use util::markdown::MarkdownInlineCode;

/// Lists the direct children (files and directories) of a given path. Prefer the `grep` or `find_path` tools when searching the codebase.
///
/// The only supported path outside the project is `~/.agents/skills` or a descendant, for global agent skills.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ListDirectoryToolInput {
    /// The fully-qualified path of the directory to list in the project.
    ///
    /// This path should never be absolute, and the first component of the path should always be a root directory in a project, unless it's a global agent skill directory under `~/.agents/skills`.
    ///
    /// <example>
    /// If the project has the following root directories:
    ///
    /// - directory1
    /// - directory2
    ///
    /// You can list the contents of `directory1` by using the path `directory1`.
    /// </example>
    ///
    /// <example>
    /// If the project has the following root directories:
    ///
    /// - foo
    /// - bar
    ///
    /// If you wanna list contents in the directory `foo/baz`, you should use the path `foo/baz`.
    /// </example>
    ///
    /// <example>
    /// To list a global agent skill directory, you may provide a path under `~/.agents/skills`, such as `~/.agents/skills/my-skill`.
    /// </example>
    pub path: String,
}

pub struct ListDirectoryTool {
    project: Entity<Project>,
}

impl ListDirectoryTool {
    pub fn new(project: Entity<Project>) -> Self {
        Self { project }
    }

    /// List the contents of a directory under the global skills tree, which
    /// is outside any worktree.
    async fn list_global_skill_directory(
        canonical_path: &Path,
        global_skill_files: &GlobalSkillFiles,
        input_path: &str,
        cx: &mut AsyncApp,
    ) -> Result<String, String> {
        let entries = global_skill_files
            .list_directory(canonical_path, cx)
            .await
            .map_err(|err| err.to_string())?;

        let mut folders = Vec::new();
        let mut files = Vec::new();
        for entry in entries {
            let display = entry.path.to_string_lossy().into_owned();
            if entry.is_dir {
                folders.push(display);
            } else {
                files.push(display);
            }
        }
        folders.sort();
        files.sort();

        Ok(format_listing(&folders, &files, input_path))
    }

    fn build_directory_output(
        project: &Entity<Project>,
        project_path: &ProjectPath,
        input_path: &str,
        member: Option<&crate::collaboration::Binding>,
        review: Option<&crate::collaboration::Review>,
        cx: &App,
    ) -> Result<String> {
        let worktree = project
            .read(cx)
            .worktree_for_id(project_path.worktree_id, cx)
            .with_context(|| format!("{input_path} is not in a known worktree"))?;

        let global_settings = WorktreeSettings::get_global(cx);
        let worktree_settings = WorktreeSettings::get(Some(project_path.into()), cx);
        let worktree_snapshot = worktree.read(cx).snapshot();
        let worktree_root_name = worktree.read(cx).root_name();

        let Some(entry) = worktree_snapshot.entry_for_path(&project_path.path) else {
            return Err(anyhow!("Path not found: {}", input_path));
        };

        if !entry.is_dir() {
            return Err(anyhow!("{input_path} is not a directory."));
        }

        let mut folders = Vec::new();
        let mut files = Vec::new();

        for entry in worktree_snapshot.child_entries(&project_path.path) {
            if member.is_some_and(|binding| entry.is_external || !binding.allows_listing(entry.path.as_unix_str()))
                || review.is_some_and(|review| entry.is_external || !review.allows_listing(entry.path.as_unix_str()))
            {
                continue;
            }
            // Skip private and excluded files and directories
            if global_settings.is_path_private(&entry.path)
                || global_settings.is_path_excluded(&entry.path)
                || worktree_settings.is_path_excluded(&entry.path)
                || worktree_settings.is_path_private(&entry.path)
            {
                continue;
            }

            if let Some(review) = review {
                review.record_location(&worktree_snapshot.absolutize(&entry.path), 0);
            }
            let full_path = worktree_root_name
                .join(&entry.path)
                .display(worktree_snapshot.path_style())
                .into_owned();
            if entry.is_dir() {
                folders.push(full_path);
            } else {
                files.push(full_path);
            }
        }

        Ok(format_listing(&folders, &files, input_path))
    }
}

fn format_listing(folders: &[String], files: &[String], input_path: &str) -> String {
    let mut output = String::new();
    if !folders.is_empty() {
        writeln!(output, "# Folders:\n{}", folders.join("\n")).unwrap();
    }
    if !files.is_empty() {
        writeln!(output, "\n# Files:\n{}", files.join("\n")).unwrap();
    }
    if output.is_empty() {
        writeln!(output, "{input_path} is empty.").unwrap();
    }
    output
}

impl AgentTool for ListDirectoryTool {
    type Input = ListDirectoryToolInput;
    type Output = String;

    const NAME: &'static str = "list_directory";

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Read
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        if let Ok(input) = input {
            let path = MarkdownInlineCode(&input.path);
            format!("List the {path} directory's contents").into()
        } else {
            "List directory".into()
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        let project = self.project.clone();
        cx.spawn(async move |cx| {
            let mut input = input.recv().await.map_err(|e| e.to_string())?;
            if let Some(review) = &event_stream.review {
                review.authorize(Self::NAME, Some(&input.path), &project, &event_stream, cx).await?;
                if matches!(input.path.as_str(), "." | "" | "./" | "*") {
                    input.path = project.read_with(cx, |project, cx| project.visible_worktrees(cx)
                        .find(|tree| review.includes(tree.read(cx).id()))
                        .map(|tree| tree.read(cx).root_name_str().to_string())).ok_or("协作根目录不可用")?;
                }
            }

            // Sometimes models will return these even though we tell it to give a path and not a glob.
            // When this happens, just list the root worktree directories.
            if matches!(input.path.as_str(), "." | "" | "./" | "*") {
                let output = project.read_with(cx, |project, cx| {
                    project
                        .worktrees(cx)
                        .filter(|worktree| !event_stream.project_only || worktree.read(cx).is_visible())
                        .filter_map(|worktree| {
                            let worktree = worktree.read(cx);
                            let root_entry = worktree.root_entry()?;
                            if root_entry.is_dir() {
                                Some(root_entry.path.display(worktree.path_style()))
                            } else {
                                None
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                });

                return Ok(output);
            }

            if event_stream.project_only {
                project.read_with(cx, |project, cx| {
                    super::low_cost_code_search_tool::check_project_path(project, &input.path, cx)
                })?;
            }
            let fs = project.read_with(cx, |project, _cx| project.fs().clone());

            // Fast path: a global skill resource lives outside any worktree, so
            // standard project-path resolution would refuse it. If the path
            // expands and resolves under the global skills tree, list it directly.
            let global_skill_files = cx.update(|cx| GlobalSkillFiles::for_project(&project, cx));
            if !event_stream.project_only && let Some(skill_path) = global_skill_files
                .resolve(Path::new(&input.path), cx)
                .await
            {
                return Self::list_global_skill_directory(
                    &skill_path,
                    &global_skill_files,
                    &input.path,
                    cx,
                )
                .await;
            }
            let canonical_roots = canonicalize_worktree_roots(&project, &fs, cx).await;

            let (project_path, symlink_canonical_target) = project
                .read_with(cx, |project, cx| -> anyhow::Result<_> {
                    let resolved =
                        resolve_project_path(project, &input.path, &canonical_roots, cx)?;
                    Ok(match resolved {
                        ResolvedProjectPath::Safe(path) => (path, None),
                        ResolvedProjectPath::SymlinkEscape {
                            project_path,
                            canonical_target,
                        } => (project_path, Some(canonical_target)),
                    })
                })
                .map_err(|e| e.to_string())?;

            // Check settings exclusions synchronously
            project
                .read_with(cx, |project, cx| {
                    let worktree = project
                        .worktree_for_id(project_path.worktree_id, cx)
                        .with_context(|| format!("{} is not in a known worktree", input.path))?;

                    let global_settings = WorktreeSettings::get_global(cx);
                    if global_settings.is_path_excluded(&project_path.path) {
                        anyhow::bail!(
                            "Cannot list directory because its path matches the user's global `file_scan_exclusions` setting: {}",
                            input.path
                        );
                    }

                    if global_settings.is_path_private(&project_path.path) {
                        anyhow::bail!(
                            "Cannot list directory because its path matches the user's global `private_files` setting: {}",
                            input.path
                        );
                    }

                    let worktree_settings =
                        WorktreeSettings::get(Some((&project_path).into()), cx);
                    if worktree_settings.is_path_excluded(&project_path.path) {
                        anyhow::bail!(
                            "Cannot list directory because its path matches the user's worktree `file_scan_exclusions` setting: {}",
                            input.path
                        );
                    }

                    if worktree_settings.is_path_private(&project_path.path) {
                        anyhow::bail!(
                            "Cannot list directory because its path matches the user's worktree `private_paths` setting: {}",
                            input.path
                        );
                    }

                    let worktree_snapshot = worktree.read(cx).snapshot();
                    let Some(entry) = worktree_snapshot.entry_for_path(&project_path.path) else {
                        anyhow::bail!("Path not found: {}", input.path);
                    };
                    if !entry.is_dir() {
                        anyhow::bail!("{} is not a directory.", input.path);
                    }

                    anyhow::Ok(())
                })
                .map_err(|e| e.to_string())?;

            if let Some(canonical_target) = &symlink_canonical_target {
                if event_stream.project_only {
                    return Err("代码检索不可列出指向项目外的目录".into());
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
                authorize.await.map_err(|e| e.to_string())?;
            }

            if let Some(review) = event_stream.review.clone() {
                if !review.includes(project_path.worktree_id) { return Err("只能列出本轮协作目录".into()); }
                let relative = project_path.path.as_unix_str().to_owned();
                let path = project.read_with(cx, |project, cx| project.absolute_path(&project_path, cx)).ok_or("复核目录不存在")?;
                cx.background_spawn(async move { review.check_path(&relative, &path) }).await.map_err(|error| error.to_string())?;
            }
            if let Some(binding) = event_stream.isolated_member() {
                let member = binding.files();
                let relative = project_path.path.as_unix_str().to_owned();
                let path = project.read_with(cx, |project, cx| project.absolute_path(&project_path, cx)).ok_or("成员目录不存在")?;
                cx.background_spawn(async move { member.check(&relative, &path) }).await.map_err(|error| error.to_string())?;
            }
            let list_path = input.path;
            cx.update(|cx| Self::build_directory_output(&project, &project_path, &list_path,
                event_stream.isolated_member(), event_stream.review.as_deref(), cx))
                .map_err(|e| e.to_string())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::Fs as _;
    use gpui::{TestAppContext, UpdateGlobal};
    use indoc::indoc;
    use project::{FakeFs, Project};
    use serde_json::json;
    use settings::{SettingsStore, SplicingVec};
    use util::path;

    fn platform_paths(path_str: &str) -> String {
        if cfg!(target_os = "windows") {
            path_str.replace("/", "\\")
        } else {
            path_str.to_string()
        }
    }

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
    }

    async fn list(
        tool: &Arc<ListDirectoryTool>,
        path: &str,
        cx: &mut TestAppContext,
    ) -> Result<String, String> {
        cx.update(|cx| {
            tool.clone().run(
                ToolInput::resolved(ListDirectoryToolInput { path: path.into() }),
                ToolCallEventStream::test().0,
                cx,
            )
        })
        .await
    }

    #[gpui::test]
    async fn test_list_directory_separates_files_and_dirs(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                "src": {
                    "main.rs": "fn main() {}",
                    "lib.rs": "pub fn hello() {}",
                    "models": {
                        "user.rs": "struct User {}",
                    },
                    "utils": {
                        "helper.rs": "pub fn help() {}"
                    }
                },
                "tests": {
                    "integration_test.rs": "#[test] fn test() {}"
                },
                "README.md": "# Project",
                "Cargo.toml": "[package]"
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
        let tool = Arc::new(ListDirectoryTool::new(project));

        assert_eq!(
            list(&tool, "project", cx).await.unwrap(),
            platform_paths(indoc! {"
                # Folders:
                project/src
                project/tests

                # Files:
                project/Cargo.toml
                project/README.md
            "})
        );

        assert_eq!(
            list(&tool, "project/src", cx).await.unwrap(),
            platform_paths(indoc! {"
                # Folders:
                project/src/models
                project/src/utils

                # Files:
                project/src/lib.rs
                project/src/main.rs
            "})
        );
    }

    #[gpui::test]
    async fn test_list_directory_error_cases(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                "file.txt": "content",
                "empty_dir": {}
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
        let tool = Arc::new(ListDirectoryTool::new(project));

        assert_eq!(
            list(&tool, "project/empty_dir", cx).await.unwrap(),
            "project/empty_dir is empty.\n"
        );
        assert!(
            list(&tool, "project/nonexistent", cx)
                .await
                .unwrap_err()
                .contains("Path not found")
        );
        assert!(
            list(&tool, "project/file.txt", cx)
                .await
                .unwrap_err()
                .contains("is not a directory")
        );
    }

    #[gpui::test]
    async fn test_list_directory_hides_private_and_excluded(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                "normal_dir": { "file1.txt": "content" },
                ".mysecrets": "SECRET_KEY=abc123",
                ".secretdir": { "secret.txt": "secret content" },
                "visible_dir": {
                    "normal.txt": "normal content",
                    "special.privatekey": "private key content",
                }
            }),
        )
        .await;

        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.worktree.file_scan_exclusions =
                        Some(SplicingVec::from(vec!["**/.secretdir".to_string()]));
                    settings.project.worktree.private_files = Some(
                        vec!["**/.mysecrets".to_string(), "**/*.privatekey".to_string()].into(),
                    );
                });
            });
        });

        let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
        let tool = Arc::new(ListDirectoryTool::new(project));

        let output = list(&tool, "project", cx).await.unwrap();
        assert!(output.contains("normal_dir"));
        assert!(output.contains("visible_dir"));
        assert!(!output.contains(".secretdir"));
        assert!(!output.contains(".mysecrets"));

        assert!(
            list(&tool, "project/.secretdir", cx)
                .await
                .unwrap_err()
                .contains("file_scan_exclusions")
        );

        let output = list(&tool, "project/visible_dir", cx).await.unwrap();
        assert!(output.contains("normal.txt"));
        assert!(!output.contains("privatekey"));
    }
}
