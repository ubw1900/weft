use crate::dock::{Dock, PanelHandle, activate_panel_button, panel_context_menu};
use crate::{ActivityBarSettings, Workspace};
use gpui::{
    Action, AnyElement, Anchor, App, Context, Div, Entity, IntoElement, ParentElement, Pixels,
    Render, SharedString, Stateful, Styled, Subscription, Task, WeakEntity, Window, px,
};
use project::DisableAiSettings;
use settings::{ActivityBarPosition, Settings as _, SettingsStore};
use std::sync::Arc;
use ui::{
    ButtonSize, ContextMenu, CountBadge, Icon, IconButton, IconName, IconSize, PopoverMenu,
    Tooltip, prelude::*, right_click_menu,
};
use util::ResultExt as _;
use zed_actions::agent::OpenModelMonitor;

const DEFAULT_ICON_SIZE: Rems = rems(1.25);

fn on_right(cx: &App) -> bool {
    ActivityBarSettings::get_global(cx).position == ActivityBarPosition::Right
}

fn menu_anchors(top: bool, cx: &App) -> (Anchor, Anchor) {
    match (top, on_right(cx)) {
        (true, false) => (Anchor::TopLeft, Anchor::TopRight),
        (true, true) => (Anchor::TopRight, Anchor::TopLeft),
        (false, false) => (Anchor::BottomLeft, Anchor::BottomRight),
        (false, true) => (Anchor::BottomRight, Anchor::BottomLeft),
    }
}

fn icon_size(window: &Window, cx: &App) -> Pixels {
    ActivityBarSettings::get_global(cx)
        .icon_size
        .map(px)
        .unwrap_or_else(|| DEFAULT_ICON_SIZE.to_pixels(window.rem_size()))
}

fn icon_rems(window: &Window, cx: &App) -> Rems {
    rems(f32::from(icon_size(window, cx)) / f32::from(window.rem_size()))
}

fn button_height(window: &Window, cx: &App) -> Pixels {
    icon_size(window, cx) + px(16.)
}

// Leaves just room for the icon buttons' own horizontal padding plus the bar's border,
// keeping the bar narrower than VS Code's 48px.
pub(crate) fn bar_width(window: &Window, cx: &App) -> Pixels {
    icon_size(window, cx) + px(20.)
}

/// Entries are shown in this order by `Panel::panel_key()` until the user drags
/// them around. Panels not listed come after, in dock order (left dock first).
const DEFAULT_ORDER: [&str; 5] = [
    "ProjectPanel",
    "SearchPanel",
    MODEL_MONITOR_KEY,
    "GitPanel",
    "agent_panel",
];

const MODEL_MONITOR_KEY: &str = "ModelMonitor";

const ORDER_KEY: &str = "activity_bar_order";

/// A vertical bar on the side of the window with one button per left or right
/// dock panel, like the activity bar in VS Code.
pub struct ActivityBar {
    workspace: WeakEntity<Workspace>,
    left_dock: Entity<Dock>,
    right_dock: Entity<Dock>,
    order: Vec<String>,
    _serialization: Task<()>,
    _subscriptions: Vec<Subscription>,
}

#[derive(Clone)]
pub struct DraggedActivityBarEntry {
    key: &'static str,
    icon: IconName,
}

impl Render for DraggedActivityBarEntry {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .p_1()
            .rounded_md()
            .bg(cx.theme().colors().elevated_surface_background)
            .child(Icon::new(self.icon).size(IconSize::Custom(icon_rems(window, cx))))
    }
}

enum ActivityBarEntryKind {
    Panel {
        dock: Entity<Dock>,
        panel_index: usize,
        panel: Arc<dyn PanelHandle>,
    },
    /// Opens the model call monitor window rather than a dock panel.
    ModelMonitor,
}

pub struct ActivityBarEntry {
    kind: ActivityBarEntryKind,
    icon: IconName,
    icon_tooltip: &'static str,
}

impl ActivityBarEntry {
    pub fn key(&self) -> &'static str {
        match &self.kind {
            ActivityBarEntryKind::Panel { panel, .. } => panel.panel_key(),
            ActivityBarEntryKind::ModelMonitor => MODEL_MONITOR_KEY,
        }
    }
}

impl ActivityBar {
    pub fn new(
        workspace: WeakEntity<Workspace>,
        left_dock: Entity<Dock>,
        right_dock: Entity<Dock>,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscriptions = vec![
            cx.observe(&left_dock, |_, _, cx| cx.notify()),
            cx.observe(&right_dock, |_, _, cx| cx.notify()),
            cx.observe_global::<SettingsStore>(|_, cx| cx.notify()),
        ];
        let kvp = db::kvp::KeyValueStore::global(cx);
        cx.spawn(async move |this, cx| {
            let stored_order = cx
                .background_spawn(async move { kvp.read_kvp(ORDER_KEY) })
                .await
                .log_err()
                .flatten()
                .and_then(|json| serde_json::from_str::<Vec<String>>(&json).log_err());
            if let Some(order) = stored_order {
                this.update(cx, |this, cx| {
                    this.order = order;
                    cx.notify();
                })
                .log_err();
            }
        })
        .detach();
        Self {
            workspace,
            left_dock,
            right_dock,
            order: DEFAULT_ORDER.iter().map(|key| key.to_string()).collect(),
            _serialization: Task::ready(()),
            _subscriptions: subscriptions,
        }
    }

    /// Moves the dragged entry to the slot of the entry it was dropped on and
    /// remembers the resulting order across restarts.
    pub fn move_entry(
        &mut self,
        dragged_key: &str,
        target_key: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if dragged_key == target_key {
            return;
        }
        let mut keys: Vec<String> = self
            .entry_keys(window, cx)
            .into_iter()
            .map(str::to_string)
            .collect();
        let (Some(from), Some(to)) = (
            keys.iter().position(|key| key == dragged_key),
            keys.iter().position(|key| key == target_key),
        ) else {
            return;
        };
        let dragged = keys.remove(from);
        keys.insert(to, dragged);
        self.order = keys;
        let json = serde_json::to_string(&self.order).log_err();
        let kvp = db::kvp::KeyValueStore::global(cx);
        self._serialization = cx.background_spawn(async move {
            if let Some(json) = json {
                kvp.write_kvp(ORDER_KEY.to_string(), json).await.log_err();
            }
        });
        cx.notify();
    }

    pub fn entries(&self, window: &Window, cx: &App) -> Vec<ActivityBarEntry> {
        // The agent panel has a dedicated title bar button, so it isn't duplicated here,
        // matching the status bar panel buttons.
        let title_bar_visible = self
            .workspace
            .upgrade()
            .is_some_and(|workspace| workspace.read(cx).titlebar_item().is_some());
        let mut entries = Vec::new();
        for dock in [&self.left_dock, &self.right_dock] {
            for (panel_index, panel) in dock.read(cx).panels().enumerate() {
                if title_bar_visible && panel.is_agent_panel(cx) {
                    continue;
                }
                let Some(icon) = panel.icon(window, cx) else {
                    continue;
                };
                let Some(icon_tooltip) = panel
                    .icon_tooltip(window, cx)
                    .ok_or_else(|| anyhow::anyhow!("无法在没有图标提示的情况下渲染活动栏按钮"))
                    .log_err()
                else {
                    continue;
                };
                entries.push(ActivityBarEntry {
                    kind: ActivityBarEntryKind::Panel {
                        dock: dock.clone(),
                        panel_index,
                        panel: panel.clone(),
                    },
                    icon,
                    icon_tooltip,
                });
            }
        }
        if !DisableAiSettings::get_global(cx).disable_ai {
            entries.push(ActivityBarEntry {
                kind: ActivityBarEntryKind::ModelMonitor,
                icon: IconName::Activity,
                icon_tooltip: "模型调用记录",
            });
        }
        entries.sort_by_key(|entry| {
            self.order
                .iter()
                .position(|key| key == entry.key())
                .unwrap_or(self.order.len())
        });
        entries
    }

    pub fn entry_keys(&self, window: &Window, cx: &App) -> Vec<&'static str> {
        self.entries(window, cx)
            .iter()
            .map(ActivityBarEntry::key)
            .collect()
    }

    fn render_entry(
        &self,
        entry: ActivityBarEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = entry.key();
        let icon = entry.icon;
        let icon_tooltip = entry.icon_tooltip;
        let icon_rems = icon_rems(window, cx);
        let button_height = button_height(window, cx);
        let icon_button = move |is_active: bool| {
            // Include active state in element ID to invalidate the cached
            // tooltip when panel state changes (e.g., via keyboard shortcut)
            IconButton::new((key, is_active as u64), icon)
                .size(ButtonSize::Large)
                .height(button_height.into())
                .icon_size(IconSize::Custom(icon_rems))
                .toggle_state(is_active)
                .tab_index(0isize)
                .aria_label(icon_tooltip)
        };
        let container = self.entry_container(key, icon, cx);

        let (dock, panel_index, panel) = match entry.kind {
            ActivityBarEntryKind::Panel {
                dock,
                panel_index,
                panel,
            } => (dock, panel_index, panel),
            ActivityBarEntryKind::ModelMonitor => {
                return container
                    .child(
                        icon_button(false)
                            .tooltip(move |_window, cx| {
                                Tooltip::for_action(icon_tooltip, &OpenModelMonitor, cx)
                            })
                            .on_click(|_, window, cx| {
                                window.dispatch_action(OpenModelMonitor.boxed_clone(), cx)
                            }),
                    )
                    .into_any_element();
            }
        };

        let (action, tooltip, is_active, focus_handle) = {
            let dock = dock.read(cx);
            let (action, tooltip, is_active) =
                dock.panel_button_action(panel_index, icon_tooltip, window, cx);
            (
                action,
                tooltip,
                is_active,
                dock.panel_button_focus_handle(window, cx),
            )
        };
        let badge_count = panel
            .icon_label(window, cx)
            .and_then(|label| label.parse::<usize>().ok());
        let (menu_anchor, menu_attach) = menu_anchors(true, cx);
        right_click_menu(format!("activity-bar-{key}"))
            .menu(move |window, cx| panel_context_menu(panel.clone(), dock.clone(), window, cx))
            .anchor(menu_anchor)
            .attach(menu_attach)
            .trigger(move |is_menu_open, _window, _cx| {
                container
                    .child(
                        icon_button(is_active)
                            .on_click({
                                let action = action.boxed_clone();
                                move |_, window, cx| {
                                    activate_panel_button(&focus_handle, &*action, window, cx)
                                }
                            })
                            .when(!is_menu_open, |this| {
                                this.tooltip(move |_window, cx| {
                                    Tooltip::for_action(tooltip.clone(), &*action, cx)
                                })
                            }),
                    )
                    .when_some(badge_count, |this, count| {
                        this.child(CountBadge::new(count))
                    })
            })
            .into_any_element()
    }

    /// Wraps an entry so it can be dragged onto another entry to reorder the bar.
    fn entry_container(
        &self,
        key: &'static str,
        icon: IconName,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let position = self
            .order
            .iter()
            .position(|ordered| ordered == key)
            .unwrap_or(self.order.len());
        let drop_indicator_above = move |dragged: &DraggedActivityBarEntry, order: &[String]| {
            order
                .iter()
                .position(|ordered| ordered == dragged.key)
                .is_none_or(|dragged_position| position < dragged_position)
        };
        let order = self.order.clone();
        let on_drop = cx.listener(move |this, dragged: &DraggedActivityBarEntry, window, cx| {
            this.move_entry(dragged.key, key, window, cx);
        });
        div()
            .id(SharedString::from(format!("activity-bar-entry-{key}")))
            .relative()
            .rounded_md()
            .on_drag(DraggedActivityBarEntry { key, icon }, |entry, _, _, cx| {
                cx.new(|_| entry.clone())
            })
            .drag_over::<DraggedActivityBarEntry>(move |style, dragged, _, cx| {
                let colors = cx.theme().colors();
                let style = style
                    .bg(colors.drop_target_background)
                    .border_color(colors.drop_target_border);
                if drop_indicator_above(dragged, &order) {
                    style.border_t_2()
                } else {
                    style.border_b_2()
                }
            })
            .on_drop(on_drop)
    }

    fn render_settings_menu(&self, window: &Window, cx: &App) -> impl IntoElement {
        let (menu_anchor, menu_attach) = menu_anchors(false, cx);
        PopoverMenu::new("activity-bar-settings-menu")
            .trigger_with_tooltip(
                IconButton::new("activity-bar-settings", IconName::ActivitySettings)
                    .size(ButtonSize::Large)
                    .height(button_height(window, cx).into())
                    .icon_size(IconSize::Custom(icon_rems(window, cx)))
                    .tab_index(0isize)
                    .aria_label("管理"),
                Tooltip::text("管理"),
            )
            .menu(|window, cx| {
                ContextMenu::build(window, cx, |menu, _, _| {
                    menu.action("设置", zed_actions::OpenSettings.boxed_clone())
                        .action("打开键位映射文件", zed_actions::OpenKeymapFile.boxed_clone())
                        .action(
                            "主题…",
                            zed_actions::theme_selector::Toggle::default().boxed_clone(),
                        )
                        .action(
                            "图标主题…",
                            zed_actions::icon_theme_selector::Toggle::default().boxed_clone(),
                        )
                        .action("扩展", zed_actions::Extensions::default().boxed_clone())
                })
                .into()
            })
            .anchor(menu_anchor)
            .attach(menu_attach)
    }
}

impl Render for ActivityBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let bar = v_flex()
            .id("activity-bar")
            .flex_none()
            .w(bar_width(window, cx))
            .h_full()
            .items_center()
            .gap_3()
            .py_1()
            .bg(colors.activity_bar_background)
            .map(|bar| {
                if on_right(cx) {
                    bar.border_l_1()
                } else {
                    bar.border_r_1()
                }
            })
            .border_color(colors.border);
        let mut buttons = Vec::new();
        for entry in self.entries(window, cx) {
            buttons.push(self.render_entry(entry, window, cx));
        }
        bar.children(buttons)
            .child(div().flex_1())
            .child(self.render_settings_menu(window, cx))
    }
}
