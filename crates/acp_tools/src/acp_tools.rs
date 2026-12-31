use std::{collections::VecDeque, fmt::Display, rc::Rc, sync::Arc};

use agent_client_protocol::v1::schema::RequestId;
use agent_servers::{AcpDebugMessage, AcpDebugMessageContent, AcpDebugMessageDirection};
use agent_ui::agent_connection_store::AgentConnectionStatus;
use agent_ui::{Agent, AgentConnectionStore, AgentPanel};
use collections::HashMap;
use gpui::{
    App, ClipboardItem, Empty, Entity, EventEmitter, FocusHandle, Focusable, ListAlignment,
    ListState, SharedString, StyleRefinement, Subscription, Task, TextStyleRefinement, WeakEntity,
    Window, actions, list, prelude::*,
};
use language::LanguageRegistry;
use markdown::{CodeBlockRenderer, CopyButtonVisibility, Markdown, MarkdownElement, MarkdownStyle};
use project::{AgentId, Project};
use settings::Settings;
use theme_settings::ThemeSettings;
use ui::{
    ContextMenu, CopyButton, DropdownMenu, DropdownStyle, IconPosition, Tooltip, WithScrollbar,
    prelude::*,
};
use util::ResultExt as _;
use workspace::{
    Item, ItemHandle, ToolbarItemEvent, ToolbarItemLocation, ToolbarItemView, Workspace,
};

const MAX_LOG_MESSAGES: usize = 500;
const MAX_LOG_BYTES: usize = 4 * 1024 * 1024;

actions!(dev, [OpenAcpLogs]);

pub fn init(cx: &mut App) {
    cx.observe_new(
        |workspace: &mut Workspace, _window, _cx: &mut Context<Workspace>| {
            workspace.register_action(|workspace, _: &OpenAcpLogs, window, cx| {
                let connection_store = workspace
                    .panel::<AgentPanel>(cx)
                    .map(|panel| panel.read(cx).connection_store().clone());
                let acp_tools = Box::new(cx.new(|cx| {
                    AcpTools::new(
                        workspace.weak_handle(),
                        workspace.project().clone(),
                        connection_store,
                        cx,
                    )
                }));
                workspace.add_item_to_active_pane(acp_tools, None, true, window, cx);
            });
        },
    )
    .detach();
}

struct AcpTools {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    focus_handle: FocusHandle,
    watched_connections: HashMap<AgentId, WatchedConnection>,
    selected_connection: Option<AgentId>,
    connection_store: Option<Entity<AgentConnectionStore>>,
    _workspace_subscription: Option<Subscription>,
    _connection_store_subscription: Option<Subscription>,
}

struct WatchedConnection {
    agent_id: AgentId,
    connection: Rc<dyn acp_thread::AgentConnection>,
    messages: VecDeque<WatchedConnectionMessage>,
    message_bytes: usize,
    first_index: usize,
    list_state: ListState,
    _task: Task<()>,
}

impl AcpTools {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        connection_store: Option<Entity<AgentConnectionStore>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let workspace_subscription = workspace.upgrade().map(|workspace| {
            cx.observe(&workspace, |this, _, cx| {
                this.update_connection_store(cx);
            })
        });

        let mut acp_tools = Self {
            workspace,
            project,
            focus_handle: cx.focus_handle(),
            watched_connections: HashMap::default(),
            selected_connection: None,
            connection_store: None,
            _workspace_subscription: workspace_subscription,
            _connection_store_subscription: None,
        };
        acp_tools.set_connection_store(connection_store, cx);
        acp_tools
    }

    fn set_connection_store(
        &mut self,
        connection_store: Option<Entity<AgentConnectionStore>>,
        cx: &mut Context<Self>,
    ) {
        if self.connection_store == connection_store {
            return;
        }

        self.connection_store = connection_store.clone();
        self._connection_store_subscription = connection_store.as_ref().map(|connection_store| {
            cx.observe(connection_store, |this, _, cx| {
                this.refresh_connections(cx);
            })
        });
        self.refresh_connections(cx);
    }

    fn update_connection_store(&mut self, cx: &mut Context<Self>) {
        let connection_store = self.workspace.upgrade().and_then(|workspace| {
            workspace
                .read(cx)
                .panel::<AgentPanel>(cx)
                .map(|panel| panel.read(cx).connection_store().clone())
        });
        self.set_connection_store(connection_store, cx);
    }

    fn refresh_connections(&mut self, cx: &mut Context<Self>) {
        let active_connections = self
            .connection_store
            .as_ref()
            .map(|connection_store| connection_store.read(cx).active_acp_connections(cx))
            .unwrap_or_default();

        self.watched_connections
            .retain(|agent_id, watched_connection| {
                active_connections.iter().any(|active_connection| {
                    active_connection.agent_id == *agent_id
                        && Rc::ptr_eq(
                            &active_connection.connection,
                            &watched_connection.connection,
                        )
                })
            });

        for active_connection in active_connections {
            if self
                .watched_connections
                .get(&active_connection.agent_id)
                .is_some_and(|watched_connection| {
                    Rc::ptr_eq(
                        &active_connection.connection,
                        &watched_connection.connection,
                    )
                })
            {
                continue;
            }

            let Some((startup, subscription)) = active_connection.subscribe_debug_messages() else {
                continue;
            };
            let agent_id = active_connection.agent_id.clone();
            let task = cx.spawn({
                let agent_id = agent_id.clone();
                async move |this, cx| {
                    while let Ok(message) = subscription.recv().await {
                        this.update(cx, |this, cx| {
                            let Some(connection) = this.watched_connections.get_mut(&agent_id)
                            else {
                                return;
                            };
                            connection.push_messages(
                                std::iter::once(message).chain(subscription.drain_pending()),
                            );
                            if this.selected_connection.as_ref() == Some(&agent_id) {
                                cx.notify();
                            }
                        })
                        .log_err();
                    }
                }
            });

            let mut watched_connection = WatchedConnection {
                agent_id: agent_id.clone(),
                messages: VecDeque::new(),
                message_bytes: 0,
                first_index: 0,
                list_state: ListState::new(0, ListAlignment::Bottom, px(2048.)),
                connection: active_connection.connection.clone(),
                _task: task,
            };

            watched_connection.push_messages(startup);

            self.watched_connections
                .insert(agent_id, watched_connection);
        }

        self.selected_connection = self
            .selected_connection
            .clone()
            .filter(|agent_id| self.should_keep_selected_connection(agent_id, cx))
            .or_else(|| self.watched_connections.keys().next().cloned());
        cx.notify();
    }

    fn should_keep_selected_connection(&self, agent_id: &AgentId, cx: &App) -> bool {
        self.watched_connections.contains_key(agent_id)
            || self
                .connection_store
                .as_ref()
                .is_some_and(|connection_store| {
                    connection_store
                        .read(cx)
                        .connection_status(&Agent::from(agent_id.clone()), cx)
                        != AgentConnectionStatus::Disconnected
                })
    }

    fn select_connection(&mut self, agent_id: Option<AgentId>, cx: &mut Context<Self>) {
        if self.selected_connection == agent_id {
            return;
        }

        self.selected_connection = agent_id;
        cx.notify();
    }

    fn restart_selected_connection(&mut self, cx: &mut Context<Self>) {
        let Some(agent_id) = self.selected_connection.clone() else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };

        workspace.update(cx, |workspace, cx| {
            let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
                return;
            };

            let fs = workspace.app_state().fs.clone();
            let (thread_store, connection_store) = {
                let panel = panel.read(cx);
                (
                    panel.thread_store().clone(),
                    panel.connection_store().clone(),
                )
            };
            let agent = Agent::from(agent_id);
            let server = agent.server(fs, thread_store);
            connection_store.update(cx, |store, cx| {
                store.restart_connection(agent, server, cx);
            });
        });
    }

    fn selected_connection_status(&self, cx: &App) -> Option<AgentConnectionStatus> {
        let agent = Agent::from(self.selected_connection.clone()?);
        Some(
            self.connection_store
                .as_ref()?
                .read(cx)
                .connection_status(&agent, cx),
        )
    }

    fn selected_watched_connection(&self) -> Option<&WatchedConnection> {
        let selected_connection = self.selected_connection.as_ref()?;
        self.watched_connections.get(selected_connection)
    }

    fn selected_watched_connection_mut(&mut self) -> Option<&mut WatchedConnection> {
        let selected_connection = self.selected_connection.clone()?;
        self.watched_connections.get_mut(&selected_connection)
    }

    fn connection_menu_entries(&self) -> Vec<SharedString> {
        let mut entries: Vec<_> = self
            .watched_connections
            .values()
            .map(|connection| connection.agent_id.0.clone())
            .collect();
        entries.sort();
        entries
    }

    fn selected_connection_label(&self) -> SharedString {
        self.selected_connection
            .as_ref()
            .map(|agent_id| agent_id.0.clone())
            .unwrap_or_else(|| SharedString::from("未选择连接"))
    }

    fn connection_menu(&self, window: &mut Window, cx: &mut Context<Self>) -> Entity<ContextMenu> {
        let entries = self.connection_menu_entries();
        let selected_connection = self.selected_connection.clone();
        let acp_tools = cx.entity().downgrade();

        ContextMenu::build(window, cx, move |mut menu, _window, _cx| {
            if entries.is_empty() {
                return menu.entry("无活动连接", None, |_, _| {});
            }

            for entry in &entries {
                let label = entry.clone();
                let is_selected = selected_connection
                    .as_ref()
                    .is_some_and(|agent_id| agent_id.0.as_ref() == label.as_ref());
                let acp_tools = acp_tools.clone();
                menu = menu.toggleable_entry(
                    label.clone(),
                    is_selected,
                    IconPosition::Start,
                    None,
                    move |_window, cx| {
                        acp_tools
                            .update(cx, |this, cx| {
                                this.select_connection(Some(AgentId(label.clone())), cx);
                            })
                            .ok();
                    },
                );
            }

            menu
        })
    }

    fn serialize_observed_messages(&self) -> Option<String> {
        let connection = self.selected_watched_connection()?;

        let messages: Vec<serde_json::Value> = connection
            .messages
            .iter()
            .map(|message| {
                serde_json::json!({
                    "_direction": match message.direction {
                        AcpDebugMessageDirection::Incoming => "incoming",
                        AcpDebugMessageDirection::Outgoing => "outgoing",
                        AcpDebugMessageDirection::Stderr => "stderr",
                        AcpDebugMessageDirection::Local => "local",
                    },
                    "_type": message.message_type.to_string().to_lowercase(),
                    "id": message.request_id,
                    "method": message.name.to_string(),
                    "params": message.params,
                })
            })
            .collect();

        serde_json::to_string_pretty(&messages).log_err()
    }

    fn clear_messages(&mut self, cx: &mut Context<Self>) {
        if let Some(connection) = self.selected_watched_connection_mut() {
            connection.first_index += connection.messages.len();
            connection.messages.clear();
            connection.message_bytes = 0;
            connection.list_state.reset(0);
            cx.notify();
        }
    }

    fn render_message(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let languages = self.project.read(cx).languages().clone();
        let Some(connection) = self.selected_watched_connection_mut() else {
            return Empty.into_any();
        };
        let message_id = connection.first_index + index;
        let Some(message) = connection.messages.get_mut(index) else {
            return Empty.into_any();
        };
        if message.rendered.is_none()
            && let Some(params) = &message.params
        {
            message.rendered = Some(if message.expanded {
                expanded_params_md(params, &languages, cx)
            } else {
                collapsed_params_md(params, &languages, cx)
            });
        }

        let base_size = TextSize::Editor.rems(cx);

        let theme_settings = ThemeSettings::get_global(cx);
        let text_style = window.text_style();

        let colors = cx.theme().colors();
        let expanded = message.expanded;

        v_flex()
            .id(message_id)
            .group("message")
            .font_buffer(cx)
            .w_full()
            .py_3()
            .pl_4()
            .pr_5()
            .gap_2()
            .items_start()
            .text_size(base_size)
            .border_color(colors.border)
            .border_b_1()
            .hover(|this| this.bg(colors.element_background.opacity(0.5)))
            .child(
                h_flex()
                    .id(("acp-log-message-header", message_id))
                    .w_full()
                    .gap_2()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let Some(connection) = this.selected_watched_connection_mut() else {
                            return;
                        };
                        let Some(index) = message_id.checked_sub(connection.first_index) else {
                            return;
                        };
                        let Some(message) = connection.messages.get_mut(index) else {
                            return;
                        };
                        message.expanded = !message.expanded;
                        message.rendered = None;
                        if message.expanded {
                            connection.list_state.scroll_to_reveal_item(index);
                        }
                        cx.notify();
                    }))
                    .child(match message.direction {
                        AcpDebugMessageDirection::Incoming => Icon::new(IconName::ArrowDown)
                            .color(Color::Error)
                            .size(IconSize::Small),
                        AcpDebugMessageDirection::Outgoing => Icon::new(IconName::ArrowUp)
                            .color(Color::Success)
                            .size(IconSize::Small),
                        AcpDebugMessageDirection::Stderr => Icon::new(IconName::Warning)
                            .color(Color::Warning)
                            .size(IconSize::Small),
                        AcpDebugMessageDirection::Local => Icon::new(IconName::Info)
                            .color(Color::Info)
                            .size(IconSize::Small),
                    })
                    .child(
                        Label::new(message.name.clone())
                            .buffer_font(cx)
                            .color(Color::Muted),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .child(ui::Chip::new(message.message_type.to_string()))
                            .visible_on_hover("message"),
                    )
                    .children(
                        message
                            .request_id
                            .as_ref()
                            .map(|req_id| div().child(ui::Chip::new(req_id.to_string()))),
                    ),
            )
            // I'm aware using markdown is a hack. Trying to get something working for the demo.
            // Will clean up soon!
            .when_some(message.rendered.clone(), |this, params| {
                this.child(
                    div().pl_6().w_full().child(
                        MarkdownElement::new(
                            params,
                            MarkdownStyle {
                                base_text_style: text_style,
                                selection_background_color: colors.element_selection_background,
                                syntax: cx.theme().syntax().clone(),
                                code_block_overflow_x_scroll: true,
                                code_block: StyleRefinement {
                                    text: TextStyleRefinement {
                                        font_family: Some(
                                            theme_settings.buffer_font.family.clone(),
                                        ),
                                        font_size: Some((base_size * 0.8).into()),
                                        ..Default::default()
                                    },
                                    ..Default::default()
                                },
                                ..Default::default()
                            },
                        )
                        .code_block_renderer(CodeBlockRenderer::Default {
                            copy_button_visibility: if expanded {
                                CopyButtonVisibility::VisibleOnHover
                            } else {
                                CopyButtonVisibility::Hidden
                            },
                            wrap_button_visibility: markdown::WrapButtonVisibility::Hidden,
                            border: false,
                        }),
                    ),
                )
            })
            .into_any()
    }
}

impl WatchedConnection {
    fn push_messages(&mut self, messages: impl IntoIterator<Item = AcpDebugMessage>) {
        let previous_first = self.first_index;
        let previous_len = self.messages.len();
        for message in messages {
            self.push_message(message);
        }
        let removed = (self.first_index - previous_first).min(previous_len);
        if removed > 0 {
            self.list_state.splice(0..removed, 0);
        }
        let retained = previous_len - removed;
        if retained < self.messages.len() {
            self.list_state
                .splice(retained..retained, self.messages.len() - retained);
        }
    }

    fn push_message(&mut self, message: AcpDebugMessage) {
        let (request_id, name, message_type, params) = match message.message {
            AcpDebugMessageContent::Request { id, method, params } => {
                (Some(id), method.into(), MessageType::Request, params)
            }
            AcpDebugMessageContent::Response { id, result } => {
                let name = self
                    .messages
                    .iter()
                    .rev()
                    .find(|request| {
                        matches!(request.message_type, MessageType::Request)
                            && request.direction != message.direction
                            && request.request_id.as_ref() == Some(&id)
                    })
                    .map(|request| request.name.clone())
                    .unwrap_or_else(|| "[unrecognized response]".into());
                let params = match result {
                    Ok(params) => params,
                    Err(error) => serde_json::to_value(error).log_err(),
                };
                (Some(id), name, MessageType::Response, params)
            }
            AcpDebugMessageContent::Notification { method, params } => {
                (None, method.into(), MessageType::Notification, params)
            }
            AcpDebugMessageContent::Stderr { line } => (
                None,
                "stderr".into(),
                MessageType::Stderr,
                Some(serde_json::Value::String(line.to_string())),
            ),
        };

        while self.messages.len() >= MAX_LOG_MESSAGES
            || self.message_bytes + message.byte_len > MAX_LOG_BYTES
        {
            let Some(oldest) = self.messages.pop_front() else {
                break;
            };
            self.message_bytes -= oldest.byte_len;
            self.first_index += 1;
        }
        self.message_bytes += message.byte_len;
        self.messages.push_back(WatchedConnectionMessage {
            name,
            message_type,
            request_id,
            direction: message.direction,
            byte_len: message.byte_len,
            expanded: false,
            rendered: None,
            params,
        });
    }
}

struct WatchedConnectionMessage {
    name: SharedString,
    request_id: Option<RequestId>,
    direction: AcpDebugMessageDirection,
    message_type: MessageType,
    byte_len: usize,
    params: Option<serde_json::Value>,
    expanded: bool,
    rendered: Option<Entity<Markdown>>,
}

fn collapsed_params_md(
    params: &serde_json::Value,
    language_registry: &Arc<LanguageRegistry>,
    cx: &mut App,
) -> Entity<Markdown> {
    let params_json = serde_json::to_string(params).unwrap_or_default();
    let mut spaced_out_json = String::with_capacity(params_json.len() + params_json.len() / 4);

    for ch in params_json.chars() {
        match ch {
            '{' => spaced_out_json.push_str("{ "),
            '}' => spaced_out_json.push_str(" }"),
            ':' => spaced_out_json.push_str(": "),
            ',' => spaced_out_json.push_str(", "),
            c => spaced_out_json.push(c),
        }
    }

    let params_md = format!("```json\n{}\n```", spaced_out_json);
    cx.new(|cx| Markdown::new(params_md.into(), Some(language_registry.clone()), None, cx))
}

fn expanded_params_md(
    params: &serde_json::Value,
    language_registry: &Arc<LanguageRegistry>,
    cx: &mut App,
) -> Entity<Markdown> {
    let params_json = serde_json::to_string_pretty(params).unwrap_or_default();
    let params_md = format!("```json\n{}\n```", params_json);
    cx.new(|cx| Markdown::new(params_md.into(), Some(language_registry.clone()), None, cx))
}

enum MessageType {
    Request,
    Response,
    Notification,
    Stderr,
}

impl Display for MessageType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MessageType::Request => write!(f, "Request"),
            MessageType::Response => write!(f, "Response"),
            MessageType::Notification => write!(f, "Notification"),
            MessageType::Stderr => write!(f, "标准错误"),
        }
    }
}

enum AcpToolsEvent {}

impl EventEmitter<AcpToolsEvent> for AcpTools {}

impl Item for AcpTools {
    type Event = AcpToolsEvent;

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> ui::SharedString {
        format!(
            "ACP: {}",
            self.selected_watched_connection()
                .map_or("Disconnected", |connection| connection.agent_id.0.as_ref())
        )
        .into()
    }

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(ui::Icon::new(IconName::Thread))
    }
}

impl Focusable for AcpTools {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for AcpTools {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let has_messages = self
            .selected_watched_connection()
            .is_some_and(|connection| !connection.messages.is_empty());
        let can_restart = matches!(
            self.selected_connection_status(cx),
            Some(status) if status != AgentConnectionStatus::Connecting
        );
        let view = cx.weak_entity();

        v_flex()
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(
                h_flex()
                    .w_full()
                    .px_3()
                    .py_2()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .border_b_1()
                    .border_color(cx.theme().colors().border)
                    .child(
                        DropdownMenu::new(
                            "acp-connection-selector",
                            self.selected_connection_label(),
                            self.connection_menu(window, cx),
                        )
                        .style(DropdownStyle::Subtle)
                        .disabled(self.watched_connections.is_empty()),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                IconButton::new("restart_connection", IconName::RotateCw)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("重新连接"))
                                    .disabled(!can_restart)
                                    .on_click(cx.listener(|this, _, _window, cx| {
                                        this.restart_selected_connection(cx);
                                    })),
                            )
                            .child(
                                CopyButton::new("copy-all-messages", "")
                                    .custom_on_click(move |_, cx| {
                                        cx.stop_propagation();
                                        if let Some(view) = view.upgrade()
                                            && let Some(text) =
                                                view.read(cx).serialize_observed_messages()
                                        {
                                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                                        }
                                    })
                                    .tooltip_label("Copy All Messages")
                                    .disabled(!has_messages),
                            )
                            .child(
                                IconButton::new("clear_messages", IconName::Trash)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("Clear Messages"))
                                    .disabled(!has_messages)
                                    .on_click(cx.listener(|this, _, _window, cx| {
                                        this.clear_messages(cx);
                                    })),
                            ),
                    ),
            )
            .child(match self.selected_watched_connection() {
                Some(connection) => {
                    if connection.messages.is_empty() {
                        h_flex()
                            .size_full()
                            .justify_center()
                            .items_center()
                            .child("No messages recorded yet")
                            .into_any()
                    } else {
                        div()
                            .size_full()
                            .flex_grow_1()
                            .child(
                                list(
                                    connection.list_state.clone(),
                                    cx.processor(Self::render_message),
                                )
                                .with_sizing_behavior(gpui::ListSizingBehavior::Auto)
                                .size_full(),
                            )
                            .vertical_scrollbar_for(&connection.list_state, window, cx)
                            .into_any()
                    }
                }
                None => match self.selected_connection_status(cx) {
                    Some(AgentConnectionStatus::Connecting) => h_flex()
                        .size_full()
                        .justify_center()
                        .items_center()
                        .child(format!(
                            "正在重新连接到 {}",
                            self.selected_connection_label()
                        ))
                        .into_any(),
                    _ => h_flex()
                        .size_full()
                        .justify_center()
                        .items_center()
                        .child("No active connection")
                        .into_any(),
                },
            })
    }
}

pub struct AcpToolsToolbarItemView {
    acp_tools: Option<Entity<AcpTools>>,
}

impl AcpToolsToolbarItemView {
    pub fn new() -> Self {
        Self { acp_tools: None }
    }
}

impl Render for AcpToolsToolbarItemView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let _ = (&self.acp_tools, cx);
        Empty.into_any_element()
    }
}

impl EventEmitter<ToolbarItemEvent> for AcpToolsToolbarItemView {}

impl ToolbarItemView for AcpToolsToolbarItemView {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        if let Some(item) = active_pane_item
            && let Some(acp_tools) = item.downcast::<AcpTools>()
        {
            self.acp_tools = Some(acp_tools);
            cx.notify();
            return ToolbarItemLocation::Hidden;
        }
        if self.acp_tools.take().is_some() {
            cx.notify();
        }
        ToolbarItemLocation::Hidden
    }
}
