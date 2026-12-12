use super::edit_session::{EditSessionContext, EditSessionOutput, execute_disk_write};
use crate::{AgentTool, Thread, ToolCallEventStream, ToolInput};
use action_log::ActionLog;
use agent_client_protocol::v2::schema as acp;
use futures::FutureExt as _;
use gpui::{App, AsyncApp, Entity, Task, WeakEntity};
use language::LanguageRegistry;
use project::Project;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use ui::SharedString;

const DEFAULT_UI_TEXT: &str = "正在写入文件";

/// This is a tool for creating a new file or overwriting an existing file with completely new contents.
///
/// To make granular edits to an existing file, prefer the `edit_file` tool instead.
///
/// When creating a new file, the parent directory must already exist. Use the `terminal` tool to verify or create it.
///
/// Files outside the project can be written with an absolute or `~`-prefixed path.
///
/// The tool fails if the file can't be written, so don't re-read it afterwards to confirm the contents.
///
/// Don't use HTML entities to escape characters in `content`; write the literal characters.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct WriteFileToolInput {
    /// The full path of the file to create or overwrite.
    ///
    /// WARNING: For files in the project, you MUST start each path with one of the project's root directories. For files outside the project, use an absolute or `~`-prefixed path.
    ///
    /// The following examples assume we have two root directories in the project:
    /// - /a/b/backend
    /// - /c/d/frontend
    ///
    /// <example>
    /// `backend/src/main.rs`
    ///
    /// Notice how the file path starts with `backend`. Without that, the path would be ambiguous and the call would fail!
    /// </example>
    ///
    /// <example>
    /// `frontend/db.js`
    /// </example>
    ///
    /// <example>
    /// `~/.agents/skills/my-skill/SKILL.md`
    /// </example>
    pub path: PathBuf,

    /// The entire content for the file.
    pub content: String,
}

pub struct WriteFileTool {
    session_context: Arc<EditSessionContext>,
}

impl WriteFileTool {
    pub fn new(
        project: Entity<Project>,
        thread: WeakEntity<Thread>,
        action_log: Entity<ActionLog>,
        language_registry: Arc<LanguageRegistry>,
    ) -> Self {
        Self {
            session_context: Arc::new(EditSessionContext::new(
                project,
                thread,
                action_log,
                language_registry,
            )),
        }
    }
}

impl AgentTool for WriteFileTool {
    type Input = WriteFileToolInput;
    type Output = EditSessionOutput;

    const NAME: &'static str = "write_file";

    fn supports_input_streaming() -> bool {
        false
    }

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Edit
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        cx: &mut App,
    ) -> SharedString {
        self.session_context.initial_title_from_input(
            input.as_ref().map(|input| input.path.as_path()),
            DEFAULT_UI_TEXT,
            cx,
        )
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        cx.spawn(async move |cx: &mut AsyncApp| {
            let full_input = futures::select! {
                result = input.recv().fuse() => match result {
                    Ok(full_input) => full_input,
                    Err(error) => {
                        let error = error.to_string();
                        event_stream.update_fields(|update| update.content(vec![error.clone().into()]));
                        return Err(EditSessionOutput::error(error));
                    }
                },
                _ = event_stream.cancelled_by_user().fuse() => {
                    let error = "用户已取消写入".to_string();
                    event_stream.update_fields(|update| update.content(vec![error.clone().into()]));
                    return Err(EditSessionOutput::error(error));
                }
            };

            futures::select! {
                result = execute_disk_write(
                    full_input.path,
                    full_input.content,
                    Self::NAME,
                    &self.session_context,
                    &event_stream,
                    cx,
                ).fuse() => result,
                _ = event_stream.cancelled_by_user().fuse() => {
                    let error = "用户已取消写入".to_string();
                    event_stream.update_fields(|update| update.content(vec![error.clone().into()]));
                    Err(EditSessionOutput::error(error))
                }
            }
        })
    }

    fn retains_raw_output_in_ui() -> bool {
        false
    }

    fn persisted_output(
        &self,
        output: &Self::Output,
    ) -> std::result::Result<serde_json::Value, serde_json::Error> {
        output.to_persisted_json()
    }

    fn replay(
        &self,
        _input: Self::Input,
        output: Self::Output,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> anyhow::Result<()> {
        self.session_context.replay_output(output, event_stream, cx)
    }
}

#[cfg(test)]
mod tests {
    use crate::tools::edit_session::EditSessionMode;
    use super::*;
    use crate::{
        AgentTool, ContextServerRegistry, Templates, Thread, ToolCallEventStream, ToolInput,
        ToolInputSender,
    };
    use acp_thread::Diff;
    use action_log::ActionLog;
    use fs::Fs as _;
    use gpui::{AppContext as _, Entity, TestAppContext, UpdateGlobal};
    use language_model::LanguageModelRegistry;
    use project::{Project, ProjectPath};
    use prompt_store::ProjectContext;
    use serde_json::json;
    use settings::{Settings, SettingsStore};
    use std::{path::PathBuf, sync::Arc};
    use util::path;
    use util::rel_path::{RelPath, rel_path};

    #[gpui::test]
    async fn test_streaming_write_create_file(cx: &mut TestAppContext) {
        let (write_tool, _project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"dir": {}})).await;
        let result = cx
            .update(|cx| {
                write_tool.clone().run(
                    ToolInput::resolved(WriteFileToolInput {
                        path: "root/dir/new_file.txt".into(),
                        content: "Hello, World!".into(),
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        let EditSessionOutput::Success { new_text, diff, .. } = result.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(new_text, "Hello, World!");
        assert!(!diff.is_empty());
    }

    #[gpui::test]
    async fn test_streaming_write_overwrite_file(cx: &mut TestAppContext) {
        let (write_tool, _project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"file.txt": "old content"})).await;
        let result = cx
            .update(|cx| {
                write_tool.clone().run(
                    ToolInput::resolved(WriteFileToolInput {
                        path: "root/file.txt".into(),
                        content: "new content".into(),
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        let EditSessionOutput::Success {
            new_text, old_text, ..
        } = result.unwrap()
        else {
            panic!("expected success");
        };
        assert_eq!(new_text, "new content");
        assert_eq!(*old_text, "old content");
    }

    #[gpui::test]
    async fn test_streaming_write_global_skill_file(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root"), json!({})).await;
        let skill_dir = agent_skills::global_skills_dir().join("my-skill");
        fs.insert_tree(&skill_dir, json!({})).await;
        let (write_tool, _project, _action_log, fs, _thread) =
            setup_test_with_fs(cx, fs, &[path!("/root").as_ref()]).await;

        let input_path = PathBuf::from("~")
            .join(".agents")
            .join("skills")
            .join("my-skill")
            .join("SKILL.md");
        let skill_file = agent_skills::global_skills_dir()
            .join("my-skill")
            .join("SKILL.md");

        let (event_stream, mut event_rx) = ToolCallEventStream::test();
        let task = cx.update(|cx| {
            write_tool.clone().run(
                ToolInput::resolved(WriteFileToolInput {
                    path: input_path,
                    content: "# My Skill\n".into(),
                }),
                event_stream,
                cx,
            )
        });

        event_rx.expect_update_fields().await;
        let auth = event_rx.expect_authorization().await;
        let title = auth
            .tool_call
            .title
            .value()
            .expect("expected authorization title");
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
            .expect("authorization response should send");

        let EditSessionOutput::Success { new_text, .. } = task.await.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(new_text, "# My Skill\n");
        assert_eq!(
            fs.load(&skill_file).await.unwrap().replace("\r\n", "\n"),
            "# My Skill\n"
        );
    }

    #[gpui::test]
    async fn test_streaming_write_always_confirm_in_project(cx: &mut TestAppContext) {
        let (write_tool, _project, _action_log, fs, _thread) =
            setup_test(cx, json!({"secrets": {"key.pem": "old"}})).await;
        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.tool_permissions.tools.insert(
                WriteFileTool::NAME.into(),
                agent_settings::ToolRules {
                    always_confirm: vec![
                        agent_settings::CompiledRegex::new("^root/secrets/", false).unwrap(),
                    ],
                    ..Default::default()
                },
            );
            agent_settings::AgentSettings::override_global(settings, cx);
        });

        let (event_stream, mut event_rx) = ToolCallEventStream::test();
        let task = cx.update(|cx| {
            write_tool.clone().run(
                ToolInput::resolved(WriteFileToolInput {
                    path: "root/secrets/key.pem".into(),
                    content: "new".into(),
                }),
                event_stream,
                cx,
            )
        });

        event_rx.expect_update_fields().await;
        let auth = event_rx.expect_authorization().await;
        assert_eq!(
            auth.tool_call.title.value().map(String::as_str),
            Some("编辑 `root/secrets/key.pem`")
        );

        cx.run_until_parked();
        assert_eq!(
            fs.load(path!("/root/secrets/key.pem").as_ref())
                .await
                .unwrap(),
            "old",
            "the file must not be written before the prompt is answered"
        );

        auth.response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp::PermissionOptionId::new("allow"),
                acp::PermissionOptionKind::AllowOnce,
            ))
            .expect("authorization response should send");

        let EditSessionOutput::Success { new_text, .. } = task.await.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(new_text, "new");
        assert_eq!(
            fs.load(path!("/root/secrets/key.pem").as_ref())
                .await
                .unwrap(),
            "new"
        );
    }

    #[gpui::test]
    async fn test_streaming_path_completeness_heuristic(cx: &mut TestAppContext) {
        let (write_tool, _project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"file.txt": "hello world"})).await;
        let (mut sender, input) = ToolInput::<WriteFileToolInput>::test();
        let (event_stream, _receiver) = ToolCallEventStream::test();
        let task = cx.update(|cx| write_tool.clone().run(input, event_stream, cx));

        // Send partial with path but NO mode — path should NOT be treated as complete
        sender.send_partial(json!({
            "path": "root/file"
        }));
        cx.run_until_parked();

        // Now the path grows and mode appears
        sender.send_partial(json!({
            "path": "root/file.txt",
        }));
        cx.run_until_parked();

        // Send final
        sender.send_full(json!({
            "path": "root/file.txt",
            "content": "new content"
        }));

        let result = task.await;
        let EditSessionOutput::Success { new_text, .. } = result.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(new_text, "new content");
    }

    #[gpui::test]
    async fn test_streaming_create_file_with_partials(cx: &mut TestAppContext) {
        let (write_tool, _project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"dir": {}})).await;
        let (mut sender, input) = ToolInput::<WriteFileToolInput>::test();
        let (event_stream, _receiver) = ToolCallEventStream::test();
        let task = cx.update(|cx| write_tool.clone().run(input, event_stream, cx));

        // Stream partials for create mode
        sender.send_partial(json!({}));
        cx.run_until_parked();

        sender.send_partial(json!({
            "path": "root/dir/new_file.txt",
        }));
        cx.run_until_parked();

        sender.send_partial(json!({
            "path": "root/dir/new_file.txt",
            "content": "Hello, "
        }));
        cx.run_until_parked();

        // Final with full content
        sender.send_full(json!({
            "path": "root/dir/new_file.txt",
            "content": "Hello, World!"
        }));

        let result = task.await;
        let EditSessionOutput::Success { new_text, .. } = result.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(new_text, "Hello, World!");
    }

    #[gpui::test]
    async fn test_streaming_input_recv_drains_partials(cx: &mut TestAppContext) {
        let (write_tool, _project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"dir": {}})).await;
        // Create a channel and send multiple partials before a final, then use
        // ToolInput::resolved-style immediate delivery to confirm recv() works
        // when partials are already buffered.
        let (mut sender, input): (ToolInputSender, ToolInput<WriteFileToolInput>) =
            ToolInput::test();
        let (event_stream, _event_rx) = ToolCallEventStream::test();
        let task = cx.update(|cx| write_tool.clone().run(input, event_stream, cx));

        // Buffer several partials before sending the final
        sender.send_partial(json!({}));
        sender.send_partial(json!({"path": "root/dir/new.txt"}));
        sender.send_partial(json!({
            "path": "root/dir/new.txt",
        }));
        sender.send_full(json!({
            "path": "root/dir/new.txt",
            "content": "streamed content"
        }));

        let result = task.await;
        let EditSessionOutput::Success { new_text, .. } = result.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(new_text, "streamed content");
    }

    #[gpui::test]
    async fn test_streaming_resolve_path_for_creating_file(cx: &mut TestAppContext) {
        let mode = EditSessionMode::Write;

        let result = test_resolve_path(&mode, "root/new.txt", cx);
        assert_resolved_path_eq(result.await, rel_path("new.txt"));

        let result = test_resolve_path(&mode, "new.txt", cx);
        assert_resolved_path_eq(result.await, rel_path("new.txt"));

        let result = test_resolve_path(&mode, "dir/new.txt", cx);
        assert_resolved_path_eq(result.await, rel_path("dir/new.txt"));

        let result = test_resolve_path(&mode, "root/dir/subdir/existing.txt", cx);
        assert_resolved_path_eq(result.await, rel_path("dir/subdir/existing.txt"));

        let result = test_resolve_path(&mode, "root/dir/subdir", cx);
        assert_eq!(result.await.unwrap_err(), "无法写入文件: 路径是目录");

        let result = test_resolve_path(&mode, "root/dir/nonexistent_dir/new.txt", cx);
        assert_eq!(result.await.unwrap_err(), "无法创建文件: 父目录不存在");
    }

    #[gpui::test]
    async fn test_write_file_emits_finalized_diff_and_does_not_open_buffer(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree("/", json!({"main.rs": "old content"})).await;
        let (write_tool, project, action_log, fs, _thread) =
            setup_test_with_fs(cx, fs, &[path!("/").as_ref()]).await;

        let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
        let edit = cx.update(|cx| {
            write_tool.clone().run(
                ToolInput::resolved(WriteFileToolInput {
                    path: path!("/main.rs").into(),
                    content: "new content".into(),
                }),
                stream_tx,
                cx,
            )
        });
        stream_rx.expect_update_fields().await;
        let diff = stream_rx.expect_diff().await;
        diff.read_with(cx, |diff, _| assert!(matches!(diff, Diff::Finalized(_))));
        edit.await.unwrap();

        assert_eq!(fs.load(path!("/main.rs").as_ref()).await.unwrap(), "new content");
        assert!(project.read_with(cx, |project, cx| {
            project
                .find_project_path(path!("/main.rs"), cx)
                .and_then(|path| project.get_open_buffer(&path, cx))
                .is_none()
        }));
        assert!(action_log.read_with(cx, |log, cx| log.has_changed_files(cx)));
    }

    #[gpui::test]
    async fn test_write_file_registers_changed_files_without_open_buffer(cx: &mut TestAppContext) {
        let (write_tool, project, action_log, _fs, _thread) =
            setup_test(cx, json!({"file.txt": "original content"})).await;
        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = settings::ToolPermissionMode::Allow;
            agent_settings::AgentSettings::override_global(settings, cx);
        });

        let (event_stream, _rx) = ToolCallEventStream::test();
        let task = cx.update(|cx| {
            write_tool.clone().run(
                ToolInput::resolved(WriteFileToolInput {
                    path: "root/file.txt".into(),
                    content: "completely new content".into(),
                }),
                event_stream,
                cx,
            )
        });

        let result = task.await;
        assert!(result.is_ok(), "写入应成功:{:?}", result.err());

        cx.run_until_parked();

        assert!(
            project.read_with(cx, |project, cx| {
                project
                    .find_project_path("root/file.txt", cx)
                    .and_then(|path| project.get_open_buffer(&path, cx))
                    .is_none()
            }),
            "write_file must not open a resident Buffer"
        );
        let changed = action_log.read_with(cx, |log, cx| log.changed_files(cx));
        assert!(
            !changed.is_empty(),
            "action_log.changed_files() should be non-empty after disk write"
        );
    }

    #[gpui::test]
    async fn test_write_file_new_crlf_bom_reject_deletes_and_binary_overwrite_never_deletes(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root"), json!({})).await;
        // Write a pre-existing binary file (invalid UTF-8)
        fs.write(path!("/root/bin.dat").as_ref(), &[0xff, 0xfe, 0x00, 0x01])
            .await
            .unwrap();
        let (write_tool, _project, action_log, fs, _thread) =
            setup_test_with_fs(cx, fs, &[path!("/root").as_ref()]).await;
        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = settings::ToolPermissionMode::Allow;
            agent_settings::AgentSettings::override_global(settings, cx);
        });

        // 1. Create a brand new file with BOM + CRLF, then reject -> must delete the new file
        cx.update(|cx| {
            write_tool.clone().run(
                ToolInput::resolved(WriteFileToolInput {
                    path: "root/new_win.txt".into(),
                    content: "\u{FEFF}line1\r\nline2\r\n".into(),
                }),
                ToolCallEventStream::test().0,
                cx,
            )
        })
        .await
        .unwrap();
        assert!(fs.is_file(path!("/root/new_win.txt").as_ref()).await);

        action_log
            .update(cx, |log, cx| {
                log.reject_file(path!("/root/new_win.txt").as_ref(), cx)
            })
            .await
            .unwrap();
        assert!(
            !fs.is_file(path!("/root/new_win.txt").as_ref()).await,
            "rejecting newly created BOM+CRLF file must delete it"
        );

        // 2. Overwrite existing binary file, then reject -> must error and NOT delete the file
        cx.update(|cx| {
            write_tool.clone().run(
                ToolInput::resolved(WriteFileToolInput {
                    path: "root/bin.dat".into(),
                    content: "replaced text".into(),
                }),
                ToolCallEventStream::test().0,
                cx,
            )
        })
        .await
        .unwrap();

        let reject_result = action_log
            .update(cx, |log, cx| {
                log.reject_file(path!("/root/bin.dat").as_ref(), cx)
            })
            .await;
        assert!(
            reject_result.is_err(),
            "rejecting overwrite of binary file should report unavailable snapshot"
        );
        assert!(
            fs.is_file(path!("/root/bin.dat").as_ref()).await,
            "rejecting overwrite of binary file must NEVER delete the file"
        );
    }

    #[gpui::test]
    async fn test_streaming_write_file_tool_fields_out_of_order(cx: &mut TestAppContext) {
        let (write_tool, _project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"file.txt": "old_content"})).await;
        let (mut sender, input) = ToolInput::<WriteFileToolInput>::test();
        let (event_stream, _receiver) = ToolCallEventStream::test();
        let task = cx.update(|cx| write_tool.clone().run(input, event_stream, cx));

        sender.send_partial(json!({
            "content": "new_content"
        }));
        cx.run_until_parked();

        sender.send_partial(json!({
            "content": "new_content",
            "path": "root"
        }));
        cx.run_until_parked();

        // Send final.
        sender.send_full(json!({
            "content": "new_content",
            "path": "root/file.txt"
        }));

        let result = task.await;
        let EditSessionOutput::Success { new_text, .. } = result.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(new_text, "new_content");
    }

    #[gpui::test]
    async fn test_streaming_reject_created_file_deletes_it(cx: &mut TestAppContext) {
        let (write_tool, _project, action_log, fs, _thread) =
            setup_test(cx, json!({"dir": {}})).await;
        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = settings::ToolPermissionMode::Allow;
            agent_settings::AgentSettings::override_global(settings, cx);
        });

        // Create a new file via the streaming write file tool
        let (event_stream, _rx) = ToolCallEventStream::test();
        let task = cx.update(|cx| {
            write_tool.clone().run(
                ToolInput::resolved(WriteFileToolInput {
                    path: "root/dir/new_file.txt".into(),
                    content: "Hello, World!".into(),
                }),
                event_stream,
                cx,
            )
        });
        let result = task.await;
        assert!(result.is_ok(), "创建应成功:{:?}", result.err());
        cx.run_until_parked();

        assert!(
            fs.is_file(path!("/root/dir/new_file.txt").as_ref()).await,
            "创建后文件应存在"
        );

        // Reject all edits — this should delete the newly created file
        let changed = action_log.read_with(cx, |log, cx| log.changed_files(cx));
        assert!(!changed.is_empty(), "action_log 应将创建的文件标记为已更改");

        action_log
            .update(cx, |log, cx| log.reject_all_edits(cx))
            .await;
        cx.run_until_parked();

        assert!(
            !fs.is_file(path!("/root/dir/new_file.txt").as_ref()).await,
            "拒绝创建后文件应被删除,但留下了一个空文件"
        );
    }

    async fn setup_test_with_fs(
        cx: &mut TestAppContext,
        fs: Arc<project::FakeFs>,
        worktree_paths: &[&std::path::Path],
    ) -> (
        Arc<WriteFileTool>,
        Entity<Project>,
        Entity<ActionLog>,
        Arc<project::FakeFs>,
        Entity<Thread>,
    ) {
        let project = Project::test(fs.clone(), worktree_paths.iter().copied(), cx).await;
        let language_registry = project.read_with(cx, |project, _cx| project.languages().clone());
        let context_server_registry =
            cx.new(|cx| ContextServerRegistry::new(project.read(cx).context_server_store(), cx));
        let model = cx.update(|cx| LanguageModelRegistry::test(cx).model("fake"));
        let thread = cx.new(|cx| {
            crate::Thread::new(
                project.clone(),
                cx.new(|_cx| ProjectContext::default()),
                context_server_registry,
                Templates::new(),
                Some(model),
                cx,
            )
        });
        let action_log = thread.read_with(cx, |thread, _| thread.action_log().clone());
        let write_tool = Arc::new(WriteFileTool::new(
            project.clone(),
            thread.downgrade(),
            action_log.clone(),
            language_registry,
        ));
        (write_tool, project, action_log, fs, thread)
    }

    async fn setup_test(
        cx: &mut TestAppContext,
        initial_tree: serde_json::Value,
    ) -> (
        Arc<WriteFileTool>,
        Entity<Project>,
        Entity<ActionLog>,
        Arc<project::FakeFs>,
        Entity<Thread>,
    ) {
        init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree("/root", initial_tree).await;
        setup_test_with_fs(cx, fs, &[path!("/root").as_ref()]).await
    }

    async fn test_resolve_path(
        mode: &EditSessionMode,
        path: &str,
        cx: &mut TestAppContext,
    ) -> Result<ProjectPath, String> {
        init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(
            "/root",
            json!({
                "dir": {
                    "subdir": {
                        "existing.txt": "content"
                    }
                }
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        crate::tools::edit_session::test_resolve_path(mode, path, &project, cx).await
    }

    #[track_caller]
    fn assert_resolved_path_eq(path: Result<ProjectPath, String>, expected: &RelPath) {
        let actual = path.expect("应返回有效路径").path;
        assert_eq!(actual.as_ref(), expected);
    }

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            SettingsStore::update_global(cx, |store: &mut SettingsStore, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .project
                        .all_languages
                        .defaults
                        .ensure_final_newline_on_save = Some(false);
                });
            });
        });
    }
}
