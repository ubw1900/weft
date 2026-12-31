use std::sync::Arc;

use agent::{AnyAgentTool as _, ContextServerRegistry};
use anyhow::{Context as _, Result};
use context_server::ContextServerId;
use fs::Fs;
use futures::channel::oneshot;
use gpui::{
    ClipboardItem, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, ReadGlobal as _,
    Subscription,
};
use project::context_server_store::{
    ContextServerStatus, ContextServerStore, ServerStatusChangedEvent,
    registry::ContextServerDescriptorRegistry,
};
use project::{
    Project, project_settings::ProjectSettings, trusted_worktrees::TrustedWorktrees,
    worktree_store::WorktreeStoreEvent,
};
use settings::{
    ContextServerSettingsContent, Settings, SettingsContent, SettingsFile, SettingsStore, WorktreeId,
};
use ui::{Divider, IconButtonShape, Indicator, Switch, ToggleState, Tooltip, prelude::*};
use util::{ResultExt as _, rel_path::RelPath};

/// The project's MCP servers, shown above the message editor like the context usage panel.
/// A running server can be opened to browse its tools and their descriptions.
pub(crate) struct McpServersPanel {
    project: Entity<Project>,
    store: Entity<ContextServerStore>,
    registry: Entity<ContextServerRegistry>,
    fs: Arc<dyn Fs>,
    /// The server whose tools are shown; `None` shows the server list.
    viewing_server: Option<ContextServerId>,
    /// The tool whose full description is shown on the tools page.
    expanded_tool: Option<SharedString>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum MenuScope {
    Global,
    Project(WorktreeId),
    ChooseProject(Vec<WorktreeId>),
    Restricted(Vec<WorktreeId>),
}

fn root_settings(id: WorktreeId, cx: &App) -> Option<&SettingsContent> {
    SettingsStore::global(cx)
        .get_content_for_file(SettingsFile::Project((id, RelPath::empty().into_arc())))
}

impl MenuScope {
    fn for_project(project: &Project, cx: &App) -> Self {
        let store = project.worktree_store();
        // Restricted settings are held back from SettingsStore, so absence there cannot imply global scope.
        if let Some(trusted) = TrustedWorktrees::try_get_global(cx) {
            let mut restricted: Vec<_> = trusted
                .read(cx)
                .restricted_worktrees(&store, cx)
                .into_iter()
                .map(|(id, _)| id)
                .collect();
            if !restricted.is_empty() {
                restricted.sort_unstable();
                return Self::Restricted(restricted);
            }
        }
        Self::for_roots(project.visible_worktrees(cx).map(|tree| tree.read(cx).id()), cx)
    }

    fn for_roots(roots: impl Iterator<Item = WorktreeId>, cx: &App) -> Self {
        let roots: Vec<_> = roots
            .filter(|id| {
                root_settings(*id, cx).is_some_and(|raw| !raw.project.context_servers.is_empty())
            })
            .collect();
        match roots.as_slice() {
            [] => Self::Global,
            [id] => Self::Project(*id),
            _ => Self::ChooseProject(roots),
        }
    }

    fn apply_toggle(
        &self,
        current_scope: &Self,
        settings: &mut SettingsContent,
        server_id: ContextServerId,
        enabled: bool,
    ) -> Result<()> {
        anyhow::ensure!(
            self == current_scope && matches!(self, Self::Global | Self::Project(_)),
            "MCP 配置范围已更改，请重新确认开关的范围。"
        );
        anyhow::ensure!(
            !matches!(self, Self::Project(_)) || !settings.project.context_servers.is_empty(),
            "项目 MCP 配置已移除，请重新确认开关的范围。"
        );
        settings.project.context_servers.entry(server_id.0)
            .or_insert_with(|| ContextServerSettingsContent::enabled_only(enabled))
            .set_enabled(enabled);
        Ok(())
    }
}

type SettingsWrite = Box<dyn FnOnce(&mut SettingsContent, &App) -> Result<()>>;
type WriteCompletion = oneshot::Receiver<Result<()>>;

// settings_ui owns the serialized project settings writer and already depends on agent_ui.
pub struct McpProjectSettingsWriter(
    pub fn(&Entity<Project>, WorktreeId, SettingsWrite, &App) -> Result<WriteCompletion>,
);

impl gpui::Global for McpProjectSettingsWriter {}

struct ToolInfo {
    name: SharedString,
    description: SharedString,
}

impl McpServersPanel {
    pub(crate) fn new(
        project: Entity<Project>,
        registry: Entity<ContextServerRegistry>,
        fs: Arc<dyn Fs>,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = project.read(cx).context_server_store();
        let mut subscriptions = vec![
            cx.subscribe(&project.read(cx).worktree_store(), |_, _, event, cx| {
                if matches!(event, WorktreeStoreEvent::WorktreeAdded(_) | WorktreeStoreEvent::WorktreeRemoved(..)) {
                    cx.notify();
                }
            }),
            cx.subscribe(&store, |_, _, _: &ServerStatusChangedEvent, cx| cx.notify()),
            cx.observe(&registry, |_, _, cx| cx.notify()),
            cx.observe_global::<SettingsStore>(|_, cx| cx.notify()),
        ];
        if let Some(trusted) = TrustedWorktrees::try_get_global(cx) {
            subscriptions.push(cx.subscribe(&trusted, |_, _, _, cx| cx.notify()));
        }
        Self {
            project,
            store,
            registry,
            fs,
            viewing_server: None,
            expanded_tool: None,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
        }
    }

    /// The tools of a running server, sorted by name; `None` when the server has none loaded.
    fn tools_for_server(&self, server_id: &ContextServerId, cx: &App) -> Option<Vec<ToolInfo>> {
        let is_running = matches!(
            self.store.read(cx).status_for_server(server_id),
            Some(ContextServerStatus::Running)
        );
        if !is_running {
            return None;
        }
        let (_, tools) = self
            .registry
            .read(cx)
            .servers()
            .find(|(id, _)| *id == server_id)?;
        if tools.is_empty() {
            return None;
        }
        Some(
            tools
                .iter()
                .map(|(name, tool)| ToolInfo {
                    name: name.clone(),
                    description: tool.description(),
                })
                .collect(),
        )
    }

    fn open_server(&mut self, server_id: ContextServerId, cx: &mut Context<Self>) {
        self.viewing_server = Some(server_id);
        self.expanded_tool = None;
        cx.notify();
    }

    fn back_to_servers(&mut self, cx: &mut Context<Self>) {
        self.viewing_server = None;
        self.expanded_tool = None;
        cx.notify();
    }

    fn toggle_tool(&mut self, name: SharedString, cx: &mut Context<Self>) {
        self.expanded_tool = if self.expanded_tool.as_ref() == Some(&name) {
            None
        } else {
            Some(name)
        };
        cx.notify();
    }

    fn status_dot_color(status: &ContextServerStatus) -> Color {
        match status {
            ContextServerStatus::Running => Color::Success,
            ContextServerStatus::Starting
            | ContextServerStatus::Authenticating
            | ContextServerStatus::AuthRequired
            | ContextServerStatus::ClientSecretRequired { .. } => Color::Warning,
            ContextServerStatus::Error(_) => Color::Error,
            ContextServerStatus::Stopped => Color::Disabled,
        }
    }

    fn close_button(cx: &mut Context<Self>) -> impl IntoElement {
        IconButton::new("close-mcp-servers-panel", IconName::Close)
            .icon_size(IconSize::XSmall)
            .icon_color(Color::Muted)
            .tooltip(Tooltip::text("关闭"))
            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent)))
    }

    /// Keeps a click on a control inside a clickable row from also opening the row.
    fn row_control(id: SharedString, control: impl IntoElement) -> impl IntoElement {
        div()
            .id(id)
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(control)
    }

    fn save_toggle(
        &self,
        scope: &MenuScope,
        server_id: &ContextServerId,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let project = self.project.downgrade();
        let expected_scope = scope.clone();
        let server_id = server_id.clone();
        let update = move |settings: &mut SettingsContent, cx: &App| {
            let project = project.upgrade().context("目标项目已关闭")?;
            let current_scope = MenuScope::for_project(project.read(cx), cx);
            expected_scope.apply_toggle(&current_scope, settings, server_id, enabled)
        };
        let completion = match scope {
            MenuScope::Global => Ok(SettingsStore::global(cx)
                .try_update_settings_file_with_completion(self.fs.clone(), update)),
            MenuScope::Project(id) => cx
                .try_global::<McpProjectSettingsWriter>()
                .context("项目设置写入器不可用")
                .and_then(|writer| (writer.0)(&self.project, *id, Box::new(update), cx)),
            _ => return,
        };
        window
            .spawn(cx, async move |cx| {
                let result = async { completion?.await.context("未收到设置保存结果")? }.await;
                if let Err(error) = result {
                    cx.prompt(
                        gpui::PromptLevel::Critical,
                        "无法保存 MCP 服务器设置",
                        Some(&format!("{error:#}")),
                        &["确定"],
                    )
                    .await
                    .log_err();
                }
            })
            .detach();
    }

    fn render_server(
        &self,
        server_id: &ContextServerId,
        scope: &MenuScope,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let hover_bg = cx.theme().colors().ghost_element_hover;
        let store = self.store.read(cx);
        let status = store
            .status_for_server(server_id)
            .unwrap_or(ContextServerStatus::Stopped);
        let is_enabled = store.is_server_enabled(server_id, cx);
        let is_transitioning = matches!(
            status,
            ContextServerStatus::Starting | ContextServerStatus::Authenticating
        );
        let tool_count = self
            .tools_for_server(server_id, cx)
            .map_or(0, |tools| tools.len());
        let can_open = is_enabled && tool_count > 0;

        let detail: SharedString = match &status {
            _ if !is_enabled => "已禁用".into(),
            ContextServerStatus::Running => format!("{tool_count} 个工具").into(),
            ContextServerStatus::Starting => "启动中…".into(),
            ContextServerStatus::Authenticating => "正在认证…".into(),
            ContextServerStatus::Error(error) => error.to_string().into(),
            ContextServerStatus::AuthRequired => "需要认证".into(),
            ContextServerStatus::ClientSecretRequired { .. } => "需要客户端密钥".into(),
            ContextServerStatus::Stopped => "已停止".into(),
        };
        let error_tooltip = (is_enabled && matches!(status, ContextServerStatus::Error(_)))
            .then(|| detail.clone());

        let id_label = server_id.0.to_string();
        let authenticate_button = matches!(status, ContextServerStatus::AuthRequired).then(|| {
            let store = self.store.clone();
            let server_id = server_id.clone();
            Button::new(format!("mcp-authenticate-{id_label}"), "认证")
                .style(ButtonStyle::Outlined)
                .label_size(LabelSize::Small)
                .on_click(move |_, _, cx| {
                    store.update(cx, |store, cx| {
                        store.authenticate_server(&server_id, cx).log_err();
                    });
                })
        });

        let detail = if let MenuScope::Project(id) = scope {
            let source = if !root_settings(*id, cx)
                .is_some_and(|raw| raw.project.context_servers.contains_key(&server_id.0))
            {
                "继承自全局"
            } else if ProjectSettings::get_global(cx).context_servers.contains_key(&server_id.0)
                || ContextServerDescriptorRegistry::default_global(cx)
                    .read(cx)
                    .context_server_descriptor(&server_id.0)
                    .is_some()
            {
                "项目覆盖"
            } else {
                "项目配置"
            };
            format!("{detail} · {source}").into()
        } else {
            detail
        };
        let toggle_label = match scope {
            MenuScope::Global => "在全局设置中启用或禁用 MCP 服务器",
            _ => "在项目设置中启用或禁用 MCP 服务器",
        };
        let settings_control = Switch::new(
            SharedString::from(format!("mcp-toggle-{id_label}")),
            if is_enabled {
                ToggleState::Selected
            } else {
                ToggleState::Unselected
            },
        )
        .disabled(is_transitioning || !matches!(scope, MenuScope::Global | MenuScope::Project(_)))
        .aria_label(toggle_label)
        .on_click({
            let scope = scope.clone();
            let server_id = server_id.clone();
            cx.listener(move |this, state: &ToggleState, window, cx| {
                this.save_toggle(
                    &scope, &server_id, matches!(state, ToggleState::Selected), window, cx,
                );
            })
        });

        // The chevron slot is always reserved so the switches line up across rows.
        let chevron = can_open.then(|| {
            let server_id = server_id.clone();
            IconButton::new(
                SharedString::from(format!("mcp-open-tools-{id_label}")),
                IconName::ChevronRight,
            )
            .shape(IconButtonShape::Square)
            .size(ButtonSize::Medium)
            .icon_size(IconSize::Small)
            .icon_color(Color::Muted)
            .tooltip(Tooltip::text("查看工具"))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_server(server_id.clone(), cx);
            }))
        });

        h_flex()
            .id(SharedString::from(format!("mcp-server-row-{id_label}")))
            .w_full()
            .min_w_0()
            .gap_2()
            .pl_1()
            .py_0p5()
            .rounded_md()
            .child(Indicator::dot().color(Self::status_dot_color(&status)))
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .child(
                        Label::new(server_id.0.clone())
                            .size(LabelSize::Custom(rems(1.)))
                            .truncate(),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("mcp-detail-{id_label}")))
                            .min_w_0()
                            .child(
                                Label::new(detail)
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .truncate(),
                            )
                            .when_some(error_tooltip, |this, error| {
                                this.tooltip(Tooltip::text(error))
                            }),
                    ),
            )
            .children(authenticate_button.map(|button| {
                Self::row_control(format!("mcp-authenticate-slot-{id_label}").into(), button)
            }))
            .child(Self::row_control(
                format!("mcp-toggle-slot-{id_label}").into(),
                settings_control,
            ))
            .child(
                h_flex()
                    .flex_none()
                    .w(ButtonSize::Medium.rems())
                    .justify_center()
                    .children(chevron),
            )
            .when(can_open, |this| {
                let server_id = server_id.clone();
                this.cursor_pointer()
                    .hover(move |style| style.bg(hover_bg))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_server(server_id.clone(), cx);
                    }))
            })
            .into_any_element()
    }

    fn render_server_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let scope = MenuScope::for_project(self.project.read(cx), cx);
        let server_ids = self.store.read(cx).server_ids().to_vec();

        let list = if server_ids.is_empty() {
            div()
                .px_1()
                .child(
                    Label::new("尚未配置 MCP 服务器")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element()
        } else {
            v_flex()
                .id("mcp-servers-panel-list")
                .max_h(rems(18.))
                .overflow_y_scroll()
                .children(
                    server_ids
                        .iter()
                        .map(|server_id| self.render_server(server_id, &scope, cx))
                        .collect::<Vec<_>>(),
                )
                .into_any_element()
        };

        let header = h_flex()
            .w_full()
            .px_1()
            .gap_1()
            .child(Label::new(match &scope {
                MenuScope::Global => "MCP 服务器 · 全局",
                _ => "MCP 服务器 · 当前项目",
            }).size(LabelSize::Custom(rems(1.))))
            .child(div().flex_1())
            .child(Self::close_button(cx));

        let manage_button = |id: Option<WorktreeId>, label: SharedString| {
            Button::new(format!("manage-mcp-servers-{id:?}"), label)
                .full_width()
                .start_icon(
                    Icon::new(IconName::Settings)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .on_click(move |_, window, cx| {
                    let target = id.map_or(zed_actions::OpenSettingsAtTarget::User, |id| {
                        zed_actions::OpenSettingsAtTarget::Project { worktree_id: id.into() }
                    });
                    window.dispatch_action(
                        Box::new(zed_actions::OpenSettingsAt {
                            path: "context_servers".into(),
                            target: Some(target),
                        }),
                        cx,
                    );
                })
        };
        let footer = match &scope {
            MenuScope::Global => v_flex().child(manage_button(None, "管理 MCP 服务器".into())),
            MenuScope::Project(id) => v_flex().child(manage_button(Some(*id), "管理 MCP 服务器".into())),
            MenuScope::ChooseProject(ids) | MenuScope::Restricted(ids) => {
                let message = if matches!(&scope, MenuScope::Restricted(_)) {
                    "信任项目目录后才能切换 MCP 服务器。"
                } else {
                    "多个目录配置了 MCP，请选择要管理的目录。"
                };
                v_flex()
                    .child(Label::new(message).size(LabelSize::Small))
                    .children(ids.iter().filter_map(|id| {
                        let tree = self.project.read(cx).worktree_for_id(*id, cx)?;
                        let label = tree.read(cx).abs_path().to_string_lossy().into_owned();
                        Some(manage_button(Some(*id), label.into()))
                    }))
            }
        };

        v_flex()
            .gap_1p5()
            .child(header)
            .child(list)
            .child(Divider::horizontal())
            .child(footer)
            .into_any_element()
    }

    fn render_tool(&self, tool: ToolInfo, cx: &mut Context<Self>) -> AnyElement {
        let is_expanded = self.expanded_tool.as_ref() == Some(&tool.name);
        let has_description = !tool.description.trim().is_empty();
        let expanded_bg = cx.theme().colors().element_background;
        let hover_bg = cx.theme().colors().ghost_element_hover;

        let name = Label::new(tool.name.clone())
            .buffer_font(cx)
            .size(LabelSize::Small)
            .when(!is_expanded, |label| label.truncate());

        let copy_button = (is_expanded && has_description).then(|| {
            let description = tool.description.clone();
            IconButton::new(
                SharedString::from(format!("mcp-copy-tool-{}", tool.name)),
                IconName::Copy,
            )
            .icon_size(IconSize::XSmall)
            .icon_color(Color::Muted)
            .tooltip(Tooltip::text("复制说明"))
            .on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(description.to_string()));
            })
        });

        let description = if has_description {
            Label::new(tool.description.clone())
                .size(LabelSize::Small)
                .color(Color::Muted)
                .when(!is_expanded, |label| label.line_clamp(2))
        } else {
            Label::new("无说明")
                .size(LabelSize::Small)
                .color(Color::Placeholder)
        };

        let name_for_click = tool.name.clone();
        v_flex()
            .id(SharedString::from(format!("mcp-tool-{}", tool.name)))
            .w_full()
            .min_w_0()
            .gap_0p5()
            .px_1()
            .py_1()
            .rounded_md()
            .when(is_expanded, |this| this.bg(expanded_bg))
            .when(has_description, |this| {
                this.cursor_pointer()
                    .hover(move |style| style.bg(hover_bg))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_tool(name_for_click.clone(), cx);
                    }))
            })
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .child(div().min_w_0().flex_1().child(name))
                    .children(copy_button)
                    .when(has_description, |this| {
                        this.child(
                            Icon::new(if is_expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                        )
                    }),
            )
            .child(description)
            .into_any_element()
    }

    fn render_tools_page(
        &self,
        server_id: &ContextServerId,
        tools: Vec<ToolInfo>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tool_count = tools.len();

        let header = h_flex()
            .w_full()
            .min_w_0()
            .pr_1()
            .gap_1p5()
            .child(
                IconButton::new("mcp-tools-back", IconName::ArrowLeft)
                    .icon_size(IconSize::XSmall)
                    .icon_color(Color::Muted)
                    .tooltip(Tooltip::text("返回服务器列表"))
                    .on_click(cx.listener(|this, _, _, cx| this.back_to_servers(cx))),
            )
            .child(Indicator::dot().color(Color::Success))
            .child(
                div().min_w_0().flex_shrink_1().child(
                    Label::new(server_id.0.clone())
                        .size(LabelSize::Custom(rems(1.)))
                        .truncate(),
                ),
            )
            .child(
                Label::new(format!("{tool_count} 个工具"))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(div().flex_1())
            .child(Self::close_button(cx));

        let list = v_flex()
            .id(SharedString::from(format!("mcp-tools-list-{}", server_id.0)))
            .max_h(rems(20.))
            .overflow_y_scroll()
            .gap_0p5()
            .children(
                tools
                    .into_iter()
                    .map(|tool| self.render_tool(tool, cx))
                    .collect::<Vec<_>>(),
            );

        v_flex()
            .gap_1p5()
            .child(header)
            .child(Divider::horizontal())
            .child(list)
            .into_any_element()
    }
}

impl EventEmitter<DismissEvent> for McpServersPanel {}

impl Focusable for McpServersPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for McpServersPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Leave the tools page once its server stops, errors or loses its tools.
        let tools_page = self.viewing_server.clone().and_then(|server_id| {
            let tools = self.tools_for_server(&server_id, cx)?;
            Some((server_id, tools))
        });
        if tools_page.is_none() && self.viewing_server.is_some() {
            self.viewing_server = None;
            self.expanded_tool = None;
        }

        let content = match tools_page {
            Some((server_id, tools)) => self.render_tools_page(&server_id, tools, cx),
            None => self.render_server_list(cx),
        };

        v_flex()
            .id("mcp-servers-panel")
            .key_context("McpServersPanel")
            .track_focus(&self.focus_handle)
            // Esc steps back from the tools page before closing the panel.
            .on_action(cx.listener(|this, _: &menu::Cancel, _, cx| {
                if this.viewing_server.is_some() {
                    this.back_to_servers(cx);
                } else {
                    cx.emit(DismissEvent);
                }
            }))
            .occlude()
            .elevation_2(cx)
            .border_color(cx.theme().colors().border)
            .px_1p5()
            .pt_3()
            .pb_2()
            .child(content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use settings::{LocalSettingsKind, LocalSettingsPath};

    #[gpui::test]
    fn menu_scope_uses_only_explicit_root_servers(cx: &mut App) {
        let first = WorktreeId::from_usize(1);
        let second = WorktreeId::from_usize(2);
        let configured = r#"{"context_servers":{"context7":{"enabled":true}}}"#;
        let mut store = SettingsStore::test(cx);
        store.set_user_settings(configured, cx).expect("valid user settings");
        cx.set_global(store);
        let set_root = |id, contents, cx: &mut App| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.set_local_settings(
                    id,
                    LocalSettingsPath::InWorktree(RelPath::empty().into_arc()),
                    LocalSettingsKind::Settings,
                    contents,
                    cx,
                ).expect("valid project settings");
            });
        };
        let scope = |cx: &App| MenuScope::for_roots([first, second].into_iter(), cx);
        assert_eq!(scope(cx), MenuScope::Global);
        set_root(first, Some(configured), cx);
        assert_eq!(scope(cx), MenuScope::Project(first));
        assert_eq!(MenuScope::for_roots([second].into_iter(), cx), MenuScope::Global);
        set_root(second, Some(configured), cx);
        assert_eq!(scope(cx), MenuScope::ChooseProject(vec![first, second]));
        set_root(first, None, cx);
        assert_eq!(scope(cx), MenuScope::Project(second));
        set_root(second, Some(r#"{"context_servers":{}}"#), cx);
        assert_eq!(scope(cx), MenuScope::Global);
    }

    #[gpui::test]
    fn project_toggle_preserves_inheritance_and_rejects_scope_changes(cx: &mut App) {
        let store = SettingsStore::test(cx);
        let scope = MenuScope::Project(WorktreeId::from_usize(1));
        let original = r#"{"context_servers":{"context7":{"enabled":true,"url":"https://example.test"}}}"#;
        let toggle = |expected: &MenuScope, actual: &MenuScope, text: &str, id: &str| {
            store.try_new_text_for_update(text.to_owned(), |settings| {
                expected.apply_toggle(actual, settings, ContextServerId(id.into()), false)
            })
        };
        let text = toggle(&scope, &scope, original, "fast-context").expect("project override");
        let text = toggle(&scope, &scope, &text, "context7").expect("existing project server");
        let saved: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(saved, serde_json::json!({"context_servers": {
            "context7": {"enabled": false, "url": "https://example.test"},
            "fast-context": {"enabled": false}
        }}));
        assert!(toggle(&scope, &MenuScope::Global, original, "fast-context").is_err());
        assert!(toggle(&MenuScope::Global, &scope, original, "fast-context").is_err());
        assert!(toggle(&scope, &scope, "{}", "fast-context").is_err());
    }
}
