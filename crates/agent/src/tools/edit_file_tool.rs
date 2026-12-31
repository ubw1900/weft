use super::deserialize_maybe_stringified;
pub use super::edit_session::{Edit, EditSessionOutput as EditFileToolOutput};
use super::edit_session::{EditSessionContext, execute_disk_edit};
use crate::{AgentTool, Thread, ToolCallEventStream, ToolInput};
use action_log::ActionLog;
use agent_client_protocol::v2::schema as acp;
use anyhow::Result;
use futures::FutureExt as _;
use gpui::{App, AsyncApp, Entity, Task, WeakEntity};
use language::LanguageRegistry;
use project::Project;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use ui::SharedString;

const DEFAULT_UI_TEXT: &str = "Editing file";

/// This is a tool for applying edits to an existing file.
///
/// Before editing, use the numbered source from `read_file` or `low_cost_code_search` directly.
/// `[READ]` is `read_file` source; `[IN_CONTEXT]` refers to identical earlier lines. Read only missing or changed lines. Locations alone are not file reads.
/// To create a new file or overwrite an existing one with completely new contents, use the `write_file` tool instead.
///
/// `read_file` prefixes each line of file content with its line number followed by a single tab.
/// When you derive `old_text` or `new_text` from that output, strip this prefix and keep only what
/// comes after the tab, preserving the original indentation (tabs and spaces) exactly.
/// Never include any part of the line number prefix in `old_text` or `new_text`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct EditFileToolInput {
    /// The full path of the file to edit.
    ///
    /// For project-relative paths, start with the project root directory name.
    /// For paths outside a local project, use an absolute or `~`-prefixed path.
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
    /// To edit a global agent skill file, you may provide a path under `~/.agents/skills`, such as `~/.agents/skills/my-skill/SKILL.md`.
    /// </example>
    pub path: PathBuf,

    /// List of edit operations to apply sequentially.
    /// Each edit finds `old_text` in the file and replaces it with `new_text`.
    #[serde(deserialize_with = "deserialize_maybe_stringified")]
    pub edits: Vec<Edit>,
}

pub struct EditFileTool {
    session_context: Arc<EditSessionContext>,
}

impl EditFileTool {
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

    #[cfg(test)]
    fn authorize(
        &self,
        path: &PathBuf,
        event_stream: &ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<()>> {
        self.session_context
            .authorize(Self::NAME, path, event_stream, cx)
    }
}

impl AgentTool for EditFileTool {
    type Input = EditFileToolInput;
    type Output = EditFileToolOutput;

    const NAME: &'static str = "edit_file";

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
                        return Err(EditFileToolOutput::error(error));
                    }
                },
                _ = event_stream.cancelled_by_user().fuse() => {
                    let error = "Edit cancelled by user".to_string();
                    event_stream.update_fields(|update| update.content(vec![error.clone().into()]));
                    return Err(EditFileToolOutput::error(error));
                }
            };

            futures::select! {
                result = execute_disk_edit(
                    full_input.path,
                    full_input.edits,
                    Self::NAME,
                    &self.session_context,
                    &event_stream,
                    cx,
                ).fuse() => result,
                _ = event_stream.cancelled_by_user().fuse() => {
                    let error = "Edit cancelled by user".to_string();
                    event_stream.update_fields(|update| update.content(vec![error.clone().into()]));
                    Err(EditFileToolOutput::error(error))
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
    ) -> Result<()> {
        self.session_context.replay_output(output, event_stream, cx)
    }
}

#[cfg(test)]
mod tests {
    use crate::tools::edit_session::EditSessionMode;
    use super::*;
    use crate::{ContextServerRegistry, Templates, ToolInputSender};
    use agent_client_protocol::schema::MaybeUndefined;
    use fs::Fs as _;
    use gpui::{AppContext as _, TestAppContext, UpdateGlobal};
    use language_model::LanguageModelRegistry;
    use project::ProjectPath;
    use prompt_store::ProjectContext;
    use serde_json::json;
    use settings::Settings;
    use settings::SettingsStore;
    use util::path;
    use util::rel_path::{RelPath, rel_path};

    #[gpui::test]
    async fn test_streaming_edit_granular_edits(cx: &mut TestAppContext) {
        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"file.txt": "line 1\nline 2\nline 3\n"})).await;
        let result = cx
            .update(|cx| {
                edit_tool.clone().run(
                    ToolInput::resolved(EditFileToolInput {
                        path: "root/file.txt".into(),
                        edits: vec![Edit {
                            old_text: "line 2".into(),
                            new_text: "modified line 2".into(),
                        }],
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        let EditFileToolOutput::Success { new_text, .. } = result.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(new_text, "line 1\nmodified line 2\nline 3\n");
    }

    #[gpui::test]
    async fn test_edit_exact_fragments(cx: &mut TestAppContext) {
        let content = concat!(
            "fn spaces() {\n",
            "    spaces_old();\n",
            "}\n",
            "fn tabs() {\n",
            "\ttabs_old();\n",
            "}\n",
            "controls: keyboard WASD, voxel-based\n",
            "prefix OLD suffix\n",
            "foo suffix\n",
            "foo\n",
        );
        let (edit_tool, project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"file.rs": content})).await;
        let result = cx
            .update(|cx| {
                edit_tool.clone().run(
                    ToolInput::resolved(EditFileToolInput {
                        path: "root/file.rs".into(),
                        edits: vec![
                            Edit {
                                old_text: "keyboard WASD, voxel-based".into(),
                                new_text: "arrow keys".into(),
                            },
                            Edit {
                                old_text: "    spaces_old();".into(),
                                new_text: "    spaces_new();\n    spaces_more();".into(),
                            },
                            Edit {
                                old_text: "\ttabs_old();".into(),
                                new_text: "\ttabs_new();\n\ttabs_more();".into(),
                            },
                            Edit {
                                old_text: "OLD".into(),
                                new_text: "NEW\n".into(),
                            },
                            Edit {
                                old_text: "foo\n".into(),
                                new_text: "bar\n".into(),
                            },
                        ],
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        let EditFileToolOutput::Success { new_text, .. } = result.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(
            new_text,
            concat!(
                "fn spaces() {\n",
                "    spaces_new();\n",
                "    spaces_more();\n",
                "}\n",
                "fn tabs() {\n",
                "\ttabs_new();\n",
                "\ttabs_more();\n",
                "}\n",
                "controls: arrow keys\n",
                "prefix NEW\n",
                " suffix\n",
                "foo suffix\n",
                "bar\n",
            )
        );
        assert!(
            project.read_with(cx, |project, cx| {
                project
                    .find_project_path("root/file.rs", cx)
                    .and_then(|path| project.get_open_buffer(&path, cx))
                    .is_none()
            }),
            "direct disk edit must not open a resident Buffer"
        );
    }

    #[gpui::test]
    async fn test_edit_preserves_bom_and_crlf_and_supports_normalized_fuzzy_match(
        cx: &mut TestAppContext,
    ) {
        let initial = "\u{FEFF}line 1\u{00A0}— “hello”   \r\nline 2\r\n";
        let (edit_tool, project, action_log, fs, _thread) =
            setup_test(cx, json!({"file.txt": initial})).await;

        let result = cx
            .update(|cx| {
                edit_tool.clone().run(
                    ToolInput::resolved(EditFileToolInput {
                        path: "root/file.txt".into(),
                        edits: vec![Edit {
                            // ASCII hyphen, straight quotes, normal space, trimmed trailing spaces
                            old_text: "line 1 - \"hello\"".into(),
                            new_text: "line 1 updated\nline 1b".into(),
                        }],
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        let EditFileToolOutput::Success { new_text, .. } = result.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(new_text, "line 1 updated\nline 1b\nline 2\n");

        let on_disk = fs.load(path!("/root/file.txt").as_ref()).await.unwrap();
        assert_eq!(on_disk, "\u{FEFF}line 1 updated\r\nline 1b\r\nline 2\r\n");

        assert!(project.read_with(cx, |project, cx| {
            project
                .find_project_path("root/file.txt", cx)
                .and_then(|path| project.get_open_buffer(&path, cx))
                .is_none()
        }));

        // Rejecting the edit must restore the exact original BOM and CRLF bytes on disk
        action_log
            .update(cx, |log, cx| {
                log.reject_file(path!("/root/file.txt").as_ref(), cx)
            })
            .await
            .unwrap();
        let restored = fs.load(path!("/root/file.txt").as_ref()).await.unwrap();
        assert_eq!(restored, initial);
    }

    #[gpui::test]
    async fn test_streaming_edit_multiple_edits(cx: &mut TestAppContext) {
        let (edit_tool, _project, _action_log, _fs, _thread) = setup_test(
            cx,
            json!({"file.txt": "line 1\nline 2\nline 3\nline 4\nline 5\n"}),
        )
        .await;
        let result = cx
            .update(|cx| {
                edit_tool.clone().run(
                    ToolInput::resolved(EditFileToolInput {
                        path: "root/file.txt".into(),
                        edits: vec![
                            Edit {
                                old_text: "line 5".into(),
                                new_text: "modified line 5".into(),
                            },
                            Edit {
                                old_text: "line 1".into(),
                                new_text: "modified line 1".into(),
                            },
                        ],
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        let EditFileToolOutput::Success { new_text, .. } = result.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(
            new_text,
            "modified line 1\nline 2\nline 3\nline 4\nmodified line 5\n"
        );
    }

    #[gpui::test]
    async fn test_streaming_edit_adjacent_edits(cx: &mut TestAppContext) {
        let (edit_tool, _project, _action_log, _fs, _thread) = setup_test(
            cx,
            json!({"file.txt": "line 1\nline 2\nline 3\nline 4\nline 5\n"}),
        )
        .await;
        let result = cx
            .update(|cx| {
                edit_tool.clone().run(
                    ToolInput::resolved(EditFileToolInput {
                        path: "root/file.txt".into(),
                        edits: vec![
                            Edit {
                                old_text: "line 2".into(),
                                new_text: "modified line 2".into(),
                            },
                            Edit {
                                old_text: "line 3".into(),
                                new_text: "modified line 3".into(),
                            },
                        ],
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        let EditFileToolOutput::Success { new_text, .. } = result.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(
            new_text,
            "line 1\nmodified line 2\nmodified line 3\nline 4\nline 5\n"
        );
    }

    #[gpui::test]
    async fn test_streaming_edit_ascending_order_edits(cx: &mut TestAppContext) {
        let (edit_tool, _project, _action_log, _fs, _thread) = setup_test(
            cx,
            json!({"file.txt": "line 1\nline 2\nline 3\nline 4\nline 5\n"}),
        )
        .await;
        let result = cx
            .update(|cx| {
                edit_tool.clone().run(
                    ToolInput::resolved(EditFileToolInput {
                        path: "root/file.txt".into(),
                        edits: vec![
                            Edit {
                                old_text: "line 1".into(),
                                new_text: "modified line 1".into(),
                            },
                            Edit {
                                old_text: "line 5".into(),
                                new_text: "modified line 5".into(),
                            },
                        ],
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        let EditFileToolOutput::Success { new_text, .. } = result.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(
            new_text,
            "modified line 1\nline 2\nline 3\nline 4\nmodified line 5\n"
        );
    }

    #[gpui::test]
    async fn test_streaming_edit_nonexistent_file(cx: &mut TestAppContext) {
        let (edit_tool, _project, _action_log, _fs, _thread) = setup_test(cx, json!({})).await;
        let result = cx
            .update(|cx| {
                edit_tool.clone().run(
                    ToolInput::resolved(EditFileToolInput {
                        path: "root/nonexistent_file.txt".into(),
                        edits: vec![Edit {
                            old_text: "foo".into(),
                            new_text: "bar".into(),
                        }],
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        let EditFileToolOutput::Error {
            error,
            diff,
            input_path,
        } = result.unwrap_err()
        else {
            panic!("expected error");
        };
        assert_eq!(error, "无法编辑文件: 路径未找到");
        assert!(diff.is_empty());
        assert_eq!(input_path, None);
    }

    #[gpui::test]
    async fn test_streaming_edit_global_skill_file(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root"), json!({})).await;
        let skill_dir = agent_skills::global_skills_dir().join("my-skill");
        fs.insert_tree(&skill_dir, json!({ "SKILL.md": "old content\n" }))
            .await;
        let (edit_tool, _project, _action_log, fs, _thread) =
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
            edit_tool.clone().run(
                ToolInput::resolved(EditFileToolInput {
                    path: input_path,
                    edits: vec![Edit {
                        old_text: "old content".into(),
                        new_text: "new content".into(),
                    }],
                }),
                event_stream,
                cx,
            )
        });

        event_rx.expect_update_fields().await;
        let auth = event_rx.expect_authorization().await;
        let title = auth.tool_call.title.value().expect("期望的授权标题");
        assert!(
            title.contains("代理技能"),
            "授权标题应提及代理技能,实际为:{title}",
        );
        auth.response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp::PermissionOptionId::new("allow"),
                acp::PermissionOptionKind::AllowOnce,
            ))
            .expect("授权响应应发送");

        let EditFileToolOutput::Success { new_text, .. } = task.await.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(new_text, "new content\n");
        assert_eq!(fs.load(&skill_file).await.unwrap(), "new content\n");
    }

    #[gpui::test]
    async fn test_streaming_edit_failed_match(cx: &mut TestAppContext) {
        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"file.txt": "hello world"})).await;
        let result = cx
            .update(|cx| {
                edit_tool.clone().run(
                    ToolInput::resolved(EditFileToolInput {
                        path: "root/file.txt".into(),
                        edits: vec![Edit {
                            old_text: "nonexistent text that is not in the file".into(),
                            new_text: "replacement".into(),
                        }],
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        let EditFileToolOutput::Error { error, .. } = result.unwrap_err() else {
            panic!("expected error");
        };
        assert!(
            error.contains("无法找到") && error.contains("匹配文本"),
            "预期错误包含匹配失败提示,但实际为: {error}"
        );
    }

    #[gpui::test]
    async fn test_streaming_edit_rejects_overlapping_matches(cx: &mut TestAppContext) {
        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"file.txt": "aaaaa"})).await;
        let result = cx
            .update(|cx| {
                edit_tool.clone().run(
                    ToolInput::resolved(EditFileToolInput {
                        path: "root/file.txt".into(),
                        edits: vec![Edit {
                            old_text: "aaaa".into(),
                            new_text: "replacement".into(),
                        }],
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        let EditFileToolOutput::Error { error, diff, .. } = result.unwrap_err() else {
            panic!("expected error");
        };
        assert!(error.contains("匹配到多个位置"));
        assert!(diff.is_empty());
    }

    /// When the edit fails after a session is created but before any edits are
    /// actually applied (e.g., the first `old_text` doesn't match), the empty
    /// diff placeholder in the UI should be replaced with the error message.
    #[gpui::test]
    async fn test_streaming_edit_surfaces_error_when_no_edits_applied(cx: &mut TestAppContext) {
        async fn find_first_text_content_in_events(
            receiver: &mut crate::ToolCallEventStreamReceiver,
        ) -> Option<String> {
            use futures::StreamExt as _;
            while let Some(event) = receiver.next().await {
                let Ok(crate::ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(update))) =
                    event
                else {
                    continue;
                };
                let Some(content) = update.content.take() else {
                    continue;
                };
                for item in content {
                    if let acp::ToolCallContent::Content(content) = item
                        && let acp::ContentBlock::Text(text) = content.content
                    {
                        return Some(text.text);
                    }
                }
            }
            None
        }

        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"file.txt": "hello world"})).await;
        let (event_stream, mut receiver) = ToolCallEventStream::test();
        let task = cx.update(|cx| {
            edit_tool.clone().run(
                ToolInput::resolved(EditFileToolInput {
                    path: "root/file.txt".into(),
                    edits: vec![Edit {
                        old_text: "nonexistent text that is not in the file".into(),
                        new_text: "replacement".into(),
                    }],
                }),
                event_stream,
                cx,
            )
        });

        let EditFileToolOutput::Error { error, diff, .. } = task.await.unwrap_err() else {
            panic!("expected error");
        };
        assert!(diff.is_empty(), "完整性检查:不应应用任何编辑",);

        let content_text = find_first_text_content_in_events(&mut receiver).await;
        assert_eq!(
            content_text.as_deref(),
            Some(error.as_str()),
            "预期失败消息会作为工具调用内容呈现",
        );
    }

    #[gpui::test]
    async fn test_edit_does_not_open_buffer_during_or_after_edit(cx: &mut TestAppContext) {
        let (edit_tool, project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"file.txt": "line 1\nline 2\nline 3\n"})).await;
        let (mut sender, input) = ToolInput::<EditFileToolInput>::test();
        let (event_stream, _receiver) = ToolCallEventStream::test();
        let task = cx.update(|cx| edit_tool.clone().run(input, event_stream, cx));

        sender.send_partial(json!({
            "path": "root/file.txt"
        }));
        cx.run_until_parked();
        assert!(project.read_with(cx, |project, cx| {
            project
                .find_project_path("root/file.txt", cx)
                .and_then(|path| project.get_open_buffer(&path, cx))
                .is_none()
        }));

        sender.send_full(json!({
            "path": "root/file.txt",
            "edits": [{"old_text": "line 2", "new_text": "modified line 2"}]
        }));

        let result = task.await;
        let EditFileToolOutput::Success { new_text, .. } = result.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(new_text, "line 1\nmodified line 2\nline 3\n");
        assert!(project.read_with(cx, |project, cx| {
            project
                .find_project_path("root/file.txt", cx)
                .and_then(|path| project.get_open_buffer(&path, cx))
                .is_none()
        }));
    }

    #[gpui::test]
    async fn test_streaming_cancellation_during_partials(cx: &mut TestAppContext) {
        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"file.txt": "hello world"})).await;
        let (mut sender, input) = ToolInput::<EditFileToolInput>::test();
        let (event_stream, _receiver, mut cancellation_tx) =
            ToolCallEventStream::test_with_cancellation();
        let task = cx.update(|cx| edit_tool.clone().run(input, event_stream, cx));

        // Send a partial
        sender.send_partial(json!({}));
        cx.run_until_parked();

        // Cancel during streaming
        ToolCallEventStream::signal_cancellation_with_sender(&mut cancellation_tx);
        cx.run_until_parked();

        // The sender is still alive so the partial loop should detect cancellation
        // We need to drop the sender to also unblock recv() if the loop didn't catch it
        drop(sender);

        let result = task.await;
        let EditFileToolOutput::Error { error, .. } = result.unwrap_err() else {
            panic!("expected error");
        };
        assert!(
            error.contains("cancelled"),
            "预期取消错误,但实际为: {error}"
        );
    }

    #[gpui::test]
    async fn test_streaming_edit_with_multiple_partials(cx: &mut TestAppContext) {
        let (edit_tool, _project, _action_log, _fs, _thread) = setup_test(
            cx,
            json!({"file.txt": "line 1\nline 2\nline 3\nline 4\nline 5\n"}),
        )
        .await;
        let (mut sender, input) = ToolInput::<EditFileToolInput>::test();
        let (event_stream, _receiver) = ToolCallEventStream::test();
        let task = cx.update(|cx| edit_tool.clone().run(input, event_stream, cx));

        // Simulate fine-grained streaming of the JSON
        sender.send_partial(json!({}));
        cx.run_until_parked();

        sender.send_partial(json!({
            "path": "root/file.txt"
        }));
        cx.run_until_parked();

        sender.send_partial(json!({
            "path": "root/file.txt",
        }));
        cx.run_until_parked();

        sender.send_partial(json!({
            "path": "root/file.txt",
            "edits": [{"old_text": "line 1"}]
        }));
        cx.run_until_parked();

        sender.send_partial(json!({
            "path": "root/file.txt",
            "edits": [
                {"old_text": "line 1", "new_text": "modified line 1"},
                {"old_text": "line 5"}
            ]
        }));
        cx.run_until_parked();

        // Send final complete input
        sender.send_full(json!({
            "path": "root/file.txt",
            "edits": [
                {"old_text": "line 1", "new_text": "modified line 1"},
                {"old_text": "line 5", "new_text": "modified line 5"}
            ]
        }));

        let result = task.await;
        let EditFileToolOutput::Success { new_text, .. } = result.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(
            new_text,
            "modified line 1\nline 2\nline 3\nline 4\nmodified line 5\n"
        );
    }

    #[gpui::test]
    async fn test_edit_detects_ambiguous_match_on_disk(cx: &mut TestAppContext) {
        let (edit_tool, _project, _action_log, fs, _thread) =
            setup_test(cx, json!({"file.txt": "old value\nold value\n"})).await;
        let result = cx
            .update(|cx| {
                edit_tool.clone().run(
                    ToolInput::resolved(EditFileToolInput {
                        path: "root/file.txt".into(),
                        edits: vec![Edit {
                            old_text: "old value".into(),
                            new_text: "new value".into(),
                        }],
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        let EditFileToolOutput::Error { error, .. } = result.unwrap_err() else {
            panic!("expected ambiguous match error");
        };
        assert_eq!(
            error,
            "编辑 0 在文件中的第 1、2 行匹配到多个位置。请在 old_text 中提供更多上下文以唯一定位该位置。"
        );
        assert_eq!(
            fs.load(path!("/root/file.txt").as_ref()).await.unwrap(),
            "old value\nold value\n"
        );
    }

    #[gpui::test]
    async fn test_edit_multi_edit_failure_is_atomic_on_disk(cx: &mut TestAppContext) {
        let (edit_tool, _project, _action_log, fs, _thread) =
            setup_test(cx, json!({"file.txt": "line 1\nline 2\nline 3\n"})).await;
        let result = cx
            .update(|cx| {
                edit_tool.clone().run(
                    ToolInput::resolved(EditFileToolInput {
                        path: "root/file.txt".into(),
                        edits: vec![
                            Edit {
                                old_text: "line 1".into(),
                                new_text: "MODIFIED".into(),
                            },
                            Edit {
                                old_text: "nonexistent text".into(),
                                new_text: "whatever".into(),
                            },
                        ],
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        let EditFileToolOutput::Error { error, diff, .. } = result.unwrap_err() else {
            panic!("expected error");
        };
        assert!(
            error.contains("无法找到索引 1 处编辑的匹配文本"),
            "预期编辑 1 失败的错误,实际为: {error}"
        );
        assert!(diff.is_empty());
        assert_eq!(
            fs.load(path!("/root/file.txt").as_ref()).await.unwrap(),
            "line 1\nline 2\nline 3\n",
            "partial edits must never be written to disk when a later edit fails"
        );
    }

    #[gpui::test]
    async fn test_streaming_no_partials_direct_final(cx: &mut TestAppContext) {
        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"file.txt": "line 1\nline 2\nline 3\n"})).await;
        let (mut sender, input) = ToolInput::<EditFileToolInput>::test();
        let (event_stream, _receiver) = ToolCallEventStream::test();
        let task = cx.update(|cx| edit_tool.clone().run(input, event_stream, cx));

        // Send final immediately with no partials (simulates non-streaming path)
        sender.send_full(json!({
            "path": "root/file.txt",
            "edits": [{"old_text": "line 2", "new_text": "modified line 2"}]
        }));

        let result = task.await;
        let EditFileToolOutput::Success { new_text, .. } = result.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(new_text, "line 1\nmodified line 2\nline 3\n");
    }

    #[gpui::test]
    async fn test_streaming_input_partials_then_final(cx: &mut TestAppContext) {
        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"file.txt": "line 1\nline 2\nline 3\n"})).await;
        let (mut sender, input): (ToolInputSender, ToolInput<EditFileToolInput>) =
            ToolInput::test();
        let (event_stream, _event_rx) = ToolCallEventStream::test();
        let task = cx.update(|cx| edit_tool.clone().run(input, event_stream, cx));

        // Send progressively more complete partial snapshots, as the LLM would
        sender.send_partial(json!({}));
        cx.run_until_parked();

        sender.send_partial(json!({
            "path": "root/file.txt",
        }));
        cx.run_until_parked();

        sender.send_partial(json!({
            "path": "root/file.txt",
            "edits": [{"old_text": "line 2", "new_text": "modified line 2"}]
        }));
        cx.run_until_parked();

        // Send the final complete input
        sender.send_full(json!({
            "path": "root/file.txt",
            "edits": [{"old_text": "line 2", "new_text": "modified line 2"}]
        }));

        let result = task.await;
        let EditFileToolOutput::Success { new_text, .. } = result.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(new_text, "line 1\nmodified line 2\nline 3\n");
    }

    #[gpui::test]
    async fn test_streaming_input_sender_dropped_before_final(cx: &mut TestAppContext) {
        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"file.txt": "hello world\n"})).await;
        let (mut sender, input): (ToolInputSender, ToolInput<EditFileToolInput>) =
            ToolInput::test();
        let (event_stream, _event_rx) = ToolCallEventStream::test();
        let task = cx.update(|cx| edit_tool.clone().run(input, event_stream, cx));

        // Send a partial then drop the sender without sending final
        sender.send_partial(json!({}));
        cx.run_until_parked();

        drop(sender);

        let result = task.await;
        assert!(
            result.is_err(),
            "当发送者在未发送最终输入的情况下被丢弃时,工具应报错"
        );
    }

    #[gpui::test]
    async fn test_streaming_resolve_path_for_editing_file(cx: &mut TestAppContext) {
        let mode = EditSessionMode::Edit;

        let path_with_root = "root/dir/subdir/existing.txt";
        let path_without_root = "dir/subdir/existing.txt";
        let result = test_resolve_path(&mode, path_with_root, cx);
        assert_resolved_path_eq(result.await, rel_path(path_without_root));

        let result = test_resolve_path(&mode, path_without_root, cx);
        assert_resolved_path_eq(result.await, rel_path(path_without_root));

        let result = test_resolve_path(&mode, "root/nonexistent.txt", cx);
        assert_eq!(result.await.unwrap_err(), "无法编辑文件: 路径未找到");

        let result = test_resolve_path(&mode, "root/dir", cx);
        assert_eq!(
            result.await.unwrap_err(),
            "无法编辑文件: 路径是目录"
        );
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
                        "existing.txt": "hello"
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
        let actual = path.expect("Should return valid path").path;
        assert_eq!(actual.as_ref(), expected);
    }

    #[gpui::test]
    async fn test_streaming_authorize(cx: &mut TestAppContext) {
        let (edit_tool, _project, _action_log, _fs, _thread) = setup_test(cx, json!({})).await;

        // Test 1: Path with .weft component should require confirmation
        let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
        let _auth = cx
            .update(|cx| edit_tool.authorize(&PathBuf::from(".weft/settings.json"), &stream_tx, cx));

        let event = stream_rx.expect_authorization().await;
        assert_eq!(
            event.tool_call.title,
            MaybeUndefined::Value("编辑 `.weft/settings.json`(本地设置)".into())
        );

        // Test 2: Path outside project should require confirmation
        let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
        let _auth =
            cx.update(|cx| edit_tool.authorize(&PathBuf::from("/etc/hosts"), &stream_tx, cx));

        let event = stream_rx.expect_authorization().await;
        assert_eq!(
            event.tool_call.title,
            MaybeUndefined::Value("编辑 `/etc/hosts`".into())
        );

        // Test 3: Relative path without .weft should not require confirmation
        let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
        cx.update(|cx| edit_tool.authorize(&PathBuf::from("root/src/main.rs"), &stream_tx, cx))
            .await
            .unwrap();
        assert!(stream_rx.try_recv().is_err());

        // Test 4: Path with .weft in the middle should require confirmation
        let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
        let _auth = cx.update(|cx| {
            edit_tool.authorize(&PathBuf::from("root/.weft/tasks.json"), &stream_tx, cx)
        });
        let event = stream_rx.expect_authorization().await;
        assert_eq!(
            event.tool_call.title,
            MaybeUndefined::Value("编辑 `root/.weft/tasks.json`(本地设置)".into())
        );

        // Test 5: When global default is allow, sensitive and outside-project
        // paths still require confirmation
        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = settings::ToolPermissionMode::Allow;
            agent_settings::AgentSettings::override_global(settings, cx);
        });

        // 5.1: .weft/settings.json is a sensitive path — still prompts
        let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
        let _auth = cx
            .update(|cx| edit_tool.authorize(&PathBuf::from(".weft/settings.json"), &stream_tx, cx));
        let event = stream_rx.expect_authorization().await;
        assert_eq!(
            event.tool_call.title,
            MaybeUndefined::Value("编辑 `.weft/settings.json`(本地设置)".into())
        );

        // 5.2: /etc/hosts is outside the project, but Allow auto-approves
        let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
        cx.update(|cx| edit_tool.authorize(&PathBuf::from("/etc/hosts"), &stream_tx, cx))
            .await
            .unwrap();
        assert!(stream_rx.try_recv().is_err());

        // 5.3: Normal in-project path with allow — no confirmation needed
        let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
        cx.update(|cx| edit_tool.authorize(&PathBuf::from("root/src/main.rs"), &stream_tx, cx))
            .await
            .unwrap();
        assert!(stream_rx.try_recv().is_err());

        // 5.4: With Confirm default, non-project paths still prompt
        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = settings::ToolPermissionMode::Confirm;
            agent_settings::AgentSettings::override_global(settings, cx);
        });

        let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
        let _auth =
            cx.update(|cx| edit_tool.authorize(&PathBuf::from("/etc/hosts"), &stream_tx, cx));

        let event = stream_rx.expect_authorization().await;
        assert_eq!(
            event.tool_call.title,
            MaybeUndefined::Value("编辑 `/etc/hosts`".into())
        );

        // 5.5: .agents/skills is a sensitive path — still prompts. The
        // sensitive-path classifier runs regardless of the default mode, so
        // it doesn't matter that we're now in Confirm mode — we're checking
        // that the path is recognized and gets the "(代理技能)" tag.
        let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
        let _auth = cx.update(|cx| {
            edit_tool.authorize(
                &PathBuf::from("root/.agents/skills/my-skill/SKILL.md"),
                &stream_tx,
                cx,
            )
        });
        let event = stream_rx.expect_authorization().await;
        assert_eq!(
            event.tool_call.title,
            MaybeUndefined::Value("编辑 `root/.agents/skills/my-skill/SKILL.md`(代理技能)".into())
        );
        // Skills always prompt, so no "始终允许" option is offered.
        assert!(
            event
                .options
                .first_option_of_kind(acp::PermissionOptionKind::AllowAlways)
                .is_none(),
            "代理技能提示不得提供\"始终允许\"选项: {:?}",
            event.options,
        );
        assert!(
            matches!(event.options, acp_thread::PermissionOptions::Flat(_)),
            "代理技能提示应使用平铺的允许/拒绝选项: {:?}",
            event.options,
        );

        // 5.6: The global .agents/skills directory is sensitive — still prompts
        let global_skill_path = agent_skills::global_skills_dir()
            .join("my-skill")
            .join("SKILL.md");
        let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
        let _auth = cx.update(|cx| edit_tool.authorize(&global_skill_path, &stream_tx, cx));
        let event = stream_rx.expect_authorization().await;
        assert!(
            event
                .tool_call
                .title
                .value()
                .is_some_and(|title| title.ends_with("(代理技能)"))
        );
    }

    #[gpui::test]
    async fn test_streaming_authorize_always_confirm_in_project(cx: &mut TestAppContext) {
        let (edit_tool, _project, _action_log, _fs, _thread) = setup_test(
            cx,
            json!({"src": {"main.rs": ""}, "secrets": {"key.pem": ""}}),
        )
        .await;

        for default in [
            settings::ToolPermissionMode::Confirm,
            settings::ToolPermissionMode::Allow,
        ] {
            cx.update(|cx| {
                let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
                settings.tool_permissions.default = default;
                settings.tool_permissions.tools.insert(
                    EditFileTool::NAME.into(),
                    agent_settings::ToolRules {
                        always_confirm: vec![
                            agent_settings::CompiledRegex::new("^root/secrets/", false).unwrap(),
                        ],
                        ..Default::default()
                    },
                );
                agent_settings::AgentSettings::override_global(settings, cx);
            });

            // The second path only matches the pattern once `..` is collapsed.
            for path in ["root/secrets/key.pem", "root/src/../secrets/key.pem"] {
                let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
                let _auth =
                    cx.update(|cx| edit_tool.authorize(&PathBuf::from(path), &stream_tx, cx));
                let event = stream_rx.expect_authorization().await;
                assert_eq!(
                    event.tool_call.title,
                    MaybeUndefined::Value(format!("编辑 `{path}`")),
                    "default: {default:?}"
                );
            }

            let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
            cx.update(|cx| edit_tool.authorize(&PathBuf::from("root/src/main.rs"), &stream_tx, cx))
                .await
                .unwrap();
            assert!(
                stream_rx.try_recv().is_err(),
                "a path that matches no pattern should not prompt (default: {default:?})"
            );
        }
    }

    /// `.agents/foo/../skills/SKILL.md` would slip past the raw
    /// `is_agents_skills_path` check (the components `.agents` and
    /// `skills` aren't consecutive once `..` sits between them), but it
    /// canonicalizes to a path inside `.agents/skills/`, so it has to
    /// still prompt with the agent-skills tag.
    #[gpui::test]
    async fn test_streaming_authorize_blocks_dotdot_skills_bypass(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".agents": {
                    "foo": {},
                    "skills": { "my-skill": { "SKILL.md": "target" } },
                },
            }),
        )
        .await;
        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test_with_fs(cx, fs, &[path!("/root").as_ref()]).await;

        let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
        let _auth = cx.update(|cx| {
            edit_tool.authorize(
                &PathBuf::from(path!("/root/.agents/foo/../skills/my-skill/SKILL.md")),
                &stream_tx,
                cx,
            )
        });
        let event = stream_rx.expect_authorization().await;
        assert!(
            event
                .tool_call
                .title
                .value()
                .is_some_and(|title| title.ends_with("(代理技能)")),
            "`..` 遍历进入 .agents/skills 仍必须提示: {:?}",
            event.tool_call.title,
        );
    }

    /// `.weft/foo/../../safe.json` similarly sidesteps the consecutive-
    /// component scan for `.weft/`, so the canonical-path recheck has to
    /// catch it. (We escape *out* of `.weft/` here and back in via `..`,
    /// just to confirm the recheck doesn't naively trust the raw scan.)
    #[gpui::test]
    async fn test_streaming_authorize_blocks_dotdot_settings_bypass(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".weft": { "foo": {}, "settings.json": "{}" },
            }),
        )
        .await;
        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test_with_fs(cx, fs, &[path!("/root").as_ref()]).await;

        let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
        let _auth = cx.update(|cx| {
            edit_tool.authorize(
                &PathBuf::from(path!("/root/.weft/foo/../settings.json")),
                &stream_tx,
                cx,
            )
        });
        let event = stream_rx.expect_authorization().await;
        assert!(
            event
                .tool_call
                .title
                .value()
                .is_some_and(|title| title.ends_with("(本地设置)")),
            "`..` 遍历进入 .weft 仍必须提示: {:?}",
            event.tool_call.title,
        );
    }

    /// An intra-project symlink like `safe -> .weft` keeps a path's
    /// raw components clean of `.weft`, and `resolve_project_path`
    /// (correctly) doesn't flag the symlink as an escape because the
    /// target stays inside the worktree. The canonical-path recheck is
    /// the only thing standing between the agent and a silent settings
    /// rewrite, so verify it fires.
    #[gpui::test]
    async fn test_streaming_authorize_blocks_intra_project_symlink_bypass(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".weft": { "settings.json": "{}" },
            }),
        )
        .await;
        fs.insert_symlink(path!("/root/safe"), PathBuf::from(".weft"))
            .await;
        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test_with_fs(cx, fs, &[path!("/root").as_ref()]).await;

        let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
        let _auth = cx.update(|cx| {
            edit_tool.authorize(
                &PathBuf::from(path!("/root/safe/settings.json")),
                &stream_tx,
                cx,
            )
        });
        let event = stream_rx.expect_authorization().await;
        assert!(
            event
                .tool_call
                .title
                .value()
                .is_some_and(|title| title.ends_with("(本地设置)")),
            "指向 .weft 的项目内符号链接仍必须提示: {:?}",
            event.tool_call.title,
        );
    }

    /// Same as the previous test but for the agent-skills sensitive
    /// path, via an intra-project symlink `safe -> .agents/skills`.
    #[gpui::test]
    async fn test_streaming_authorize_blocks_intra_project_symlink_skills_bypass(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".agents": {
                    "skills": { "my-skill": { "SKILL.md": "target" } },
                },
            }),
        )
        .await;
        fs.insert_symlink(path!("/root/safe"), PathBuf::from(".agents/skills"))
            .await;
        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test_with_fs(cx, fs, &[path!("/root").as_ref()]).await;

        let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
        let _auth = cx.update(|cx| {
            edit_tool.authorize(
                &PathBuf::from(path!("/root/safe/my-skill/SKILL.md")),
                &stream_tx,
                cx,
            )
        });
        let event = stream_rx.expect_authorization().await;
        assert!(
            event
                .tool_call
                .title
                .value()
                .is_some_and(|title| title.ends_with("(代理技能)")),
            "指向 .agents/skills 的项目内符号链接仍必须提示: {:?}",
            event.tool_call.title,
        );
    }

    #[gpui::test]
    async fn test_streaming_authorize_create_under_symlink_with_allow(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({})).await;
        fs.insert_tree("/outside", json!({})).await;
        fs.insert_symlink("/root/link", PathBuf::from("/outside"))
            .await;
        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test_with_fs(cx, fs, &[path!("/root").as_ref()]).await;

        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = settings::ToolPermissionMode::Allow;
            agent_settings::AgentSettings::override_global(settings, cx);
        });

        let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
        let authorize_task =
            cx.update(|cx| edit_tool.authorize(&PathBuf::from("link/new.txt"), &stream_tx, cx));

        let event = stream_rx.expect_authorization().await;
        assert!(
            event
                .tool_call
                .title
                .value()
                .is_some_and(|title| title.contains("指向项目外部")),
            "预期在外部符号链接下创建需要符号链接逃逸授权"
        );

        event
            .response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp::PermissionOptionId::new("allow"),
                acp::PermissionOptionKind::AllowOnce,
            ))
            .unwrap();
        authorize_task.await.unwrap();
    }

    #[gpui::test]
    async fn test_streaming_edit_file_symlink_escape_requests_authorization(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;
        fs.insert_tree(
            path!("/outside"),
            json!({
                "config.txt": "old content"
            }),
        )
        .await;
        fs.create_symlink(
            path!("/root/link_to_external").as_ref(),
            PathBuf::from("/outside"),
        )
        .await
        .unwrap();
        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test_with_fs(cx, fs, &[path!("/root").as_ref()]).await;

        let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
        let _authorize_task = cx.update(|cx| {
            edit_tool.authorize(
                &PathBuf::from("link_to_external/config.txt"),
                &stream_tx,
                cx,
            )
        });

        let auth = stream_rx.expect_authorization().await;
        let title = auth.tool_call.title.value().expect("期望的授权标题");
        assert!(
            title.contains("指向项目外部"),
            "标题应提及符号链接逃逸,实际为: {title}"
        );
    }

    #[gpui::test]
    async fn test_streaming_edit_file_symlink_escape_denied(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;
        fs.insert_tree(
            path!("/outside"),
            json!({
                "config.txt": "old content"
            }),
        )
        .await;
        fs.create_symlink(
            path!("/root/link_to_external").as_ref(),
            PathBuf::from("/outside"),
        )
        .await
        .unwrap();
        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test_with_fs(cx, fs, &[path!("/root").as_ref()]).await;

        let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
        let authorize_task = cx.update(|cx| {
            edit_tool.authorize(
                &PathBuf::from("link_to_external/config.txt"),
                &stream_tx,
                cx,
            )
        });

        let auth = stream_rx.expect_authorization().await;
        drop(auth); // deny by dropping

        let result = authorize_task.await;
        assert!(result.is_err(), "拒绝时应失败");
    }

    #[gpui::test]
    async fn test_streaming_edit_file_symlink_escape_honors_deny_policy(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.tool_permissions.tools.insert(
                "edit_file".into(),
                agent_settings::ToolRules {
                    default: Some(settings::ToolPermissionMode::Deny),
                    ..Default::default()
                },
            );
            agent_settings::AgentSettings::override_global(settings, cx);
        });

        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;
        fs.insert_tree(
            path!("/outside"),
            json!({
                "config.txt": "old content"
            }),
        )
        .await;
        fs.create_symlink(
            path!("/root/link_to_external").as_ref(),
            PathBuf::from("/outside"),
        )
        .await
        .unwrap();
        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test_with_fs(cx, fs, &[path!("/root").as_ref()]).await;

        let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
        let result = cx
            .update(|cx| {
                edit_tool.authorize(
                    &PathBuf::from("link_to_external/config.txt"),
                    &stream_tx,
                    cx,
                )
            })
            .await;

        assert!(result.is_err(), "策略拒绝时工具应失败");
        assert!(
            !matches!(
                stream_rx.try_recv(),
                Ok(Ok(crate::ThreadEvent::ToolCallAuthorization(_)))
            ),
            "拒绝策略不应发出符号链接授权提示",
        );
    }

    #[gpui::test]
    async fn test_streaming_authorize_global_config(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({})).await;
        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test_with_fs(cx, fs, &[path!("/project").as_ref()]).await;

        let test_cases = vec![
            (
                "/etc/hosts",
                true,
                "System file should require confirmation",
            ),
            (
                "/usr/local/bin/script",
                true,
                "System bin file should require confirmation",
            ),
            (
                "project/normal_file.rs",
                false,
                "Normal project file should not require confirmation",
            ),
        ];

        for (path, should_confirm, description) in test_cases {
            let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
            let auth = cx.update(|cx| edit_tool.authorize(&PathBuf::from(path), &stream_tx, cx));

            if should_confirm {
                stream_rx.expect_authorization().await;
            } else {
                auth.await.unwrap();
                assert!(
                    stream_rx.try_recv().is_err(),
                    "Failed for case: {} - path: {} - expected no confirmation but got one",
                    description,
                    path
                );
            }
        }
    }

    #[gpui::test]
    async fn test_streaming_needs_confirmation_with_multiple_worktrees(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(
            "/workspace/frontend",
            json!({
                "src": {
                    "main.js": "console.log('frontend');"
                }
            }),
        )
        .await;
        fs.insert_tree(
            "/workspace/backend",
            json!({
                "src": {
                    "main.rs": "fn main() {}"
                }
            }),
        )
        .await;
        fs.insert_tree(
            "/workspace/shared",
            json!({
                ".weft": {
                    "settings.json": "{}"
                }
            }),
        )
        .await;
        let (edit_tool, _project, _action_log, _fs, _thread) = setup_test_with_fs(
            cx,
            fs,
            &[
                path!("/workspace/frontend").as_ref(),
                path!("/workspace/backend").as_ref(),
                path!("/workspace/shared").as_ref(),
            ],
        )
        .await;

        let test_cases = vec![
            ("frontend/src/main.js", false, "File in first worktree"),
            ("backend/src/main.rs", false, "File in second worktree"),
            (
                "shared/.weft/settings.json",
                true,
                ".weft file in third worktree",
            ),
            ("/etc/hosts", true, "Absolute path outside all worktrees"),
            (
                "../outside/file.txt",
                true,
                "Relative path outside worktrees",
            ),
        ];

        for (path, should_confirm, description) in test_cases {
            let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
            let auth = cx.update(|cx| edit_tool.authorize(&PathBuf::from(path), &stream_tx, cx));

            if should_confirm {
                stream_rx.expect_authorization().await;
            } else {
                auth.await.unwrap();
                assert!(
                    stream_rx.try_recv().is_err(),
                    "Failed for case: {} - path: {} - expected no confirmation but got one",
                    description,
                    path
                );
            }
        }
    }

    #[gpui::test]
    async fn test_streaming_needs_confirmation_edge_cases(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({
                ".weft": {
                    "settings.json": "{}"
                },
                "src": {
                    ".weft": {
                        "local.json": "{}"
                    }
                }
            }),
        )
        .await;
        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test_with_fs(cx, fs, &[path!("/project").as_ref()]).await;

        let test_cases = vec![
            ("", false, "Empty path is treated as project root"),
            ("/", true, "Root directory should be outside project"),
            (
                "project/../other",
                true,
                "Path with .. that goes outside of root directory",
            ),
            (
                "project/./src/file.rs",
                false,
                "Path with . should work normally",
            ),
            #[cfg(target_os = "windows")]
            ("C:\\Windows\\System32\\hosts", true, "Windows system path"),
            #[cfg(target_os = "windows")]
            ("project\\src\\main.rs", false, "Windows-style project path"),
        ];

        for (path, should_confirm, description) in test_cases {
            let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
            let auth = cx.update(|cx| edit_tool.authorize(&PathBuf::from(path), &stream_tx, cx));

            cx.run_until_parked();

            if should_confirm {
                stream_rx.expect_authorization().await;
            } else {
                assert!(
                    stream_rx.try_recv().is_err(),
                    "Failed for case: {} - path: {} - expected no confirmation but got one",
                    description,
                    path
                );
                auth.await.unwrap();
            }
        }
    }

    #[gpui::test]
    async fn test_streaming_needs_confirmation_with_different_modes(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({
                "existing.txt": "content",
                ".weft": {
                    "settings.json": "{}"
                }
            }),
        )
        .await;
        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test_with_fs(cx, fs, &[path!("/project").as_ref()]).await;

        let modes = vec![EditSessionMode::Edit, EditSessionMode::Write];

        for _mode in modes {
            // Test .weft path with different modes
            let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
            let _auth = cx.update(|cx| {
                edit_tool.authorize(&PathBuf::from("project/.weft/settings.json"), &stream_tx, cx)
            });

            stream_rx.expect_authorization().await;

            // Test outside path with different modes
            let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
            let _auth = cx.update(|cx| {
                edit_tool.authorize(&PathBuf::from("/outside/file.txt"), &stream_tx, cx)
            });

            stream_rx.expect_authorization().await;

            // Test normal path with different modes
            let (stream_tx, mut stream_rx) = ToolCallEventStream::test();
            cx.update(|cx| {
                edit_tool.authorize(&PathBuf::from("project/normal.txt"), &stream_tx, cx)
            })
            .await
            .unwrap();
            assert!(stream_rx.try_recv().is_err());
        }
    }

    #[gpui::test]
    async fn test_streaming_initial_title_with_partial_input(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({})).await;
        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test_with_fs(cx, fs, &[path!("/project").as_ref()]).await;

        cx.update(|cx| {
            assert_eq!(
                edit_tool.initial_title(
                    Err(json!({
                        "path": "src/main.rs",
                    })),
                    cx
                ),
                "src/main.rs"
            );
            assert_eq!(
                edit_tool.initial_title(
                    Err(json!({
                        "path": "",
                    })),
                    cx
                ),
                DEFAULT_UI_TEXT
            );
            assert_eq!(
                edit_tool.initial_title(Err(serde_json::Value::Null), cx),
                DEFAULT_UI_TEXT
            );
        });
    }

    #[gpui::test]
    async fn test_streaming_consecutive_edits_work(cx: &mut TestAppContext) {
        let (edit_tool, project, action_log, _fs, _thread) =
            setup_test(cx, json!({"test.txt": "original content"})).await;
        let read_tool = Arc::new(crate::ReadFileTool::new(
            project.clone(),
            action_log.clone(),
            true,
        ));

        // Read the file first
        cx.update(|cx| {
            read_tool.clone().run(
                ToolInput::resolved(crate::ReadFileToolInput {
                    path: "root/test.txt".to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                }),
                ToolCallEventStream::test().0,
                cx,
            )
        })
        .await
        .unwrap();

        // First edit should work
        let edit_result = cx
            .update(|cx| {
                edit_tool.clone().run(
                    ToolInput::resolved(EditFileToolInput {
                        path: "root/test.txt".into(),
                        edits: vec![Edit {
                            old_text: "original content".into(),
                            new_text: "modified content".into(),
                        }],
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;
        assert!(
            edit_result.is_ok(),
            "First edit should succeed, got error: {:?}",
            edit_result.as_ref().err()
        );

        // Second edit should also work because the edit updated the recorded read time
        let edit_result = cx
            .update(|cx| {
                edit_tool.clone().run(
                    ToolInput::resolved(EditFileToolInput {
                        path: "root/test.txt".into(),
                        edits: vec![Edit {
                            old_text: "modified content".into(),
                            new_text: "further modified content".into(),
                        }],
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;
        assert!(
            edit_result.is_ok(),
            "Second consecutive edit should succeed, got error: {:?}",
            edit_result.as_ref().err()
        );
    }

    #[gpui::test]
    async fn test_streaming_external_modification_matching_edit_succeeds(cx: &mut TestAppContext) {
        let (edit_tool, project, action_log, fs, _thread) =
            setup_test(cx, json!({"test.txt": "original content"})).await;
        let read_tool = Arc::new(crate::ReadFileTool::new(
            project.clone(),
            action_log.clone(),
            true,
        ));

        // Read the file first
        cx.update(|cx| {
            read_tool.clone().run(
                ToolInput::resolved(crate::ReadFileToolInput {
                    path: "root/test.txt".to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                }),
                ToolCallEventStream::test().0,
                cx,
            )
        })
        .await
        .unwrap();

        // Simulate external modification
        cx.background_executor
            .advance_clock(std::time::Duration::from_secs(2));
        fs.save(
            path!("/root/test.txt").as_ref(),
            &"externally modified content".into(),
            language::LineEnding::Unix,
        )
        .await
        .unwrap();

        // Reload the buffer to pick up the new mtime
        let project_path = project
            .read_with(cx, |project, cx| {
                project.find_project_path("root/test.txt", cx)
            })
            .expect("Should find project path");
        let buffer = project
            .update(cx, |project, cx| project.open_buffer(project_path, cx))
            .await
            .unwrap();
        buffer
            .update(cx, |buffer, cx| buffer.reload(cx))
            .await
            .unwrap();

        cx.executor().run_until_parked();

        let result = cx
            .update(|cx| {
                edit_tool.clone().run(
                    ToolInput::resolved(EditFileToolInput {
                        path: "root/test.txt".into(),
                        edits: vec![Edit {
                            old_text: "externally modified content".into(),
                            new_text: "new content".into(),
                        }],
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await
            .unwrap();

        let EditFileToolOutput::Success {
            new_text,
            input_path,
            ..
        } = result
        else {
            panic!("expected success");
        };

        assert_eq!(new_text, "new content");
        assert_eq!(input_path, PathBuf::from("root/test.txt"));
    }

    #[gpui::test]
    async fn test_streaming_external_modification_mentioned_when_match_fails(
        cx: &mut TestAppContext,
    ) {
        let (edit_tool, project, action_log, fs, _thread) =
            setup_test(cx, json!({"test.txt": "original content"})).await;
        let read_tool = Arc::new(crate::ReadFileTool::new(
            project.clone(),
            action_log.clone(),
            true,
        ));

        cx.update(|cx| {
            read_tool.clone().run(
                ToolInput::resolved(crate::ReadFileToolInput {
                    path: "root/test.txt".to_string(),
                    ranges: None,
                    start_line: None,
                    end_line: None,
                }),
                ToolCallEventStream::test().0,
                cx,
            )
        })
        .await
        .unwrap();

        cx.background_executor
            .advance_clock(std::time::Duration::from_secs(2));
        fs.save(
            path!("/root/test.txt").as_ref(),
            &"externally modified content".into(),
            language::LineEnding::Unix,
        )
        .await
        .unwrap();

        let project_path = project
            .read_with(cx, |project, cx| {
                project.find_project_path("root/test.txt", cx)
            })
            .expect("Should find project path");
        let buffer = project
            .update(cx, |project, cx| project.open_buffer(project_path, cx))
            .await
            .unwrap();
        buffer
            .update(cx, |buffer, cx| buffer.reload(cx))
            .await
            .unwrap();

        cx.executor().run_until_parked();

        let result = cx
            .update(|cx| {
                edit_tool.clone().run(
                    ToolInput::resolved(EditFileToolInput {
                        path: "root/test.txt".into(),
                        edits: vec![Edit {
                            old_text: "original content".into(),
                            new_text: "new content".into(),
                        }],
                    }),
                    ToolCallEventStream::test().0,
                    cx,
                )
            })
            .await;

        let EditFileToolOutput::Error {
            error,
            diff,
            input_path,
        } = result.unwrap_err()
        else {
            panic!("expected error");
        };

        assert!(
            error.contains("无法找到索引 0 处编辑的匹配文本"),
            "错误应提及匹配失败,但实际为:{error}"
        );
        assert!(
            error.contains("自上次读取以来已在磁盘上更改"),
            "错误应提及可能的磁盘更改,但实际为:{error}"
        );
        assert!(diff.is_empty());
        assert_eq!(input_path, Some(PathBuf::from("root/test.txt")));
    }

    #[gpui::test]
    async fn test_streaming_overlapping_edits_resolved_sequentially(cx: &mut TestAppContext) {
        // Edit 1's replacement introduces text that contains edit 2's
        // old_text as a substring. Because edits resolve sequentially
        // against the current buffer, edit 2 finds a unique match in
        // the modified buffer and succeeds.
        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"file.txt": "aaa\nbbb\nccc\nddd\neee\n"})).await;
        let (mut sender, input) = ToolInput::<EditFileToolInput>::test();
        let (event_stream, _receiver) = ToolCallEventStream::test();
        let task = cx.update(|cx| edit_tool.clone().run(input, event_stream, cx));

        // Setup: resolve the buffer
        sender.send_partial(json!({
            "path": "root/file.txt",
        }));
        cx.run_until_parked();

        // Edit 1 replaces "bbb\nccc" with "XXX\nccc\nddd", so the
        // buffer becomes "aaa\nXXX\nccc\nddd\nddd\neee\n".
        // Edit 2's old_text "ccc\nddd" matches the first occurrence
        // in the modified buffer and replaces it with "ZZZ".
        // Edit 3 exists only to mark edit 2 as "complete" during streaming.
        sender.send_partial(json!({
            "path": "root/file.txt",
            "edits": [
                {"old_text": "bbb\nccc", "new_text": "XXX\nccc\nddd"},
                {"old_text": "ccc\nddd", "new_text": "ZZZ"},
                {"old_text": "eee", "new_text": "DUMMY"}
            ]
        }));
        cx.run_until_parked();

        // Send the final input with all three edits.
        sender.send_full(json!({
            "path": "root/file.txt",
            "edits": [
                {"old_text": "bbb\nccc", "new_text": "XXX\nccc\nddd"},
                {"old_text": "ccc\nddd", "new_text": "ZZZ"},
                {"old_text": "eee", "new_text": "DUMMY"}
            ]
        }));

        let result = task.await;
        let EditFileToolOutput::Success { new_text, .. } = result.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(new_text, "aaa\nXXX\nZZZ\nddd\nDUMMY\n");
    }

    #[gpui::test]
    async fn test_streaming_edit_json_fixer_escape_corruption(cx: &mut TestAppContext) {
        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"file.txt": "hello\nworld\nfoo\n"})).await;
        let (mut sender, input) = ToolInput::<EditFileToolInput>::test();
        let (event_stream, _receiver) = ToolCallEventStream::test();
        let task = cx.update(|cx| edit_tool.clone().run(input, event_stream, cx));

        sender.send_partial(json!({
            "path": "root/file.txt",
        }));
        cx.run_until_parked();

        // Simulate JSON fixer producing a literal backslash when the LLM
        // stream cuts in the middle of a \n escape sequence.
        // The old_text "hello\nworld" would be streamed as:
        //   partial 1: old_text = "hello\\" (fixer closes incomplete \n as \\)
        //   partial 2: old_text = "hello\nworld" (fixer corrected the escape)
        sender.send_partial(json!({
            "path": "root/file.txt",
            "edits": [{"old_text": "hello\\"}]
        }));
        cx.run_until_parked();

        // Now the fixer corrects it to the real newline.
        sender.send_partial(json!({
            "path": "root/file.txt",
            "edits": [{"old_text": "hello\nworld"}]
        }));
        cx.run_until_parked();

        // Send final.
        sender.send_full(json!({
            "path": "root/file.txt",
            "edits": [{"old_text": "hello\nworld", "new_text": "HELLO\nWORLD"}]
        }));

        let result = task.await;
        let EditFileToolOutput::Success { new_text, .. } = result.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(new_text, "HELLO\nWORLD\nfoo\n");
    }

    #[gpui::test]
    async fn test_streaming_final_input_stringified_edits_succeeds(cx: &mut TestAppContext) {
        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"file.txt": "hello\nworld\n"})).await;
        let (mut sender, input) = ToolInput::<EditFileToolInput>::test();
        let (event_stream, _receiver) = ToolCallEventStream::test();
        let task = cx.update(|cx| edit_tool.clone().run(input, event_stream, cx));

        sender.send_partial(json!({
            "path": "root/file.txt",
        }));
        cx.run_until_parked();

        sender.send_full(json!({
            "path": "root/file.txt",
            "edits": "[{\"old_text\": \"hello\\nworld\", \"new_text\": \"HELLO\\nWORLD\"}]"
        }));

        let result = task.await;
        let EditFileToolOutput::Success { new_text, .. } = result.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(new_text, "HELLO\nWORLD\n");
    }

    // Verifies that after edit_file_tool edits a file directly on disk, the action log
    // reports changed files without opening a resident Buffer, and supports Reject / Undo.
    #[gpui::test]
    async fn test_edit_file_tool_registers_changed_files_without_open_buffer(
        cx: &mut TestAppContext,
    ) {
        let (edit_tool, project, action_log, fs, _thread) =
            setup_test(cx, json!({"file.txt": "line 1\nline 2\nline 3\n"})).await;
        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = settings::ToolPermissionMode::Allow;
            agent_settings::AgentSettings::override_global(settings, cx);
        });

        let (event_stream, _rx) = ToolCallEventStream::test();
        let task = cx.update(|cx| {
            edit_tool.clone().run(
                ToolInput::resolved(EditFileToolInput {
                    path: "root/file.txt".into(),
                    edits: vec![Edit {
                        old_text: "line 2".into(),
                        new_text: "modified line 2".into(),
                    }],
                }),
                event_stream,
                cx,
            )
        });

        let result = task.await;
        assert!(result.is_ok(), "编辑应成功:{:?}", result.err());

        cx.run_until_parked();

        assert!(
            project.read_with(cx, |project, cx| {
                project
                    .find_project_path("root/file.txt", cx)
                    .and_then(|path| project.get_open_buffer(&path, cx))
                    .is_none()
            }),
            "edit_file must not open a resident Buffer"
        );
        let changed = action_log.read_with(cx, |log, cx| log.changed_files(cx));
        assert_eq!(changed.len(), 1);
        assert!(action_log.read_with(cx, |log, cx| log.has_changed_files(cx)));

        action_log
            .update(cx, |log, cx| log.reject_all_edits(cx))
            .await;
        cx.run_until_parked();
        assert_eq!(
            fs.load(path!("/root/file.txt").as_ref()).await.unwrap(),
            "line 1\nline 2\nline 3\n"
        );
    }

    #[gpui::test]
    async fn test_streaming_edit_file_tool_fields_out_of_order_in_edit_mode(
        cx: &mut TestAppContext,
    ) {
        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"file.txt": "old_content"})).await;
        let (mut sender, input) = ToolInput::<EditFileToolInput>::test();
        let (event_stream, _receiver) = ToolCallEventStream::test();
        let task = cx.update(|cx| edit_tool.clone().run(input, event_stream, cx));

        sender.send_partial(json!({
            "edits": [{"old_text": "old_content"}]
        }));
        cx.run_until_parked();

        sender.send_partial(json!({
            "edits": [{"old_text": "old_content", "new_text": "new_content"}]
        }));
        cx.run_until_parked();

        sender.send_partial(json!({
            "edits": [{"old_text": "old_content", "new_text": "new_content"}],
            "path": "root"
        }));
        cx.run_until_parked();

        // Send final.
        sender.send_full(json!({
            "edits": [{"old_text": "old_content", "new_text": "new_content"}],
            "path": "root/file.txt"
        }));
        cx.run_until_parked();

        let result = task.await;
        let EditFileToolOutput::Success { new_text, .. } = result.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(new_text, "new_content");
    }

    #[gpui::test]
    async fn test_streaming_edit_file_tool_new_and_old_text_appear_together(
        cx: &mut TestAppContext,
    ) {
        let (tool, _project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"file.txt": "old_content"})).await;
        let (mut sender, input) = ToolInput::<EditFileToolInput>::test();
        let (event_stream, _receiver) = ToolCallEventStream::test();
        let task = cx.update(|cx| tool.clone().run(input, event_stream, cx));

        sender.send_partial(json!({
            "path": "root/file.txt"
        }));
        cx.run_until_parked();

        sender.send_partial(json!({
            "path": "root/file.txt",
            "edits": [{"new_text": "new_content", "old_text": "old"}]
        }));
        cx.run_until_parked();

        sender.send_partial(json!({
            "path": "root/file.txt",
            "edits": [{"new_text": "new_content", "old_text": "old_content"}]
        }));
        cx.run_until_parked();

        sender.send_full(json!({
            "path": "root/file.txt",
            "edits": [{"new_text": "new_content", "old_text": "old_content"}]
        }));
        cx.run_until_parked();

        let result = task.await;
        let EditFileToolOutput::Success { new_text, .. } = result.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(new_text, "new_content");
    }

    #[gpui::test]
    async fn test_streaming_edit_file_tool_new_text_before_old_text(cx: &mut TestAppContext) {
        let (tool, _project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"file.txt": "old_content"})).await;
        let (mut sender, input) = ToolInput::<EditFileToolInput>::test();
        let (event_stream, _receiver) = ToolCallEventStream::test();
        let task = cx.update(|cx| tool.clone().run(input, event_stream, cx));

        sender.send_partial(json!({
            "path": "root/file.txt"
        }));
        cx.run_until_parked();

        sender.send_partial(json!({
            "path": "root/file.txt",
            "edits": [{"new_text": "new_content"}]
        }));
        cx.run_until_parked();

        sender.send_partial(json!({
            "path": "root/file.txt",
            "edits": [{"new_text": "new_content", "old_text": ""}]
        }));
        cx.run_until_parked();

        sender.send_partial(json!({
            "path": "root/file.txt",
            "edits": [{"new_text": "new_content", "old_text": "old"}]
        }));
        cx.run_until_parked();

        sender.send_full(json!({
            "path": "root/file.txt",
            "edits": [{"new_text": "new_content", "old_text": "old_content"}]
        }));
        cx.run_until_parked();

        let result = task.await;
        let EditFileToolOutput::Success { new_text, .. } = result.unwrap() else {
            panic!("expected success");
        };
        assert_eq!(new_text, "new_content");
    }

    #[gpui::test]
    async fn test_streaming_edit_partial_last_line(cx: &mut TestAppContext) {
        let file_content = indoc::indoc! {r#"
            fn on_query_change(&mut self, cx: &mut Context<Self>) {
                self.filter(cx);
            }



            fn render_search(&self, cx: &mut Context<Self>) -> Div {
                div()
            }
        "#}
        .to_string();

        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"file.rs": file_content})).await;

        // The model sends old_text with a PARTIAL last line.
        let old_text = "}\n\n\n\nfn render_search";
        let new_text = "}\n\nfn render_search";

        let (mut sender, input) = ToolInput::<EditFileToolInput>::test();
        let (event_stream, _receiver) = ToolCallEventStream::test();
        let task = cx.update(|cx| edit_tool.clone().run(input, event_stream, cx));

        sender.send_full(json!({
            "path": "root/file.rs",
            "edits": [{"old_text": old_text, "new_text": new_text}]
        }));

        let result = task.await;
        let EditFileToolOutput::Success {
            new_text: final_text,
            ..
        } = result.unwrap()
        else {
            panic!("expected success");
        };

        // The edit should reduce 3 blank lines to 1 blank line before
        // fn render_search, without duplicating the function signature.
        let expected = file_content.replace("}\n\n\n\nfn render_search", "}\n\nfn render_search");
        pretty_assertions::assert_eq!(
            final_text,
            expected,
            "编辑应仅删除 render_search 之前的空行"
        );
    }

    #[gpui::test]
    async fn test_streaming_edit_preserves_blank_line_after_trailing_newline_replacement(
        cx: &mut TestAppContext,
    ) {
        let file_content = "before\ntarget\n\nafter\n";
        let old_text = "target\n";
        let new_text = "one\ntwo\ntarget\n";
        let expected = "before\none\ntwo\ntarget\n\nafter\n";

        let (edit_tool, _project, _action_log, _fs, _thread) =
            setup_test(cx, json!({"file.rs": file_content})).await;
        let (mut sender, input) = ToolInput::<EditFileToolInput>::test();
        let (event_stream, _receiver) = ToolCallEventStream::test();
        let task = cx.update(|cx| edit_tool.clone().run(input, event_stream, cx));

        sender.send_full(json!({
            "path": "root/file.rs",
            "edits": [{"old_text": old_text, "new_text": new_text}]
        }));

        let result = task.await;

        let EditFileToolOutput::Success {
            new_text: final_text,
            ..
        } = result.unwrap()
        else {
            panic!("expected success");
        };

        pretty_assertions::assert_eq!(final_text, expected, "编辑应在 test_after 之前保留一个空行");
    }

    #[test]
    fn test_input_deserializes_double_encoded_fields() {
        let input = serde_json::from_value::<EditFileToolInput>(json!({
            "path": "root/file.txt",
            "edits": "[{\"old_text\": \"hello\\nworld\", \"new_text\": \"HELLO\\nWORLD\"}]"
        }))
        .expect("输入应能反序列化");

        let edits = input.edits;
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].old_text, "hello\nworld");
        assert_eq!(edits[0].new_text, "HELLO\nWORLD");
    }

    #[test]
    fn test_wrong_edit_field_names_produce_actionable_error() {
        let err = serde_json::from_value::<EditFileToolInput>(json!({
            "path": "test.go",
            "edits": [{"old_str": "hello", "new_text": "world"}]
        }))
        .unwrap_err();

        // When the model uses incorrect field names, the error should
        // tell it what to fix.
        assert_eq!(err.to_string(), "missing field `old_text`");
    }

    async fn setup_test_with_fs(
        cx: &mut TestAppContext,
        fs: Arc<project::FakeFs>,
        worktree_paths: &[&std::path::Path],
    ) -> (
        Arc<EditFileTool>,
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
        let edit_tool = Arc::new(EditFileTool::new(
            project.clone(),
            thread.downgrade(),
            action_log.clone(),
            language_registry,
        ));
        (edit_tool, project, action_log, fs, thread)
    }

    async fn setup_test(
        cx: &mut TestAppContext,
        initial_tree: serde_json::Value,
    ) -> (
        Arc<EditFileTool>,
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
            // The default settings allow these tools; tests pick the mode via the global default.
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = settings::ToolPermissionMode::Confirm;
            settings.tool_permissions.tools.clear();
            agent_settings::AgentSettings::override_global(settings, cx);
        });
    }
}
