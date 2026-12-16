use extension_host::{EditorNotification, ExtensionStore};
use gpui::{App, AppContext as _, Context, Entity, EntityId, IntoElement, Render, Window};
use ui::{Tooltip, prelude::*};
use workspace::{HideStatusItem, MultiWorkspace, StatusItemView, Toast, Workspace, item::ItemHandle, notifications::NotificationId};

pub(super) struct ExtensionStatusBar {
    store: Entity<ExtensionStore>,
    project: EntityId,
}

pub(super) fn attach(
    workspace: &Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Option<Entity<ExtensionStatusBar>> {
    if !workspace.project().read(cx).is_local() { return None; }
    let store = ExtensionStore::try_global(cx)?;
    cx.subscribe_in(&store, window, |workspace, _, event: &EditorNotification, window, cx| {
        if let Some(project) = event.project {
            if project != workspace.project().entity_id() { return; }
        } else if !window.is_window_active() || !window.root::<MultiWorkspace>().flatten()
            .is_some_and(|root| root.read(cx).workspace().entity_id() == cx.entity_id()) {
            return;
        }
        if event.error {
            workspace.show_error(event.message.clone(), cx);
        } else {
            workspace.show_toast(
                Toast::new(NotificationId::unique::<ExtensionStatusBar>(), event.message.clone()).autohide(),
                cx,
            );
        }
    }).detach();
    Some(cx.new(|cx| {
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        ExtensionStatusBar { store, project: workspace.project().entity_id() }
    }))
}

impl StatusItemView for ExtensionStatusBar {
    fn set_active_pane_item(&mut self, _: Option<&dyn ItemHandle>, _: &mut Window, _: &mut Context<Self>) {}
    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> { None }
}

impl Render for ExtensionStatusBar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex().gap_2().children(self.store.read(cx).editor_statuses().enumerate().map(|(index, status)| {
            let (icon, color) = if status.connected {
                (IconName::Check, Color::Success)
            } else {
                (IconName::XCircle, Color::Muted)
            };
            h_flex().id(("editor-extension", index)).gap_1()
                .when_some(status.message(self.project), |row, message| {
                    row.child(Label::new(message.to_owned()).size(LabelSize::Small).color(Color::Muted))
                })
                .child(Icon::new(icon).size(IconSize::Small).color(color))
                .child(Label::new(status.label.clone()).size(LabelSize::Small))
                .tooltip(Tooltip::text(status.tooltip.clone()))
        }))
    }
}
