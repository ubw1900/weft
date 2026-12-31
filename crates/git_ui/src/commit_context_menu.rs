use crate::{commit_view::CommitView, create_tag_at_commit};
use git::{
    Oid,
    repository::{Branch, ResetGuard, ResetMode},
};
use gpui::{
    Action, ClipboardItem, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, KeyContext, SharedString,
    Subscription, WeakEntity, Window, actions,
};
use project::{
    GIT_COMMAND_TASK_TAG, Project,
    git_store::{CommitDataState, Repository},
};
use task::{TaskContext, TaskVariables, VariableName};
use ui::{
    Color, ContextMenu, ContextMenuEntry, DropdownMenu, IconName, IconPosition, TintColor,
    prelude::*,
};
use util::ResultExt as _;
use workspace::{ModalView, Workspace, notifications::DetachAndPromptErr as _};

actions!(
    git_graph,
    [
        /// Copies the SHA of the selected commit to the clipboard.
        CopyCommitSha,
        /// Copies a tag from the selected commit to the clipboard.
        CopyCommitTag,
        /// Opens the commit view for the selected commit.
        OpenCommitView,
    ]
);

const COMMIT_TAG_LIST_WIDTH_IN_REMS: Rems = rems(10.);
pub(crate) const CUSTOM_GIT_COMMANDS_DOCS_SLUG: &str = "tasks#custom-git-commands";

pub(crate) struct CommitContextMenuData {
    pub(crate) sha: Oid,
    pub(crate) tag_names: Vec<SharedString>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitContextMenuSource {
    GitGraph,
    GitPanel,
}

pub(crate) fn commit_context_menu(
    commit: CommitContextMenuData,
    source: CommitContextMenuSource,
    ref_name: Option<SharedString>,
    focus_handle: FocusHandle,
    key_context: Option<KeyContext>,
    repository: Option<WeakEntity<Repository>>,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<ContextMenu> {
    let sha = commit.sha;
    let sha_short = sha.display_short();
    let git_tasks = git_context_menu_tasks(
        git_task_context(&repository, sha, ref_name.as_deref(), cx),
        &workspace,
        cx,
    );
    let header = match &ref_name {
        Some(ref_name) => format!("引用 {ref_name}"),
        None => format!("提交 {sha_short}"),
    };

    ContextMenu::build(window, cx, move |context_menu, _, cx| {
        context_menu
            .when_some(key_context.clone(), |menu, key_context| {
                menu.parent_key_context(key_context)
            })
            .context(focus_handle)
            .header(header)
            .entry("查看差异", Some(OpenCommitView.boxed_clone()), {
                let repository = repository.clone();
                let workspace = workspace.clone();
                move |window, cx| {
                    let Some(repository) = repository.clone() else {
                        return;
                    };
                    CommitView::open(
                        sha.to_string(),
                        repository,
                        workspace.clone(),
                        Default::default(),
                        window,
                        cx,
                    );
                }
            })
            .entry(
                "复制 SHA",
                Some(CopyCommitSha.boxed_clone()),
                move |_window, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(sha.to_string()));
                },
            )
            .when_some(ref_name.clone(), |menu, ref_name| {
                menu.entry("复制引用名称", None, move |_window, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(ref_name.to_string()));
                })
            })
            .when(ref_name.is_none(), |menu| {
                menu.map(|menu| {
                    let tag_names = commit.tag_names.clone();
                    let copy_tag_label = "复制标签";

                    match tag_names.as_slice() {
                        [] => menu.item(
                            ContextMenuEntry::new(copy_tag_label)
                                .action(CopyCommitTag.boxed_clone())
                                .disabled(true),
                        ),
                        [tag_name] => {
                            let tag_name = tag_name.clone();
                            let label = format!("{copy_tag_label}: {tag_name}");
                            menu.entry(
                                label,
                                Some(CopyCommitTag.boxed_clone()),
                                move |_window, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        tag_name.to_string(),
                                    ));
                                },
                            )
                        }
                        _ => menu.submenu(copy_tag_label, move |menu, _window, _cx| {
                            let mut menu = menu.fixed_width(COMMIT_TAG_LIST_WIDTH_IN_REMS.into());

                            for tag_name in tag_names.clone() {
                                let tag_name_to_copy = tag_name.clone();
                                menu = menu.entry(tag_name, None, move |_window, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        tag_name_to_copy.to_string(),
                                    ));
                                });
                            }
                            menu
                        }),
                    }
                })
            })
            .entry("创建标签…", None, {
                let repository = repository.clone();
                let workspace = workspace.clone();
                move |window, cx| {
                    let Some(repository) = repository.as_ref().and_then(WeakEntity::upgrade) else {
                        return;
                    };
                    workspace
                        .update(cx, |workspace, cx| {
                            create_tag_at_commit(sha, false, repository, workspace, window, cx);
                        })
                        .log_err();
                }
            })
            .when(source == CommitContextMenuSource::GitPanel, |menu| {
                let repository = repository.clone();
                let workspace = workspace.clone();
                let can_reset = workspace.upgrade().is_some_and(|workspace| {
                    !workspace.read(cx).project().read(cx).is_read_only(cx)
                }) && repository
                    .as_ref()
                    .and_then(WeakEntity::upgrade)
                    .is_some_and(|repository| {
                        let repository = repository.read(cx);
                        repository.branch.is_some() && repository.head_commit.is_some()
                    });
                menu.entry("在 Git 图谱中显示", None, move |window, cx| {
                    window.dispatch_action(
                        Box::new(crate::git_graph::OpenAtCommit {
                            sha: sha.to_string(),
                        }),
                        cx,
                    );
                })
                .item(
                    ContextMenuEntry::new("重置当前分支到此提交…")
                        .disabled(!can_reset)
                        .handler(move |window, cx| {
                            let Some(repository) = repository.as_ref().and_then(WeakEntity::upgrade)
                            else {
                                return;
                            };
                            workspace
                                .update(cx, |workspace, cx| {
                                    ResetBranchModal::open(sha, repository, workspace, window, cx);
                                })
                                .log_err();
                        }),
                )
            })
            .map(|mut menu| {
                menu = menu.separator().header("自定义命令");

                if git_tasks.is_empty() {
                    return menu.item(
                        ContextMenuEntry::new("了解更多")
                            .icon(IconName::ArrowUpRight)
                            .icon_color(Color::Muted)
                            .icon_position(IconPosition::End)
                            .handler(|_window, cx| {
                                let docs_url =
                                    release_channel::docs_url(CUSTOM_GIT_COMMANDS_DOCS_SLUG, cx);
                                cx.open_url(&docs_url);
                            }),
                    );
                }

                for (task_source_kind, resolved_task) in git_tasks {
                    let label = resolved_task.display_label().to_string();
                    let workspace = workspace.clone();
                    menu = menu.entry(label, None, move |window, cx| {
                        workspace
                            .update(cx, |workspace, cx| {
                                workspace.schedule_resolved_task(
                                    task_source_kind.clone(),
                                    resolved_task.clone(),
                                    false,
                                    window,
                                    cx,
                                );
                            })
                            .ok();
                    });
                }

                menu
            })
    })
}

struct ResetBranchModal {
    project: Entity<Project>,
    repository: Entity<Repository>,
    branch: Branch,
    head: SharedString,
    target: Oid,
    mode: ResetMode,
    focus_handle: FocusHandle,
    _repository_subscription: Subscription,
}

impl ResetBranchModal {
    fn open(
        target: Oid,
        repository: Entity<Repository>,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut App,
    ) {
        let snapshot = repository.read(cx);
        let (Some(branch), Some(head)) = (snapshot.branch.clone(), snapshot.head_commit.as_ref())
        else {
            return;
        };
        let head = head.sha.clone();
        let project = workspace.project().clone();
        workspace.toggle_modal(window, cx, move |_, cx| Self {
            project,
            branch,
            head,
            target,
            mode: ResetMode::Mixed,
            focus_handle: cx.focus_handle(),
            _repository_subscription: cx.observe(&repository, |_, _, cx| cx.notify()),
            repository,
        });
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let can_write = !self.project.read(cx).is_read_only(cx);
        let reset = can_write.then(|| {
            self.repository.update(cx, |repository, cx| {
                repository.reset(
                    self.target.to_string(),
                    self.mode,
                    Some(ResetGuard {
                        branch_ref: self.branch.ref_name.to_string(),
                        head_sha: self.head.to_string(),
                    }),
                    cx,
                )
            })
        });
        cx.spawn(async move |_, _| {
            let Some(reset) = reset else {
                anyhow::bail!("当前项目为只读，无法重置分支。");
            };
            reset.await??;
            Ok(())
        })
        .detach_and_prompt_err("重置分支失败", window, cx, |error, _, _| {
            Some(error.to_string())
        });
        cx.emit(DismissEvent);
    }

    fn mode_label(mode: ResetMode) -> &'static str {
        match mode {
            ResetMode::Soft => "软重置 — 保留暂存区和工作区",
            ResetMode::Mixed => "混合重置 — 重置暂存区，保留工作区",
            ResetMode::Hard => "硬重置 — 重置暂存区和工作区",
        }
    }
}

impl EventEmitter<DismissEvent> for ResetBranchModal {}
impl ModalView for ResetBranchModal {}

impl Focusable for ResetBranchModal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ResetBranchModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let target = self.repository.update(cx, |repository, cx| {
            let sha = self.target.display_short();
            match repository.fetch_commit_data(self.target, false, cx) {
                CommitDataState::Loaded(data) => format!("{sha} · {}", data.subject),
                CommitDataState::Loading(_) => sha.to_string(),
            }
        });
        let hard_reset = self.mode == ResetMode::Hard;
        let modal = cx.weak_entity();
        let menu = ContextMenu::build(window, cx, |mut menu, _, _| {
            for mode in [ResetMode::Soft, ResetMode::Mixed, ResetMode::Hard] {
                let modal = modal.clone();
                menu = menu.toggleable_entry(
                    Self::mode_label(mode),
                    mode == self.mode,
                    IconPosition::Start,
                    None,
                    move |_, cx| {
                        modal
                            .update(cx, |modal, cx| {
                                modal.mode = mode;
                                cx.notify();
                            })
                            .log_err();
                    },
                );
            }
            menu
        });

        v_flex()
            .id("reset-branch-modal")
            .track_focus(&self.focus_handle)
            .tab_group()
            .key_context("ResetBranchModal")
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .elevation_2(cx)
            .w(rems(28.))
            .p_3()
            .gap_2()
            .child(Headline::new("重置当前分支").size(HeadlineSize::XSmall))
            .child(Label::new("确认将当前分支重置到以下提交？"))
            .child(Label::new(format!("当前分支：{}", self.branch.name())).truncate())
            .child(Label::new(format!("目标提交：{target}")).truncate())
            .child(
                DropdownMenu::new("reset-mode", Self::mode_label(self.mode), menu)
                    .aria_label("重置模式")
                    .full_width(true)
                    .tab_index(0),
            )
            .child(Label::new("重置不会自动更新远端分支。"))
            .when(hard_reset, |modal| {
                modal.child(
                    Label::new("硬重置会丢弃已跟踪文件中的未提交修改，也可能覆盖挡住目标路径的未跟踪文件。")
                        .color(Color::Error),
                )
            })
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cancel-reset", "取消")
                            .tab_index(0isize)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        Button::new("confirm-reset", "重置")
                            .tab_index(0isize)
                            .style(ButtonStyle::Tinted(if hard_reset {
                                TintColor::Error
                            } else {
                                TintColor::Accent
                            }))
                            .on_click(cx.listener(|this, _, window, cx| this.confirm(window, cx))),
                    ),
            )
    }
}

pub(crate) fn git_task_context(
    repository: &Option<WeakEntity<Repository>>,
    commit_sha: git::Oid,
    ref_name: Option<&str>,
    cx: &App,
) -> Option<TaskContext> {
    let repository_path = repository
        .as_ref()?
        .upgrade()?
        .read(cx)
        .work_directory_abs_path
        .to_path_buf();
    let repository_name = repository_path
        .file_name()
        .and_then(|name| name.to_str())
        .map(ToString::to_string);
    let mut task_variables = TaskVariables::from_iter([
        (VariableName::GitSha, commit_sha.to_string()),
        (VariableName::GitShaShort, commit_sha.display_short()),
        (
            VariableName::GitRepositoryPath,
            repository_path.to_string_lossy().into_owned(),
        ),
    ]);

    if let Some(repository_name) = repository_name {
        task_variables.insert(VariableName::GitRepositoryName, repository_name);
    }
    if let Some(ref_name) = ref_name {
        task_variables.insert(VariableName::GitRef, ref_name.to_string());
    }

    Some(TaskContext {
        cwd: Some(repository_path),
        task_variables,
        ..TaskContext::default()
    })
}

pub(crate) fn git_context_menu_tasks(
    task_context: Option<TaskContext>,
    workspace: &WeakEntity<Workspace>,
    cx: &App,
) -> Vec<(project::TaskSourceKind, task::ResolvedTask)> {
    let Some(task_context) = task_context else {
        return Vec::new();
    };
    let Some(workspace) = workspace.upgrade() else {
        return Vec::new();
    };
    let project = workspace.read(cx).project().clone();
    let task_inventory = project.read_with(cx, |project, cx| {
        project.task_store().read(cx).task_inventory().cloned()
    });
    let Some(task_inventory) = task_inventory else {
        return Vec::new();
    };

    task_inventory
        .read(cx)
        .resolve_global_tasks_with_tag(GIT_COMMAND_TASK_TAG, &task_context)
}
