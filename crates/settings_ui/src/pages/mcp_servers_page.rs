use std::sync::Arc;

use anyhow::{Context as _, Result};
use context_server::ContextServerId;
use editor::{Editor, EditorMode, MinimapVisibility, SizingBehavior};
use extension_host::ExtensionStore;
use futures::channel::oneshot;
use gpui::{
    Action as _, Entity, Focusable as _, PromptLevel, ReadGlobal as _, ScrollHandle, WeakEntity,
    prelude::*,
};
use project::context_server_store::{
    ContextServerConfiguration, ContextServerStatus, ContextServerStore,
    registry::ContextServerDescriptorRegistry,
};
use project::project_settings::{ContextServerSettings, ProjectSettings};
use serde_json::{Map, Value, json};
use settings::{
    ContextServerSettingsContent, Settings, SettingsContent, SettingsLocation, SettingsStore,
};
use ui::{
    AiSettingItem, AiSettingItemSource, AiSettingItemStatus, ContextMenu, Divider, PopoverMenu,
    Switch, ToggleState, Tooltip, prelude::*,
};
use util::ResultExt as _;

use zed_actions::ExtensionCategoryFilter;

use crate::{
    PROJECT, SettingField, SettingItem, SettingsPageItem, SettingsUiFile, SettingsWindow,
    SubPageLink, SubPageType, USER,
};

pub(crate) fn render_mcp_servers_page(
    settings_window: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let file = &settings_window.current_file;
    let project = project_for_scope(settings_window, file, cx);
    let restricted = project_mcp_is_restricted(file, project.as_ref(), cx);
    let context_server_store = project.map(|project| project.read(cx).context_server_store());
    let registry = ContextServerDescriptorRegistry::default_global(cx);
    let server_ids = scoped_server_ids(file, &registry, cx);
    let server_list = if server_ids.is_empty() {
        render_empty_state(cx)
    } else {
        v_flex()
            .w_full()
            .gap_1()
            .children(itertools::intersperse_with(
                server_ids.iter().map(|server_id| {
                    render_context_server(
                        server_id,
                        file,
                        &registry,
                        context_server_store.as_ref(),
                        restricted,
                        cx,
                    )
                    .into_any_element()
                }),
                || Divider::horizontal_dashed().into_any_element(),
            ))
            .into_any_element()
    };

    let timeout_setting = render_context_server_timeout(settings_window, window, cx);

    v_flex()
        .id("mcp-servers-page")
        .track_scroll(scroll_handle)
        .size_full()
        .pt_2p5()
        .pb_16()
        .overflow_y_scroll()
        .child(
            v_flex()
                .w_full()
                .px_8()
                .gap_2()
                .child(
                    v_flex().child(Label::new("已配置的服务器")).child(
                        Label::new("管理直接连接或通过扩展连接的服务器。")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                )
                .when(restricted, |this| {
                    this.child(
                        Label::new("信任此项目目录后，才能管理该项目的 MCP 服务器。")
                            .color(Color::Warning)
                            .size(LabelSize::Small),
                    )
                })
                .child(server_list)
                .child(Divider::horizontal()),
        )
        .child(timeout_setting)
        .into_any_element()
}

fn render_context_server_timeout(
    settings_window: &SettingsWindow,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let item = SettingsPageItem::SettingItem(SettingItem {
        title: "MCP 服务器超时",
        description: "MCP 服务器工具调用的默认超时时间(秒)。",
        field: Box::new(SettingField {
            json_path: Some("context_server_timeout"),
            pick: |settings_content| settings_content.project.context_server_timeout.as_ref(),
            write: |settings_content, value, _| {
                settings_content.project.context_server_timeout = value;
            },
        }),
        metadata: None,
        files: USER | PROJECT,
    });

    item.render(settings_window, 0, false, false, window, cx)
}

fn project_for_scope(
    settings_window: &SettingsWindow,
    file: &SettingsUiFile,
    cx: &App,
) -> Option<Entity<project::Project>> {
    match file {
        SettingsUiFile::Project(_, target) => target.project.upgrade(),
        _ => settings_window.active_project(cx),
    }
}

fn project_mcp_is_restricted(
    file: &SettingsUiFile,
    project: Option<&Entity<project::Project>>,
    cx: &App,
) -> bool {
    let Some(worktree_id) = file.worktree_id() else {
        return false;
    };
    let Some(project) = project else {
        return true;
    };
    project::trusted_worktrees::TrustedWorktrees::try_get_global(cx).is_some_and(|trusted| {
        trusted
            .read(cx)
            .restricted_worktrees(&project.read(cx).worktree_store(), cx)
            .iter()
            .any(|(restricted_id, _)| *restricted_id == worktree_id)
    })
}

fn settings_for_scope<'a>(file: &SettingsUiFile, cx: &'a App) -> &'a ProjectSettings {
    let location = match file {
        SettingsUiFile::Project((worktree_id, path), _) => Some(SettingsLocation {
            worktree_id: *worktree_id,
            path: path.as_ref(),
        }),
        _ => None,
    };
    ProjectSettings::get(location, cx)
}

fn raw_server_settings<'a>(
    file: &SettingsUiFile,
    id: &ContextServerId,
    cx: &'a App,
) -> Option<&'a ContextServerSettingsContent> {
    SettingsStore::global(cx)
        .get_content_for_file(file.to_settings())?
        .project
        .context_servers
        .get(&id.0)
}

fn project_inherits_server_config(file: &SettingsUiFile, id: &ContextServerId, cx: &App) -> bool {
    file.worktree_id().is_some()
        && raw_server_settings(file, id, cx)
            .is_none_or(|entry| matches!(entry, ContextServerSettingsContent::EnabledOnly(_)))
}

fn scoped_server_ids(
    file: &SettingsUiFile,
    registry: &Entity<ContextServerDescriptorRegistry>,
    cx: &App,
) -> Vec<ContextServerId> {
    let mut ids: Vec<_> = settings_for_scope(file, cx)
        .context_servers
        .keys()
        .cloned()
        .chain(
            registry
                .read(cx)
                .context_server_descriptors()
                .into_iter()
                .map(|(id, _)| id),
        )
        .map(ContextServerId)
        .collect();
    ids.sort_unstable_by(|left, right| {
        (left.0.starts_with("mcp-server-"), &left.0)
            .cmp(&(right.0.starts_with("mcp-server-"), &right.0))
    });
    ids.dedup();
    ids
}

fn render_empty_state(cx: &App) -> AnyElement {
    h_flex()
        .p_4()
        .justify_center()
        .border_1()
        .border_dashed()
        .border_color(cx.theme().colors().border.opacity(0.6))
        .rounded_sm()
        .child(
            Label::new("尚未添加 MCP 服务器。点击「添加服务器」开始。")
                .color(Color::Muted)
                .size(LabelSize::Small),
        )
        .into_any_element()
}

fn render_context_server(
    context_server_id: &ContextServerId,
    file: &SettingsUiFile,
    registry: &Entity<ContextServerDescriptorRegistry>,
    store: Option<&Entity<ContextServerStore>>,
    restricted: bool,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let server_settings = settings_for_scope(file, cx)
        .context_servers
        .get(&context_server_id.0);
    let project_entry = file
        .worktree_id()
        .and_then(|_| raw_server_settings(file, context_server_id, cx));
    let worktree_id = project_entry.and_then(|_| file.worktree_id());
    let store = store.filter(|store| {
        store
            .read(cx)
            .runtime_matches_settings(context_server_id, worktree_id, server_settings)
    });
    let server_status = store
        .and_then(|store| store.read(cx).status_for_server(context_server_id))
        .unwrap_or(ContextServerStatus::Stopped);
    let server_configuration =
        store.and_then(|store| store.read(cx).configuration_for_server(context_server_id));
    let is_enabled = server_settings.is_none_or(ContextServerSettings::enabled);
    let is_transitioning = matches!(
        server_status,
        ContextServerStatus::Starting | ContextServerStatus::Authenticating
    );
    let item_id = SharedString::from(context_server_id.0.to_string());
    let provided_by_extension = server_settings
        .is_none_or(|settings| matches!(settings, ContextServerSettings::Extension { .. }));
    let (display_name, source) = if provided_by_extension {
        (
            resolve_extension_display_name(context_server_id, cx)
                .unwrap_or_else(|| item_id.clone()),
            AiSettingItemSource::Extension,
        )
    } else {
        (item_id.clone(), AiSettingItemSource::Custom)
    };

    let project_scope = file.worktree_id().is_some();
    let has_global_server = project_scope
        && (ProjectSettings::get_global(cx)
            .context_servers
            .contains_key(&context_server_id.0)
            || registry
                .read(cx)
                .context_server_descriptor(&context_server_id.0)
                .is_some());
    let scope_label = project_scope.then_some(match (project_entry.is_some(), has_global_server) {
        (false, _) => "继承自全局",
        (true, true) => "项目覆盖",
        (true, false) => "项目配置",
    });
    let should_show_logout = server_configuration.as_ref().is_some_and(|config| {
        matches!(config.as_ref(), ContextServerConfiguration::Http { .. })
            && !config.has_static_auth_header()
    });
    let details = match settings_validation_error(server_settings) {
        Some(error) => Some(render_form_error(error).into_any_element()),
        None => store.and_then(|store| {
            render_status_details(&server_status, context_server_id, store, should_show_logout)
        }),
    };
    let configure_button = (!provided_by_extension).then(|| {
        render_configure_button(
            context_server_id,
            cx.entity().downgrade(),
            file.clone(),
            project_inherits_server_config(file, context_server_id, cx),
            restricted,
        )
    });
    let remove_button = (!project_scope || project_entry.is_some()).then(|| {
        render_remove_button(
            context_server_id,
            file.clone(),
            !project_scope && provided_by_extension,
            has_global_server,
            restricted,
        )
    });

    AiSettingItem::new(
        item_id,
        display_name,
        map_server_status(&server_status),
        source,
    )
    .when_some(configure_button, |this, button| this.action(button))
    .when_some(remove_button, |this, button| this.action(button))
    .action(render_toggle_switch(
        context_server_id,
        file.clone(),
        is_enabled,
        restricted || is_transitioning,
    ))
    .when_some(scope_label, |this, label| this.detail_label(label))
    .when_some(details, |this, details| this.details(details))
}

fn map_server_status(status: &ContextServerStatus) -> AiSettingItemStatus {
    match status {
        ContextServerStatus::Starting => AiSettingItemStatus::Starting,
        ContextServerStatus::Running => AiSettingItemStatus::Running,
        ContextServerStatus::Stopped => AiSettingItemStatus::Stopped,
        ContextServerStatus::Error(_) => AiSettingItemStatus::Error,
        ContextServerStatus::AuthRequired => AiSettingItemStatus::AuthRequired,
        ContextServerStatus::ClientSecretRequired { .. } => {
            AiSettingItemStatus::ClientSecretRequired
        }
        ContextServerStatus::Authenticating => AiSettingItemStatus::Authenticating,
    }
}

fn resolve_extension_display_name(id: &ContextServerId, cx: &App) -> Option<SharedString> {
    ExtensionStore::try_global(cx)?
        .read(cx)
        .installed_extensions()
        .iter()
        .find(|(_, entry)| entry.manifest.context_servers.contains_key(&id.0))
        .map(|(_, entry)| {
            let name = entry.manifest.name.as_str();
            let stripped = name
                .strip_suffix(" MCP Server")
                .or_else(|| name.strip_suffix(" MCP"))
                .or_else(|| name.strip_suffix(" Context Server"))
                .unwrap_or(name);
            SharedString::from(stripped.to_string())
        })
}

fn render_configure_button(
    context_server_id: &ContextServerId,
    settings_window: WeakEntity<SettingsWindow>,
    file: SettingsUiFile,
    is_inherited: bool,
    restricted: bool,
) -> impl IntoElement {
    let context_server_id = context_server_id.clone();

    IconButton::new(
        format!("mcp-configure-btn-{}", context_server_id.0),
        IconName::Settings,
    )
    .icon_size(IconSize::Small)
    .tab_index(0isize)
    .disabled(restricted)
    .tooltip(Tooltip::text(if is_inherited {
        "在项目中覆盖"
    } else {
        "配置 MCP 服务器"
    }))
    .on_click(move |_event, window, cx| {
        settings_window
            .update(cx, |this, cx| {
                if this.current_file != file
                    || !this.files.iter().any(|(available, _)| available == &file)
                {
                    return;
                }
                let Some(settings) = settings_for_scope(&file, cx)
                    .context_servers
                    .get(&context_server_id.0)
                    .cloned()
                else {
                    return;
                };
                let transport = match settings {
                    ContextServerSettings::Http { .. } => McpTransport::Http,
                    ContextServerSettings::Stdio { .. } => McpTransport::Stdio,
                    ContextServerSettings::Extension { .. } => return,
                };
                let existing = ExistingServer {
                    id: context_server_id.clone(),
                    settings,
                    is_inherited: project_inherits_server_config(&file, &context_server_id, cx),
                };
                open_mcp_server_form(this, transport, Some(existing), window, cx);
            })
            .log_err();
    })
}

fn render_remove_button(
    context_server_id: &ContextServerId,
    file: SettingsUiFile,
    uninstall_extension: bool,
    restore_inheritance: bool,
    restricted: bool,
) -> impl IntoElement {
    let context_server_id = context_server_id.clone();
    let tooltip = if restore_inheritance {
        "恢复继承全局设置"
    } else if uninstall_extension {
        "卸载 MCP 服务器"
    } else {
        "删除 MCP 服务器"
    };

    IconButton::new(
        format!("mcp-uninstall-btn-{}", context_server_id.0),
        IconName::Trash,
    )
    .icon_size(IconSize::Small)
    .tab_index(0isize)
    .disabled(restricted)
    .tooltip(Tooltip::text(tooltip))
    .on_click(move |_event, window, cx| {
        let id = context_server_id.clone();
        save_list_change(
            file.clone(),
            uninstall_extension.then(|| id.clone()),
            window,
            cx,
            move |settings, _| {
                settings.project.context_servers.remove(&id.0);
            },
        );
    })
}

fn render_toggle_switch(
    context_server_id: &ContextServerId,
    file: SettingsUiFile,
    is_enabled: bool,
    disabled: bool,
) -> impl IntoElement {
    let context_server_id = context_server_id.clone();

    Switch::new(
        SharedString::from(format!("mcp-toggle-{}", context_server_id.0)),
        if is_enabled {
            ToggleState::Selected
        } else {
            ToggleState::Unselected
        },
    )
    .disabled(disabled)
    .tab_index(0isize)
    .on_click(move |state, window, cx| {
        let enabled = matches!(state, ToggleState::Selected);
        let id = context_server_id.clone();
        save_list_change(file.clone(), None, window, cx, move |settings, _| {
            settings
                .project
                .context_servers
                .entry(id.0)
                .or_insert_with(|| ContextServerSettingsContent::enabled_only(enabled))
                .set_enabled(enabled);
        });
    })
}

fn render_status_details(
    server_status: &ContextServerStatus,
    context_server_id: &ContextServerId,
    store: &Entity<ContextServerStore>,
    should_show_logout: bool,
) -> Option<AnyElement> {
    let feedback_base = || h_flex().py_1().min_w_0().w_full().gap_1().justify_between();

    match server_status {
        ContextServerStatus::Error(error) => {
            let store = store.clone();
            let context_server_id = context_server_id.clone();
            Some(
                feedback_base()
                    .child(
                        h_flex()
                            .min_w_0()
                            .w_full()
                            .gap_2()
                            .child(
                                Icon::new(IconName::XCircle)
                                    .size(IconSize::XSmall)
                                    .color(Color::Error),
                            )
                            .child(
                                div().min_w_0().flex_1().child(
                                    Label::new(error.to_string())
                                        .color(Color::Muted)
                                        .size(LabelSize::Small),
                                ),
                            ),
                    )
                    .when(should_show_logout, |this| {
                        this.child(
                            Button::new("error-logout", "注销")
                                .style(ButtonStyle::Outlined)
                                .label_size(LabelSize::Small)
                                .on_click({
                                    let store = store.clone();
                                    let context_server_id = context_server_id.clone();
                                    move |_event, _window, cx| {
                                        store.update(cx, |s, cx| {
                                            s.logout_server(&context_server_id, cx).log_err();
                                        });
                                    }
                                }),
                        )
                    })
                    .into_any_element(),
            )
        }
        ContextServerStatus::AuthRequired => {
            let store = store.clone();
            let context_server_id = context_server_id.clone();
            Some(
                feedback_base()
                    .child(
                        h_flex()
                            .min_w_0()
                            .w_full()
                            .gap_2()
                            .child(
                                Icon::new(IconName::Info)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .child(
                                Label::new("认证以连接此服务器")
                                    .color(Color::Muted)
                                    .size(LabelSize::Small),
                            ),
                    )
                    .child(
                        Button::new("authenticate-server", "认证")
                            .style(ButtonStyle::Outlined)
                            .label_size(LabelSize::Small)
                            .on_click({
                                move |_event, _window, cx| {
                                    store.update(cx, |s, cx| {
                                        s.authenticate_server(&context_server_id, cx).log_err();
                                    });
                                }
                            }),
                    )
                    .into_any_element(),
            )
        }
        ContextServerStatus::ClientSecretRequired { .. } => Some(
            feedback_base()
                .child(
                    h_flex()
                        .min_w_0()
                        .w_full()
                        .gap_2()
                        .child(
                            Icon::new(IconName::Info)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        )
                        .child(
                            Label::new("连接此服务器需要客户端密钥")
                                .color(Color::Muted)
                                .size(LabelSize::Small),
                        ),
                )
                .into_any_element(),
        ),
        ContextServerStatus::Authenticating => Some(
            h_flex()
                .mt_1()
                .min_w_0()
                .w_full()
                .gap_2()
                .child(div().size_3().flex_shrink_0())
                .child(
                    Label::new("正在认证…")
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                )
                .into_any_element(),
        ),
        ContextServerStatus::Running if should_show_logout => {
            let store = store.clone();
            let context_server_id = context_server_id.clone();
            Some(
                h_flex()
                    .py_1()
                    .w_full()
                    .justify_end()
                    .child(
                        Button::new("running-logout", "注销")
                            .style(ButtonStyle::Outlined)
                            .label_size(LabelSize::Small)
                            .on_click(move |_event, _window, cx| {
                                store.update(cx, |s, cx| {
                                    s.logout_server(&context_server_id, cx).log_err();
                                });
                            }),
                    )
                    .into_any_element(),
            )
        }
        _ => None,
    }
}

pub(crate) fn render_add_server_popover(
    settings_window: &SettingsWindow,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let original_window = settings_window.original_window;
    let file = &settings_window.current_file;
    let global_scope = matches!(file, SettingsUiFile::User);
    let restricted = project_mcp_is_restricted(
        file,
        project_for_scope(settings_window, file, cx).as_ref(),
        cx,
    );
    // Stable handle so the button keeps focus state across renders and can show a
    // focus ring even when the page is opened (and the button auto-focused) via a
    // mouse click, where `focus_visible` styling is suppressed.
    let focus_handle = settings_window
        .mcp_add_server_focus_handle
        .clone()
        .tab_index(0)
        .tab_stop(true);
    let is_focused = focus_handle.is_focused(window);
    let border_color = if is_focused {
        cx.theme().colors().border_focused
    } else {
        gpui::transparent_black()
    };
    let settings_window = cx.entity().downgrade();

    let popover = PopoverMenu::new("add-mcp-server-popover")
        .trigger(
            Button::new("add-mcp-server", "添加服务器")
                .style(ButtonStyle::Outlined)
                .disabled(restricted)
                .track_focus(&focus_handle)
                .start_icon(
                    Icon::new(IconName::Plus)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .label_size(LabelSize::Small),
        )
        .anchor(gpui::Anchor::TopRight)
        .menu({
            move |window, cx| {
                let settings_window = settings_window.clone();
                Some(ContextMenu::build(window, cx, move |menu, _window, _cx| {
                    let menu = menu
                        .entry("添加本地服务器", None, {
                            let settings_window = settings_window.clone();
                            move |window, cx| {
                                settings_window
                                    .update(cx, |this, cx| {
                                        open_mcp_server_form(
                                            this,
                                            McpTransport::Stdio,
                                            None,
                                            window,
                                            cx,
                                        );
                                    })
                                    .log_err();
                            }
                        })
                        .entry("添加远程服务器", None, {
                            let settings_window = settings_window.clone();
                            move |window, cx| {
                                settings_window
                                    .update(cx, |this, cx| {
                                        open_mcp_server_form(
                                            this,
                                            McpTransport::Http,
                                            None,
                                            window,
                                            cx,
                                        );
                                    })
                                    .log_err();
                            }
                        });
                    if !global_scope {
                        return menu;
                    }
                    menu.separator().entry("从扩展安装", None, {
                        move |_window, cx| {
                            if let Some(original_window) = original_window.as_ref() {
                                cx.activate(true);
                                original_window
                                    .update(cx, |_, window, cx| {
                                        window.activate_window();
                                        window.dispatch_action(
                                            zed_actions::Extensions {
                                                category_filter: Some(
                                                    ExtensionCategoryFilter::ContextServers,
                                                ),
                                                id: None,
                                            }
                                            .boxed_clone(),
                                            cx,
                                        );
                                    })
                                    .log_err();
                            }
                        }
                    })
                }))
            }
        });

    div()
        .rounded_md()
        .border_1()
        .border_color(border_color)
        .child(popover)
}

fn write_mcp_settings(
    file: SettingsUiFile,
    settings_window: &SettingsWindow,
    settings_window_entity: Entity<SettingsWindow>,
    cx: &App,
    update: impl 'static + Send + FnOnce(&mut SettingsContent, &App) -> Result<()>,
) -> Result<oneshot::Receiver<Result<()>>> {
    match file {
        SettingsUiFile::User => Ok(SettingsStore::global(cx)
            .try_update_settings_file_with_completion(<dyn fs::Fs>::global(cx), update)),
        SettingsUiFile::Project((_, ref path), _) if path.is_empty() => {
            let project =
                project_for_scope(settings_window, &file, cx).context("目标项目目录已关闭")?;
            if project_mcp_is_restricted(&file, Some(&project), cx) {
                anyhow::bail!("信任此项目目录后，才能管理该项目的 MCP 服务器。");
            }
            crate::update_project_setting_file(
                file,
                Box::new(update),
                settings_window_entity,
                settings_window.original_window.as_ref(),
                cx,
            )
        }
        _ => anyhow::bail!("此范围不支持保存 MCP 服务器"),
    }
}

async fn await_settings_write(completion: Result<oneshot::Receiver<Result<()>>>) -> Result<()> {
    completion?.await.context("未收到设置保存结果")?
}

fn save_list_change(
    file: SettingsUiFile,
    uninstall_extension: Option<ContextServerId>,
    window: &mut Window,
    cx: &mut App,
    update: impl 'static + Send + FnOnce(&mut SettingsContent, &App),
) {
    let completion = (|| {
        let settings_window = window
            .root::<SettingsWindow>()
            .flatten()
            .context("未找到设置窗口")?;
        write_mcp_settings(
            file,
            settings_window.read(cx),
            settings_window.clone(),
            cx,
            move |settings, cx| {
                update(settings, cx);
                Ok(())
            },
        )
    })();
    window
        .spawn(cx, async move |cx| {
            if let Err(error) = await_settings_write(completion).await {
                cx.prompt(
                    PromptLevel::Critical,
                    "无法保存 MCP 服务器设置",
                    Some(&format!("{error:#}")),
                    &["确定"],
                )
                .await
                .ok();
            } else if let Some(id) = uninstall_extension {
                cx.update(|_, cx| {
                    if let Some((extension_id, manifest)) =
                        resolve_extension_for_context_server(&id, cx)
                        && extension_only_provides_context_server(&manifest)
                    {
                        ExtensionStore::global(cx)
                            .update(cx, |store, cx| store.uninstall_extension(extension_id, cx))
                            .detach_and_log_err(cx);
                    }
                })
                .log_err();
            }
        })
        .detach();
}

fn resolve_extension_for_context_server(
    id: &ContextServerId,
    cx: &App,
) -> Option<(Arc<str>, Arc<extension::ExtensionManifest>)> {
    ExtensionStore::try_global(cx)?
        .read(cx)
        .installed_extensions()
        .iter()
        .find(|(_, entry)| entry.manifest.context_servers.contains_key(&id.0))
        .map(|(id, entry)| (id.clone(), entry.manifest.clone()))
}

fn extension_only_provides_context_server(manifest: &extension::ExtensionManifest) -> bool {
    manifest.context_servers.len() == 1
        && manifest.themes.is_empty()
        && manifest.icon_themes.is_empty()
        && manifest.languages.is_empty()
        && manifest.grammars.is_empty()
        && manifest.language_servers.is_empty()
        && manifest.slash_commands.is_empty()
        && manifest.language_model_providers.is_empty()
}

// === Custom (Stdio/HTTP) MCP server add/edit form ===

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum McpTransport {
    /// Local server launched via stdin/stdout.
    Stdio,
    /// Remote server connected over HTTP.
    Http,
}

/// Editor-backed state for the custom MCP server add/edit form.
pub(crate) struct McpServerForm {
    file: SettingsUiFile,
    is_inherited: bool,
    saving: bool,
    /// `Some` when editing an existing server (used to remove the old entry on rename).
    original_id: Option<ContextServerId>,
    original_settings: Option<ContextServerSettingsContent>,
    name: Entity<Editor>,
    config: Entity<Editor>,
    error: Option<SharedString>,
}

struct ExistingServer {
    id: ContextServerId,
    settings: ContextServerSettings,
    is_inherited: bool,
}

impl McpServerForm {
    fn new(
        file: SettingsUiFile,
        transport: McpTransport,
        existing: Option<ExistingServer>,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> Self {
        let original_id = existing.as_ref().map(|server| server.id.clone());
        let original_settings = original_id
            .as_ref()
            .and_then(|id| raw_server_settings(&file, id, cx).cloned());
        let is_inherited = existing.as_ref().is_some_and(|server| server.is_inherited);
        let enabled = existing
            .as_ref()
            .is_none_or(|server| server.settings.enabled());
        let settings = existing
            .filter(|server| !server.is_inherited)
            .map(|server| server.settings);
        let name_initial = original_id.as_ref().map(|id| id.0.to_string());
        let name = new_input("my-mcp-server", name_initial.as_deref(), window, cx);
        if is_inherited {
            name.update(cx, |editor, _| editor.set_read_only(true));
        }

        Self {
            file,
            original_id,
            original_settings,
            is_inherited,
            saving: false,
            name,
            config: new_config_editor(server_config_json(transport, settings, enabled), window, cx),
            error: None,
        }
    }
}

/// Renders the JSON shown in the config editor. Pre-fills from the raw settings
/// so invalid values (e.g. a malformed URL the user typed directly into
/// settings.json) still load for correction. `type` is display-only: it is
/// ignored on save and regenerated here.
fn server_config_json(
    transport: McpTransport,
    settings: Option<ContextServerSettings>,
    enabled: bool,
) -> String {
    let (type_name, mut template) = match transport {
        McpTransport::Stdio => ("stdio", json!({ "command": "", "args": [], "env": {} })),
        McpTransport::Http => ("http", json!({ "url": "", "headers": {} })),
    };
    let fields = match settings {
        Some(settings) if !matches!(settings, ContextServerSettings::Extension { .. }) => {
            let content: ContextServerSettingsContent = settings.into();
            serde_json::to_value(content).unwrap()
        }
        _ => {
            if !enabled {
                template["enabled"] = Value::Bool(false);
            }
            template
        }
    };

    let mut config = Map::new();
    config.insert("type".to_string(), type_name.into());
    if let Value::Object(fields) = fields {
        for (key, mut value) in fields {
            let is_default = matches!(
                (key.as_str(), &value),
                ("enabled", Value::Bool(true)) | ("remote", Value::Bool(false)) | (_, Value::Null)
            );
            if is_default {
                continue;
            }
            // `env` and `headers` come from a `HashMap`, so keep their order stable.
            if let Value::Object(map) = &mut value {
                map.sort_keys();
            }
            config.insert(key, value);
        }
    }
    serde_json::to_string_pretty(&config).unwrap()
}

fn new_config_editor(
    text: String,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> Entity<Editor> {
    cx.new(|cx| {
        // Full mode, because `enter` only inserts a newline there by default.
        let mut editor = Editor::multi_line(window, cx);
        // The default sizing adds a page of overscroll, which would always show the
        // scrollbar thumb, even when the content fits.
        editor.set_mode(EditorMode::Full {
            scale_ui_elements_with_buffer_font_size: true,
            show_active_line_background: true,
            sizing_behavior: SizingBehavior::ExcludeOverscrollMargin,
        });
        editor.set_text(text, window, cx);
        editor.set_show_gutter(false, cx);
        editor.set_minimap_visibility(MinimapVisibility::Disabled, window, cx);
        editor.set_soft_wrap_mode(language::language_settings::SoftWrap::None, cx);
        editor
    })
}

fn new_input(
    placeholder: &str,
    initial: Option<&str>,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> Entity<Editor> {
    let placeholder = placeholder.to_string();
    let initial = initial.map(|text| text.to_string());
    cx.new(|cx| {
        let mut editor = Editor::single_line(window, cx);
        editor.set_placeholder_text(placeholder.as_str(), window, cx);
        if let Some(text) = initial {
            editor.set_text(text, window, cx);
        }
        editor
    })
}

/// Creates the form state and pushes the form sub-page onto the stack.
fn open_mcp_server_form(
    settings_window: &mut SettingsWindow,
    transport: McpTransport,
    existing: Option<ExistingServer>,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) {
    let is_edit = existing.is_some();
    let is_inherited = existing.as_ref().is_some_and(|server| server.is_inherited);
    let file = settings_window.current_file.clone();
    let files = file.mask();
    settings_window.mcp_server_form =
        Some(McpServerForm::new(file, transport, existing, window, cx));

    let title = if is_inherited {
        "在项目中覆盖 MCP 服务器"
    } else if is_edit {
        "配置 MCP 服务器"
    } else {
        match transport {
            McpTransport::Stdio => "添加本地 MCP 服务器",
            McpTransport::Http => "添加远程 MCP 服务器",
        }
    };

    settings_window.push_sub_page(
        SubPageLink {
            title: title.into(),
            r#type: SubPageType::McpServerForm,
            description: None,
            search_aliases: &[],
            json_path: Some("context_servers"),
            in_json: false,
            files,
            render: render_mcp_server_form_page,
        },
        "代理配置".into(),
        window,
        cx,
    );
}

fn render_mcp_server_form_page(
    settings_window: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let Some(form) = settings_window.mcp_server_form.as_ref() else {
        return div().into_any_element();
    };
    let error = form.error.clone();

    let fields = v_flex()
        .w_full()
        .gap_4()
        .child(render_form_field(
            settings_window,
            "服务器名称",
            "必填。用于标识此 MCP 服务器的唯一名称。",
            &form.name,
            cx,
        ))
        .when(form.is_inherited, |this| {
            this.child(
                Label::new("请填写项目使用的配置。全局连接配置不会复制到项目设置。")
                    .color(Color::Muted)
                    .size(LabelSize::Small),
            )
        })
        .child(render_config_field(&form.config, cx))
        .when_some(error, |this, error| this.child(render_form_error(error)))
        .child(render_form_actions(form.saving, cx));

    v_flex()
        .id("mcp-server-form-page")
        .size_full()
        .pt_2p5()
        .px_8()
        .pb_16()
        .track_scroll(scroll_handle)
        .overflow_y_scroll()
        .child(fields)
        .into_any_element()
}

fn input_box(editor: &Entity<Editor>, cx: &App) -> impl IntoElement {
    let colors = cx.theme().colors();
    // All form inputs share tab index 0, so tab order follows render (insertion)
    // order. Tracking the editor's focus handle makes the field a tab stop and
    // routes keyboard focus into the editor when tabbed to.
    let focus_handle = editor.focus_handle(cx).tab_index(0).tab_stop(true);
    h_flex()
        .min_w_64()
        .py_1()
        .px_2()
        .h_8()
        .rounded_md()
        .border_1()
        .border_color(colors.border)
        .bg(colors.editor_background)
        .track_focus(&focus_handle)
        .focus(|style| style.border_color(colors.border_focused))
        .child(editor.clone())
}

fn render_form_field(
    settings_window: &SettingsWindow,
    title: &'static str,
    description: &'static str,
    editor: &Entity<Editor>,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let control = input_box(editor, cx).into_any_element();
    crate::render_settings_item_layout(
        settings_window,
        title,
        description,
        None,
        control,
        None,
        None,
        None,
        false,
        cx,
    )
    .into_any_element()
}

fn render_config_field(editor: &Entity<Editor>, cx: &App) -> impl IntoElement {
    let colors = cx.theme().colors();
    let focus_handle = editor.focus_handle(cx).tab_index(0).tab_stop(true);
    v_flex()
        .w_full()
        .gap_2()
        .child(
            v_flex().child(Label::new("服务器配置")).child(
                Label::new("必填。包含 command(本地服务器)或 url(远程服务器)的 JSON 配置。")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            ),
        )
        .child(
            div()
                .w_full()
                .h_80()
                .p_2()
                .rounded_md()
                .border_1()
                .border_color(colors.border)
                .bg(colors.editor_background)
                .track_focus(&focus_handle)
                .focus(|style| style.border_color(colors.border_focused))
                .child(editor.clone()),
        )
}

fn render_form_error(error: SharedString) -> impl IntoElement {
    h_flex()
        .w_full()
        .gap_2()
        .items_start()
        .child(
            Icon::new(IconName::XCircle)
                .size(IconSize::Small)
                .color(Color::Error),
        )
        .child(Label::new(error).size(LabelSize::Small).color(Color::Error))
}

fn render_form_actions(saving: bool, cx: &mut Context<SettingsWindow>) -> impl IntoElement {
    h_flex()
        .w_full()
        .gap_2()
        .justify_end()
        .pt_2()
        .child(
            Button::new("mcp-form-cancel", "取消")
                .style(ButtonStyle::Subtle)
                .disabled(saving)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.pop_sub_page(window, cx);
                })),
        )
        .child(
            Button::new("mcp-form-save", if saving { "正在保存…" } else { "保存" })
                .style(ButtonStyle::Filled)
                .disabled(saving)
                .on_click(cx.listener(|this, _, window, cx| {
                    save_mcp_server_form(this, window, cx);
                })),
        )
}

fn save_mcp_server_form(
    settings_window: &mut SettingsWindow,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) {
    let Some(form) = settings_window.mcp_server_form.as_mut() else {
        return;
    };
    if form.saving {
        return;
    }
    let (id, original_id, content) = match build_settings_from_form(form, cx) {
        Ok(value) => value,
        Err(error) => {
            form.error = Some(error);
            cx.notify();
            return;
        }
    };

    let file = form.file.clone();
    if !settings_window
        .files
        .iter()
        .any(|(available, _)| available == &file)
    {
        form.error = Some("目标设置范围已不可用，请重新选择项目。".into());
        cx.notify();
        return;
    }
    let registry = ContextServerDescriptorRegistry::default_global(cx);
    if name_collides_with_other_server(
        &id,
        original_id.as_ref(),
        &scoped_server_ids(&file, &registry, cx),
    ) {
        form.error = Some(format!("名为 \"{}\" 的服务器已存在。", id.0).into());
        cx.notify();
        return;
    }

    let name_editor = form.name.clone();
    let original_settings = form.original_settings.clone();
    form.error = None;
    form.saving = true;
    let completion = write_mcp_settings(
        file,
        settings_window,
        cx.entity(),
        cx,
        move |settings, _| {
            let servers = &mut settings.project.context_servers;
            if original_id.as_ref() != Some(&id) && servers.contains_key(&id.0) {
                anyhow::bail!("名为 \"{}\" 的服务器已存在。", id.0);
            }
            if let Some(original_id) = &original_id {
                if servers.get(&original_id.0) != original_settings.as_ref() {
                    anyhow::bail!(
                        "服务器 \"{}\" 的设置已更改，请重新打开表单。",
                        original_id.0
                    );
                }
                if original_id != &id {
                    servers.remove(&original_id.0);
                }
            }
            servers.insert(id.0, content);
            Ok(())
        },
    );
    cx.notify();
    cx.spawn_in(window, async move |this, cx| {
        let result = await_settings_write(completion).await;
        this.update_in(cx, |this, window, cx| {
            let Some(form) = this
                .mcp_server_form
                .as_mut()
                .filter(|form| form.name == name_editor)
            else {
                return;
            };
            match result {
                Ok(()) => this.pop_sub_page(window, cx),
                Err(error) => {
                    form.error = Some(format!("无法保存 MCP 服务器设置: {error:#}").into());
                    form.saving = false;
                    cx.notify();
                }
            }
        })
        .log_err();
    })
    .detach();
}

fn build_settings_from_form(
    form: &McpServerForm,
    cx: &App,
) -> Result<
    (
        ContextServerId,
        Option<ContextServerId>,
        ContextServerSettingsContent,
    ),
    SharedString,
> {
    build_settings(
        &form.name.read(cx).text(cx),
        form.original_id.clone(),
        &form.config.read(cx).text(cx),
    )
}

/// Editor-free validation / build logic, so it can be exercised without a GPUI
/// context.
fn build_settings(
    name: &str,
    original_id: Option<ContextServerId>,
    config: &str,
) -> Result<
    (
        ContextServerId,
        Option<ContextServerId>,
        ContextServerSettingsContent,
    ),
    SharedString,
> {
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err("服务器名称是必填项。".into());
    }

    let content: ContextServerSettingsContent = serde_json::from_str(config)
        .map_err(|error| SharedString::from(format!("JSON 格式错误:{error}")))?;

    match &content {
        ContextServerSettingsContent::Stdio { command, .. } => {
            if command.path.to_string_lossy().trim().is_empty() {
                return Err("命令是必填项。".into());
            }
        }
        ContextServerSettingsContent::Http { url, .. } => {
            if url.trim().is_empty() {
                return Err("URL 是必填项。".into());
            }
            // Validate the URL on save (a deliberate action) rather than on every
            // render, so a clearly invalid URL is reported to the user instead of
            // being silently written and failing later when the server starts.
            if let Err(error) = url::Url::parse(url) {
                return Err(format!("无效的 URL:{error}").into());
            }
        }
        // The untagged enum falls through to `Extension` for any object that isn't
        // a valid stdio/HTTP config, which would otherwise save a broken server.
        ContextServerSettingsContent::Extension { .. }
        | ContextServerSettingsContent::EnabledOnly(_) => {
            return Err("配置必须包含有效的 command(本地服务器)或 url(远程服务器)。".into());
        }
    }

    Ok((ContextServerId(name.into()), original_id, content))
}

/// Returns a human-readable error when a server's configured settings are
/// invalid in a way that prevents it from starting (currently: an HTTP server
/// whose URL cannot be parsed). Used to surface misconfiguration in the list.
fn settings_validation_error(settings: Option<&ContextServerSettings>) -> Option<SharedString> {
    match settings? {
        ContextServerSettings::Http { url, .. } if url::Url::parse(url).is_err() => {
            Some("设置中的 URL 无效。".into())
        }
        _ => None,
    }
}

/// Returns whether saving under `id` would overwrite a *different* existing
/// server. Editing a server in place (`id == original_id`) is allowed.
fn name_collides_with_other_server(
    id: &ContextServerId,
    original_id: Option<&ContextServerId>,
    existing_ids: &[ContextServerId],
) -> bool {
    original_id.is_none_or(|original| original.0 != id.0)
        && existing_ids.iter().any(|existing| existing.0 == id.0)
}

#[cfg(test)]
mod tests {
    use collections::HashMap;
    use settings::{ContextServerCommand, OAuthClientSettings};

    use super::*;

    fn build_error(config: &str) -> SharedString {
        build_settings("my-server", None, config).unwrap_err()
    }

    fn id(name: &str) -> ContextServerId {
        ContextServerId(name.into())
    }

    #[test]
    fn requires_server_name() {
        assert_eq!(
            build_settings("   ", None, r#"{ "command": "/bin/server" }"#)
                .unwrap_err()
                .as_ref(),
            "服务器名称是必填项。"
        );
    }

    #[test]
    fn requires_command_for_local_server() {
        assert_eq!(
            build_error(&server_config_json(McpTransport::Stdio, None, true)).as_ref(),
            "命令是必填项。"
        );
    }

    #[test]
    fn requires_url_for_remote_server() {
        assert_eq!(
            build_error(&server_config_json(McpTransport::Http, None, true)).as_ref(),
            "URL 是必填项。"
        );
    }

    #[test]
    fn rejects_invalid_url() {
        let error = build_error(r#"{ "url": "not a url" }"#);
        assert!(
            error.starts_with("无效的 URL"),
            "意外错误: {error}"
        );
    }

    #[test]
    fn rejects_invalid_timeout() {
        assert_eq!(
            build_error(r#"{ "command": "/bin/server", "timeout": "soon" }"#).as_ref(),
            "配置必须包含有效的 command(本地服务器)或 url(远程服务器)。"
        );
    }

    #[test]
    fn rejects_config_without_command_or_url() {
        assert_eq!(
            build_error(r#"{ "type": "stdio" }"#).as_ref(),
            "配置必须包含有效的 command(本地服务器)或 url(远程服务器)。"
        );
    }

    #[test]
    fn builds_local_server() {
        let config = r#"{
            "type": "stdio",
            "command": "/usr/bin/server",
            "args": ["--flag", "value"],
            "env": { "KEY": "VALUE", "EMPTY": "" },
            "timeout": 30
        }"#;

        let (id, original_id, content) = build_settings("  local  ", None, config).unwrap();
        assert_eq!(id.0.as_ref(), "local");
        assert_eq!(original_id, None);

        let expected_env = HashMap::from_iter([
            ("KEY".to_string(), "VALUE".to_string()),
            ("EMPTY".to_string(), String::new()),
        ]);
        assert_eq!(
            content,
            ContextServerSettingsContent::Stdio {
                enabled: true,
                remote: false,
                command: ContextServerCommand {
                    path: "/usr/bin/server".into(),
                    args: vec!["--flag".into(), "value".into()],
                    env: Some(expected_env),
                    timeout: Some(30),
                },
            }
        );
    }

    #[test]
    fn builds_remote_server() {
        let config = r#"{
            "type": "http",
            "url": "https://example.com/mcp",
            "headers": { "Authorization": "Bearer token" },
            "oauth": { "client_id": "client-123" }
        }"#;

        let (id, _, content) = build_settings("remote", None, config).unwrap();
        assert_eq!(id.0.as_ref(), "remote");

        let expected_headers =
            HashMap::from_iter([("Authorization".to_string(), "Bearer token".to_string())]);
        assert_eq!(
            content,
            ContextServerSettingsContent::Http {
                enabled: true,
                url: "https://example.com/mcp".into(),
                headers: expected_headers,
                timeout: None,
                oauth: Some(OAuthClientSettings {
                    client_id: "client-123".into(),
                    client_secret: None,
                }),
            }
        );
    }

    #[test]
    fn flags_invalid_url_in_settings() {
        let http = |url: &str| ContextServerSettings::Http {
            enabled: true,
            url: url.into(),
            headers: HashMap::default(),
            timeout: None,
            oauth: None,
        };
        assert_eq!(
            settings_validation_error(Some(&http("not a url")))
                .unwrap()
                .as_ref(),
            "设置中的 URL 无效。"
        );
        assert!(settings_validation_error(Some(&http("https://example.com/mcp"))).is_none());
        assert!(settings_validation_error(None).is_none());
    }

    #[test]
    fn name_collision_covers_new_and_rename() {
        let existing = vec![id("foo"), id("bar")];

        // New server taking an existing name collides.
        assert!(name_collides_with_other_server(&id("foo"), None, &existing));
        // New server with a free name is fine.
        assert!(!name_collides_with_other_server(
            &id("baz"),
            None,
            &existing
        ));
        // Editing a server in place is allowed even though the name "exists".
        assert!(!name_collides_with_other_server(
            &id("foo"),
            Some(&id("foo")),
            &existing
        ));
        // Renaming onto a different server's name collides.
        assert!(name_collides_with_other_server(
            &id("bar"),
            Some(&id("foo")),
            &existing
        ));
        // Renaming to a free name is fine.
        assert!(!name_collides_with_other_server(
            &id("baz"),
            Some(&id("foo")),
            &existing
        ));
    }
}
