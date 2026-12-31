use super::tool_permissions::{
    authorize_symlink_access, canonicalize_worktree_roots, detect_symlink_escape,
    global_skill_settings_kind, is_protected_external_path, resolve_external_path,
    sensitive_settings_kind,
};
use crate::{
    AgentTool, GlobalSkillFiles, ToolCallEventStream, ToolInput, ToolPermissionDecision,
    authorize_with_sensitive_settings, decide_permission_for_path,
};
use action_log::{ActionLog, MAX_SNAPSHOT_FILE_BYTES};
use agent_client_protocol::v2::schema as acp;
use agent_settings::AgentSettings;
use agent_skills::GlobalSkillFileOperation;
use futures::{FutureExt as _, StreamExt as _};
use gpui::{App, AppContext, Entity, SharedString, Task};
use project::{Project, ProjectPath};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::Settings;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use util::{markdown::MarkdownInlineCode, rel_path::RelPath};

/// Deletes the file or directory (and the directory's contents, recursively) at the specified path, and returns confirmation of the deletion.
///
/// Paths outside the project can be deleted with an absolute or `~`-prefixed path. The home directory, filesystem roots, and ancestors of the home directory or project cannot be deleted.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct DeletePathToolInput {
    /// The path of the file or directory to delete.
    ///
    /// <example>
    /// If the project has the following files:
    ///
    /// - directory1/a/something.txt
    /// - directory2/a/things.txt
    /// - directory3/a/other.txt
    ///
    /// You can delete the first file by providing a path of "directory1/a/something.txt"
    /// </example>
    pub path: String,
}

pub struct DeletePathTool {
    project: Entity<Project>,
    action_log: Entity<ActionLog>,
}

impl DeletePathTool {
    pub fn new(project: Entity<Project>, action_log: Entity<ActionLog>) -> Self {
        Self {
            project,
            action_log,
        }
    }
}

impl AgentTool for DeletePathTool {
    type Input = DeletePathToolInput;
    type Output = String;

    const NAME: &'static str = "delete_path";

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Delete
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        if let Ok(input) = input {
            format!("Delete “`{}`”", input.path).into()
        } else {
            "Delete path".into()
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        let project = self.project.clone();
        let action_log = self.action_log.clone();
        cx.spawn(async move |cx| {
            let input = input.recv().await.map_err(|e| e.to_string())?;
            let path = input.path;

            let decision = cx.update(|cx| {
                decide_permission_for_path(Self::NAME, &path, AgentSettings::get_global(cx))
            });

            if let ToolPermissionDecision::Deny(reason) = decision {
                return Err(reason);
            }

            let fs = project.read_with(cx, |project, _cx| project.fs().clone());
            let canonical_roots = canonicalize_worktree_roots(&project, &fs, cx).await;

            let global_skill_files = cx.update(|cx| GlobalSkillFiles::for_project(&project, cx));
            if global_skill_files
                .is_skills_dir(Path::new(&path), cx)
                .await
            {
                return Err(
                    "无法删除全局代理技能目录本身。请改为删除其下的技能目录或文件。".to_string(),
                );
            }

            let global_skill_path = global_skill_files
                .resolve_descendant(Path::new(&path), cx)
                .await;
            let external_path = project.read_with(cx, |project, cx| {
                resolve_external_path(project, Path::new(&path), cx)
            });
            if event_stream.project_only {
                if external_path.is_some() || global_skill_path.is_some() {
                    return Err("协作代理不能删除项目外路径".into());
                }
                let relative = project.read_with(cx, |project, cx| {
                    super::low_cost_code_search_tool::check_project_path(project, &path, cx)
                })?;
                crate::collaboration::validate_relative(relative.path.as_unix_str()).map_err(|error| error.to_string())?;
            }
            if global_skill_path.is_none()
                && let Some(external_path) = &external_path
                && is_protected_external_path(external_path, &canonical_roots, fs.as_ref()).await
            {
                return Err(format!(
                    "无法删除 {path}:主目录、磁盘根目录以及主目录或项目的上级目录受保护。"
                ));
            }

            let symlink_escape_target = project.read_with(cx, |project, cx| {
                detect_symlink_escape(project, &path, &canonical_roots, cx)
                    .map(|(_, target)| target)
            });

            let settings_kind =
                sensitive_settings_kind(Path::new(&path), &canonical_roots, fs.as_ref())
                    .await
                    .or(global_skill_settings_kind(global_skill_path.as_ref()));

            let decision =
                if matches!(decision, ToolPermissionDecision::Allow) && settings_kind.is_some() {
                    ToolPermissionDecision::Confirm
                } else {
                    decision
                };

            if event_stream.project_only && symlink_escape_target.is_some() {
                return Err("协作代理不能通过链接删除工作树外的文件".into());
            }
            let authorize = if let Some(canonical_target) = symlink_escape_target {
                // Symlink escape authorization replaces (rather than supplements)
                // the normal tool-permission prompt. The symlink prompt already
                // requires explicit user approval with the canonical target shown,
                // which is strictly more security-relevant than a generic confirm.
                Some(cx.update(|cx| {
                    authorize_symlink_access(
                        Self::NAME,
                        &path,
                        &canonical_target,
                        &event_stream,
                        cx,
                    )
                }))
            } else {
                match decision {
                    ToolPermissionDecision::Allow => None,
                    ToolPermissionDecision::Confirm => Some(cx.update(|cx| {
                        let context =
                            crate::ToolPermissionContext::new(Self::NAME, vec![path.clone()]);
                        let title = format!("Delete {}", MarkdownInlineCode(&path));
                        authorize_with_sensitive_settings(
                            settings_kind,
                            context,
                            &title,
                            &event_stream,
                            cx,
                        )
                    })),
                    ToolPermissionDecision::Deny(_) => None,
                }
            };

            if let Some(authorize) = authorize {
                authorize.await.map_err(|e| e.to_string())?;
            }

            if global_skill_path.is_some() {
                let delete = GlobalSkillFileOperation::Delete {
                    path: PathBuf::from(&path),
                };
                futures::select! {
                    result = global_skill_files.apply(delete, cx).fuse() => {
                        result.map_err(|e| format!("删除 {path}: {e}"))?;
                    }
                    _ = event_stream.cancelled_by_user().fuse() => {
                        return Err("Delete cancelled by user".to_string());
                    }
                }

                return Ok(format!("Deleted {path}"));
            }

            if let Some(direct_path) = external_path {
                let metadata = fs
                    .metadata(&direct_path)
                    .await
                    .map_err(|e| format!("删除 {path}: {e}"))?
                    .ok_or_else(|| format!("删除 {path}: 路径不存在"))?;

                futures::select! {
                    result = async {
                        if metadata.is_dir {
                            fs.remove_dir(
                                &direct_path,
                                fs::RemoveOptions {
                                    recursive: true,
                                    ..fs::RemoveOptions::default()
                                },
                            )
                            .await
                        } else {
                            fs.remove_file(&direct_path, fs::RemoveOptions::default()).await
                        }
                    }.fuse() => {
                        result.map_err(|e| format!("删除 {path}: {e}"))?;
                    }
                    _ = event_stream.cancelled_by_user().fuse() => {
                        return Err("Delete cancelled by user".to_string());
                    }
                }

                return Ok(format!("Deleted {path}"));
            }

            if !project.read_with(cx, |project, _| project.is_local()) {
                return Err(
                    "The delete_path tool is only available for local projects.".to_string(),
                );
            }

            let (project_path, target_abs_path, worktree_root) =
                project.read_with(cx, |project, cx| {
                    let project_path = project.find_project_path(&path, cx).ok_or_else(|| {
                        format!("Couldn't delete {path} because that path isn't in this project.")
                    })?;
                    let target_abs_path =
                        project.absolute_path(&project_path, cx).ok_or_else(|| {
                            format!(
                                "Couldn't delete {path} because that path isn't in this project."
                            )
                        })?;
                    let worktree = project
                        .worktree_for_id(project_path.worktree_id, cx)
                        .ok_or_else(|| {
                            format!(
                                "Couldn't delete {path} because that path isn't in this project."
                            )
                        })?;
                    let worktree_root = worktree.read(cx).abs_path().to_path_buf();
                    Result::<_, String>::Ok((project_path, target_abs_path, worktree_root))
                })?;

            if event_stream.project_only {
                crate::collaboration::validate_write(
                    &event_stream, worktree_root.clone(), &project_path, &target_abs_path, cx,
                ).await?;
            }
            let metadata = fs
                .metadata(&target_abs_path)
                .await
                .map_err(|e| format!("删除 {path}: {e}"))?
                .ok_or_else(|| format!("删除 {path}: 路径不存在"))?;

            // Enumerate real disk files under the target (including hidden, ignored, and freshly
            // created files, without traversing into symlinks) and snapshot their exact UTF-8 bytes.
            let snapshot_task = cx.background_spawn({
                let fs = fs.clone();
                let project_path = project_path.clone();
                let target_abs_path = target_abs_path.clone();
                let is_dir_to_walk = metadata.is_dir && !metadata.is_symlink;
                async move {
                    let mut files_to_snapshot: Vec<(Option<ProjectPath>, PathBuf)> = Vec::new();
                    if !is_dir_to_walk {
                        if !metadata.is_symlink {
                            files_to_snapshot.push((Some(project_path), target_abs_path));
                        }
                    } else {
                        let worktree_id = project_path.worktree_id;
                        let mut dir_stack = vec![target_abs_path];
                        while let Some(current_dir) = dir_stack.pop() {
                            let Ok(mut entries) = fs.read_dir(&current_dir).await else {
                                continue;
                            };
                            while let Some(entry_result) = entries.next().await {
                                let Ok(entry_path) = entry_result else {
                                    continue;
                                };
                                let Ok(Some(entry_meta)) = fs.metadata(&entry_path).await else {
                                    continue;
                                };
                                // Never follow symlinks when snapshotting; `remove_dir` removes the
                                // symlink itself without deleting its target.
                                if entry_meta.is_symlink {
                                    continue;
                                }
                                if entry_meta.is_dir {
                                    dir_stack.push(entry_path);
                                } else {
                                    let entry_project_path = entry_path
                                        .strip_prefix(&worktree_root)
                                        .ok()
                                        .and_then(|rel| RelPath::new(rel, util::paths::PathStyle::local()).ok())
                                        .map(|rel| ProjectPath {
                                            worktree_id,
                                            path: rel.into_arc(),
                                        });
                                    files_to_snapshot.push((entry_project_path, entry_path));
                                }
                            }
                        }
                    }

                    let mut snapshots: Vec<(PathBuf, Option<ProjectPath>, Option<String>)> =
                        Vec::with_capacity(files_to_snapshot.len());
                    for (entry_project_path, abs_path) in files_to_snapshot {
                        let before_text = match fs.metadata(&abs_path).await {
                            Ok(Some(meta))
                                if !meta.is_dir
                                    && !meta.is_symlink
                                    && meta.len <= MAX_SNAPSHOT_FILE_BYTES as u64 =>
                            {
                                fs.load_bytes(&abs_path)
                                    .await
                                    .ok()
                                    .and_then(|bytes| String::from_utf8(bytes).ok())
                            }
                            _ => None,
                        };
                        snapshots.push((abs_path, entry_project_path, before_text));
                    }
                    snapshots
                }
            });

            let snapshots = futures::select! {
                snapshots = snapshot_task.fuse() => snapshots,
                _ = event_stream.cancelled_by_user().fuse() => {
                    return Err("Delete cancelled by user".to_string());
                }
            };

            futures::select! {
                result = async {
                    if metadata.is_dir && !metadata.is_symlink {
                        fs.remove_dir(
                            &target_abs_path,
                            fs::RemoveOptions {
                                recursive: true,
                                ..fs::RemoveOptions::default()
                            },
                        )
                        .await
                    } else {
                        fs.remove_file(&target_abs_path, fs::RemoveOptions::default()).await
                    }
                }.fuse() => {
                    result.map_err(|e| format!("删除 {path}: {e}"))?;
                }
                _ = event_stream.cancelled_by_user().fuse() => {
                    return Err("Delete cancelled by user".to_string());
                }
            }

            action_log.update(cx, |action_log, cx| {
                for (abs_path, entry_project_path, before_text) in snapshots {
                    action_log.record_file_deleted(
                        abs_path,
                        entry_project_path,
                        before_text.as_deref(),
                        cx,
                    );
                }
            });

            event_stream.goal_deleted();
            Ok(format!("Deleted {path}"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::Fs as _;
    use gpui::TestAppContext;
    use project::{FakeFs, Project};
    use serde_json::json;
    use settings::SettingsStore;
    use std::path::PathBuf;
    use util::path;

    use crate::ToolCallEventStream;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        cx.update(|cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = settings::ToolPermissionMode::Allow;
            AgentSettings::override_global(settings, cx);
        });
    }

    #[gpui::test]
    async fn test_delete_path_global_skill_directory(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root/project"), json!({})).await;
        let skills_dir = agent_skills::global_skills_dir();
        let skill_dir = skills_dir.join("my-skill");
        fs.insert_tree(&skill_dir, json!({ "SKILL.md": "content" }))
            .await;
        let project = Project::test(fs.clone(), [path!("/root/project").as_ref()], cx).await;
        cx.executor().run_until_parked();

        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(DeletePathTool::new(project, action_log));
        let input_path = PathBuf::from("~")
            .join(".agents")
            .join("skills")
            .join("my-skill")
            .to_string_lossy()
            .into_owned();

        let (event_stream, mut event_rx) = ToolCallEventStream::test();
        let task = cx.update(|cx| {
            tool.run(
                ToolInput::resolved(DeletePathToolInput { path: input_path }),
                event_stream,
                cx,
            )
        });

        let auth = event_rx.expect_authorization().await;
        let title = auth.tool_call.title.value().expect("期望的授权标题");
        assert!(
            title.contains("代理技能"),
            "授权标题应提及代理技能,实际为:{title}",
        );
        assert!(
            auth.options
                .first_option_of_kind(acp::PermissionOptionKind::AllowAlways)
                .is_none(),
            "代理技能提示不得提供\"始终允许\"选项: {:?}",
            auth.options,
        );
        auth.response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp::PermissionOptionId::new("allow"),
                acp::PermissionOptionKind::AllowOnce,
            ))
            .expect("授权响应应发送");

        let result = task.await;
        assert!(result.is_ok(), "批准后应删除: {result:?}");
        assert!(fs.is_dir(&skills_dir).await);
        assert!(!fs.is_dir(&skill_dir).await);
    }

    #[gpui::test]
    async fn test_delete_path_global_skill_file(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root/project"), json!({})).await;
        let skill_file = agent_skills::global_skills_dir()
            .join("my-skill")
            .join("references")
            .join("notes.md");
        fs.create_dir(skill_file.parent().unwrap()).await.unwrap();
        fs.insert_file(&skill_file, b"notes".to_vec()).await;
        let project = Project::test(fs.clone(), [path!("/root/project").as_ref()], cx).await;
        cx.executor().run_until_parked();

        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(DeletePathTool::new(project, action_log));
        let input_path = PathBuf::from("~")
            .join(".agents")
            .join("skills")
            .join("my-skill")
            .join("references")
            .join("notes.md")
            .to_string_lossy()
            .into_owned();

        let (event_stream, mut event_rx) = ToolCallEventStream::test();
        let task = cx.update(|cx| {
            tool.run(
                ToolInput::resolved(DeletePathToolInput { path: input_path }),
                event_stream,
                cx,
            )
        });

        let auth = event_rx.expect_authorization().await;
        auth.response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp::PermissionOptionId::new("allow"),
                acp::PermissionOptionKind::AllowOnce,
            ))
            .expect("授权响应应发送");

        let result = task.await;
        assert!(result.is_ok(), "批准后应删除: {result:?}");
        assert!(!fs.is_file(&skill_file).await);
    }

    #[gpui::test]
    async fn test_delete_path_rejects_global_skills_root(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root/project"), json!({})).await;
        let skills_dir = agent_skills::global_skills_dir();
        fs.create_dir(&skills_dir).await.unwrap();
        let project = Project::test(fs.clone(), [path!("/root/project").as_ref()], cx).await;
        cx.executor().run_until_parked();

        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(DeletePathTool::new(project, action_log));
        let input_path = PathBuf::from("~")
            .join(".agents")
            .join("skills")
            .to_string_lossy()
            .into_owned();

        let (event_stream, mut event_rx) = ToolCallEventStream::test();
        let result = cx
            .update(|cx| {
                tool.run(
                    ToolInput::resolved(DeletePathToolInput { path: input_path }),
                    event_stream,
                    cx,
                )
            })
            .await;

        assert!(result.is_err(), "应拒绝删除技能根目录");
        assert!(fs.is_dir(&skills_dir).await);
        assert!(
            !matches!(
                event_rx.try_recv(),
                Ok(Ok(crate::ThreadEvent::ToolCallAuthorization(_)))
            ),
            "删除技能根目录应在请求授权之前失败",
        );
    }

    #[gpui::test]
    async fn test_delete_path_symlink_escape_requests_authorization(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "project": {
                    "src": { "main.rs": "fn main() {}" }
                },
                "external": {
                    "data": { "file.txt": "content" }
                }
            }),
        )
        .await;

        fs.create_symlink(
            path!("/root/project/link_to_external").as_ref(),
            PathBuf::from("../external"),
        )
        .await
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root/project").as_ref()], cx).await;
        cx.executor().run_until_parked();

        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(DeletePathTool::new(project, action_log));

        let (event_stream, mut event_rx) = ToolCallEventStream::test();
        let task = cx.update(|cx| {
            tool.run(
                ToolInput::resolved(DeletePathToolInput {
                    path: "project/link_to_external".into(),
                }),
                event_stream,
                cx,
            )
        });

        let auth = event_rx.expect_authorization().await;
        let title = auth.tool_call.title.value().expect("期望的授权标题");
        assert!(
            title.contains("指向项目外部") || title.contains("symlink"),
            "授权标题应提及符号链接逃逸,实际为: {title}",
        );

        auth.response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp::PermissionOptionId::new("allow"),
                acp::PermissionOptionKind::AllowOnce,
            ))
            .unwrap();

        let result = task.await;
        // FakeFs cannot delete symlink entries (they are neither Dir nor File
        // internally), so the deletion itself may fail. The important thing is
        // that the authorization was requested and accepted — any error must
        // come from the fs layer, not from a permission denial.
        if let Err(err) = &result {
            let msg = format!("{err:#}");
            assert!(
                !msg.contains("denied") && !msg.contains("authorization"),
                "错误不应是权限拒绝,实际得到: {msg}",
            );
        }
    }

    #[gpui::test]
    async fn test_delete_path_symlink_escape_denied(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "project": {
                    "src": { "main.rs": "fn main() {}" }
                },
                "external": {
                    "data": { "file.txt": "content" }
                }
            }),
        )
        .await;

        fs.create_symlink(
            path!("/root/project/link_to_external").as_ref(),
            PathBuf::from("../external"),
        )
        .await
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root/project").as_ref()], cx).await;
        cx.executor().run_until_parked();

        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(DeletePathTool::new(project, action_log));

        let (event_stream, mut event_rx) = ToolCallEventStream::test();
        let task = cx.update(|cx| {
            tool.run(
                ToolInput::resolved(DeletePathToolInput {
                    path: "project/link_to_external".into(),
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
    async fn test_delete_path_symlink_escape_confirm_requires_single_approval(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = settings::ToolPermissionMode::Confirm;
            AgentSettings::override_global(settings, cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "project": {
                    "src": { "main.rs": "fn main() {}" }
                },
                "external": {
                    "data": { "file.txt": "content" }
                }
            }),
        )
        .await;

        fs.create_symlink(
            path!("/root/project/link_to_external").as_ref(),
            PathBuf::from("../external"),
        )
        .await
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root/project").as_ref()], cx).await;
        cx.executor().run_until_parked();

        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(DeletePathTool::new(project, action_log));

        let (event_stream, mut event_rx) = ToolCallEventStream::test();
        let task = cx.update(|cx| {
            tool.run(
                ToolInput::resolved(DeletePathToolInput {
                    path: "project/link_to_external".into(),
                }),
                event_stream,
                cx,
            )
        });

        let auth = event_rx.expect_authorization().await;
        let title = auth.tool_call.title.value().expect("期望的授权标题");
        assert!(
            title.contains("指向项目外部") || title.contains("symlink"),
            "授权标题应提及符号链接逃逸,实际为: {title}",
        );

        auth.response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp::PermissionOptionId::new("allow"),
                acp::PermissionOptionKind::AllowOnce,
            ))
            .unwrap();

        assert!(
            !matches!(
                event_rx.try_recv(),
                Ok(Ok(crate::ThreadEvent::ToolCallAuthorization(_)))
            ),
            "预期只有一个授权提示",
        );

        let result = task.await;
        if let Err(err) = &result {
            let message = format!("{err:#}");
            assert!(
                !message.contains("denied") && !message.contains("authorization"),
                "错误不应是权限拒绝,实际得到: {message}",
            );
        }
    }

    #[gpui::test]
    async fn test_delete_path_symlink_escape_honors_deny_policy(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.tool_permissions.tools.insert(
                "delete_path".into(),
                agent_settings::ToolRules {
                    default: Some(settings::ToolPermissionMode::Deny),
                    ..Default::default()
                },
            );
            AgentSettings::override_global(settings, cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "project": {
                    "src": { "main.rs": "fn main() {}" }
                },
                "external": {
                    "data": { "file.txt": "content" }
                }
            }),
        )
        .await;

        fs.create_symlink(
            path!("/root/project/link_to_external").as_ref(),
            PathBuf::from("../external"),
        )
        .await
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root/project").as_ref()], cx).await;
        cx.executor().run_until_parked();

        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(DeletePathTool::new(project, action_log));

        let (event_stream, mut event_rx) = ToolCallEventStream::test();
        let result = cx
            .update(|cx| {
                tool.run(
                    ToolInput::resolved(DeletePathToolInput {
                        path: "project/link_to_external".into(),
                    }),
                    event_stream,
                    cx,
                )
            })
            .await;

        assert!(result.is_err(), "策略拒绝时工具应失败");
        assert!(
            !matches!(
                event_rx.try_recv(),
                Ok(Ok(crate::ThreadEvent::ToolCallAuthorization(_)))
            ),
            "拒绝策略不应发出符号链接授权提示",
        );
    }

    #[gpui::test]
    async fn test_delete_path_in_project_direct_disk_and_reject_restore(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".gitignore": "ignored.log\n",
                "dir": {
                    "a.txt": "\u{FEFF}alpha\r\n",
                    ".env": "SECRET=1\n",
                    "ignored.log": "build log\n",
                    "nested": {
                        "b.txt": "beta\n"
                    }
                }
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        cx.executor().run_until_parked();

        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(DeletePathTool::new(project.clone(), action_log.clone()));

        let output = cx
            .update(|cx| {
                tool.run(
                    ToolInput::resolved(DeletePathToolInput {
                        path: "root/dir".into(),
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await
            .unwrap();
        assert!(output.contains("root/dir"));

        assert!(!fs.is_file(path!("/root/dir/a.txt").as_ref()).await);
        assert!(!fs.is_file(path!("/root/dir/.env").as_ref()).await);
        assert!(!fs.is_file(path!("/root/dir/ignored.log").as_ref()).await);
        assert!(!fs.is_file(path!("/root/dir/nested/b.txt").as_ref()).await);

        // Must not have opened any resident Buffer for the deleted files
        assert!(project.read_with(cx, |project, cx| {
            project
                .find_project_path("root/dir/a.txt", cx)
                .and_then(|path| project.get_open_buffer(&path, cx))
                .is_none()
        }));

        // ActionLog tracked all 4 deleted files (including hidden .env and ignored.log)
        let changed = action_log.read_with(cx, |log, cx| log.changed_files(cx));
        assert_eq!(changed.len(), 4);

        // Reject all edits restores all files directly on disk with exact BOM/CRLF preserved
        action_log
            .update(cx, |log, cx| log.reject_all_edits(cx))
            .await;
        cx.run_until_parked();

        assert_eq!(
            fs.load(path!("/root/dir/a.txt").as_ref()).await.unwrap(),
            "\u{FEFF}alpha\r\n"
        );
        assert_eq!(
            fs.load(path!("/root/dir/.env").as_ref()).await.unwrap(),
            "SECRET=1\n"
        );
        assert_eq!(
            fs.load(path!("/root/dir/ignored.log").as_ref())
                .await
                .unwrap(),
            "build log\n"
        );
        assert_eq!(
            fs.load(path!("/root/dir/nested/b.txt").as_ref())
                .await
                .unwrap(),
            "beta\n"
        );
        assert!(!action_log.read_with(cx, |log, cx| log.has_changed_files(cx)));
    }
}
