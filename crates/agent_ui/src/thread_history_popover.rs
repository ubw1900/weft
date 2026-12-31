use std::sync::Arc;

use chrono::Local;
use collections::HashSet;
use gpui::{
    App, Context, DismissEvent, Entity, Focusable, MouseButton, MouseUpEvent, Pixels, Point,
    Subscription, Task, WeakEntity, Window, anchored, deferred,
};
use picker::{Picker, PickerDelegate};
use project::Project;
use settings::Settings;
use theme_settings::ThemeSettings;
use ui::{
    CommonAnimationExt, ContextMenu, ContextMenuEntry, HighlightedLabel, ListItem,
    ListItemSpacing, prelude::*,
};

use crate::thread_metadata_store::{ThreadId, ThreadMetadata, ThreadMetadataStore};
use crate::threads_archive_view::{
    TimeBucket, format_history_entry_timestamp, fuzzy_match_positions,
};
use crate::ui::ModelSelectorHeader;
use crate::{Agent, AgentPanel, AgentThreadSource};

enum HistoryItem {
    Header(TimeBucket),
    Entry {
        thread: ThreadMetadata,
        highlight_positions: Vec<usize>,
    },
}

pub(crate) struct ThreadHistoryDelegate {
    panel: WeakEntity<AgentPanel>,
    project: Entity<Project>,
    active_thread_id: Option<ThreadId>,
    running_thread_ids: HashSet<ThreadId>,
    items: Vec<HistoryItem>,
    selected_index: usize,
    context_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    _panel_subscription: Option<Subscription>,
}

pub(crate) fn thread_history_picker(
    panel: WeakEntity<AgentPanel>,
    project: Entity<Project>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<Picker<ThreadHistoryDelegate>> {
    let panel_entity = panel.upgrade();
    let (active_thread_id, running_thread_ids) = panel_entity
        .as_ref()
        .map(|panel| {
            let panel = panel.read(cx);
            (panel.active_thread_id(cx), panel.running_thread_ids(cx))
        })
        .unwrap_or_default();
    let delegate = ThreadHistoryDelegate {
        panel,
        project,
        active_thread_id,
        running_thread_ids,
        items: Vec::new(),
        selected_index: 0,
        context_menu: None,
        _panel_subscription: None,
    };
    cx.new(|cx| {
        let mut picker = Picker::list(delegate, window, cx)
            .show_scrollbar(true)
            .initial_width(rems(18.))
            .popover();
        // The panel re-notifies whenever any of its conversations changes, so the spinners track generation live.
        picker.delegate._panel_subscription = panel_entity.map(|panel| {
            cx.observe(&panel, |picker: &mut Picker<ThreadHistoryDelegate>, panel, cx| {
                let running_thread_ids = panel.read(cx).running_thread_ids(cx);
                if picker.delegate.running_thread_ids != running_thread_ids {
                    picker.delegate.running_thread_ids = running_thread_ids;
                    cx.notify();
                }
            })
        });
        picker
    })
}

impl ThreadHistoryDelegate {
    fn project_threads(&self, cx: &App) -> Vec<ThreadMetadata> {
        let store = ThreadMetadataStore::global(cx).read(cx);
        let project = self.project.read(cx);
        let paths = project.worktree_paths(cx);
        let host = project.remote_connection_options(cx);
        let mut threads = store
            .entries()
            .filter(|thread| !thread.archived && !thread.is_draft())
            .filter(|thread| thread.shares_project_root(&paths))
            .filter(|thread| thread.matches_remote_connection(host))
            .cloned()
            .collect::<Vec<_>>();
        threads.sort_by_key(|thread| std::cmp::Reverse(thread.display_time()));
        threads
    }

    fn deploy_context_menu(
        &mut self,
        ix: usize,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        let Some(HistoryItem::Entry { thread, .. }) = self.items.get(ix) else {
            return;
        };
        let thread = thread.clone();
        let is_running = self.running_thread_ids.contains(&thread.thread_id);
        // A shared root makes a thread discoverable, not eligible for bulk deletion.
        let project = self.project.read(cx);
        let paths = project.worktree_paths(cx);
        let workspace_threads = ThreadMetadataStore::global(cx)
            .read(cx)
            .entries_for_path(
                paths.folder_path_list(),
                project.remote_connection_options(cx),
            )
            .filter(|thread| !thread.is_draft())
            .cloned()
            .collect::<Vec<_>>();
        let picker = cx.entity().downgrade();
        let panel = self.panel.clone();

        let menu = ContextMenu::build(window, cx, move |menu, _, _| {
            let delete_threads = move |threads: Vec<ThreadMetadata>| {
                let picker = picker.clone();
                let panel = panel.clone();
                move |window: &mut Window, cx: &mut App| {
                    panel
                        .update(cx, |panel, cx| {
                            panel.confirm_delete_history_threads(threads.clone(), window, cx)
                        })
                        .ok();
                    picker.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
                }
            };
            menu.item(
                ContextMenuEntry::new("删除此对话")
                    .icon(IconName::Trash)
                    .icon_color(Color::Muted)
                    .disabled(is_running)
                    .handler(delete_threads(vec![thread])),
            )
            .item(
                ContextMenuEntry::new("删除当前工作区的全部聊天记录")
                    .icon(IconName::Trash)
                    .icon_color(Color::Muted)
                    .disabled(workspace_threads.is_empty())
                    .handler(delete_threads(workspace_threads)),
            )
        });
        window.focus(&menu.focus_handle(cx), cx);
        let subscription = cx.subscribe_in(
            &menu,
            window,
            |picker, menu, _: &DismissEvent, window, cx| {
                // Return focus to the search field, unless a delete prompt has already taken it.
                if menu.focus_handle(cx).contains_focused(window, cx) {
                    window.focus(&picker.focus_handle(cx), cx);
                }
                picker.delegate.context_menu = None;
                cx.notify();
            },
        );
        self.context_menu = Some((menu, position, subscription));
        cx.notify();
    }
}

impl PickerDelegate for ThreadHistoryDelegate {
    type ListItem = AnyElement;

    fn name() -> &'static str {
        "agent-thread-history"
    }

    fn match_count(&self) -> usize {
        self.items.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(
        &mut self,
        ix: usize,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) {
        self.selected_index = ix;
    }

    fn can_select(&self, ix: usize, _window: &mut Window, _cx: &mut Context<Picker<Self>>) -> bool {
        matches!(self.items.get(ix), Some(HistoryItem::Entry { .. }))
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "搜索对话…".into()
    }

    fn no_matches_text(&self, _window: &mut Window, _cx: &mut App) -> Option<SharedString> {
        Some("暂无历史对话".into())
    }

    fn update_matches(
        &mut self,
        query: String,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let query = query.trim().to_lowercase();
        let today = Local::now().naive_local().date();
        let mut items = Vec::new();
        let mut current_bucket = None;

        for thread in self.project_threads(cx) {
            let Some(highlight_positions) = fuzzy_match_positions(&query, &thread.display_title())
            else {
                continue;
            };
            let bucket = TimeBucket::from_dates(
                today,
                thread
                    .display_time()
                    .with_timezone(&Local)
                    .naive_local()
                    .date(),
            );
            if current_bucket != Some(bucket) {
                current_bucket = Some(bucket);
                items.push(HistoryItem::Header(bucket));
            }
            items.push(HistoryItem::Entry {
                thread,
                highlight_positions,
            });
        }

        // With no query, keep the currently open thread selected so reopening the history shows where the user is.
        let active_index = if query.is_empty() {
            self.active_thread_id.and_then(|active_thread_id| {
                items.iter().position(|item| {
                    matches!(item, HistoryItem::Entry { thread, .. } if thread.thread_id == active_thread_id)
                })
            })
        } else {
            None
        };
        self.selected_index = active_index
            .or_else(|| {
                items
                    .iter()
                    .position(|item| matches!(item, HistoryItem::Entry { .. }))
            })
            .unwrap_or(0);
        self.items = items;
        Task::ready(())
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(HistoryItem::Entry { thread, .. }) = self.items.get(self.selected_index) else {
            return;
        };
        let thread = thread.clone();
        // Related workspaces can include roots that are no longer open or accessible.
        let paths = self.project.read(cx).worktree_paths(cx);
        let work_dirs = (thread.folder_paths() == paths.folder_path_list())
            .then(|| thread.folder_paths().clone());
        self.panel
            .update(cx, |panel, cx| {
                panel.load_agent_thread(
                    Agent::from(thread.agent_id.clone()),
                    thread.thread_id,
                    work_dirs,
                    thread.title(),
                    true,
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                );
            })
            .ok();
        cx.emit(DismissEvent);
    }

    fn dismissed(&mut self, _window: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.emit(DismissEvent);
    }

    // Opening the context menu moves focus out of the search field, which would otherwise dismiss the picker.
    fn has_another_open_menu(&self, _window: &Window, _cx: &App) -> bool {
        self.context_menu.is_some()
    }

    fn render_header(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        let (menu, position, _) = self.context_menu.as_ref()?;
        Some(
            deferred(anchored().position(*position).child(menu.clone()))
                .with_priority(1)
                .into_any_element(),
        )
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        match self.items.get(ix)? {
            HistoryItem::Header(bucket) => {
                Some(ModelSelectorHeader::new(bucket.label(), ix > 0).into_any_element())
            }
            HistoryItem::Entry {
                thread,
                highlight_positions,
            } => {
                // Match the agent panel's message text, which renders at the absolute agent UI font size.
                let title_size = rems(
                    ThemeSettings::get_global(cx).agent_ui_font_size(cx) / window.rem_size(),
                );
                let mut title_color = Color::Default.color(cx);
                let mut timestamp_color = Color::Muted.color(cx);
                if !selected {
                    title_color.l *= 0.95;
                    timestamp_color.l *= 0.95;
                }
                let row = ListItem::new(ix)
                    .inset(true)
                    .spacing(ListItemSpacing::Sparse)
                    .toggle_state(selected)
                    .start_slot(if self.running_thread_ids.contains(&thread.thread_id) {
                        Icon::new(IconName::LoadCircle)
                            .size(IconSize::Small)
                            .color(Color::Muted)
                            .with_rotate_animation(2)
                            .into_any_element()
                    } else {
                        Icon::new(IconName::Thread)
                            .size(IconSize::Small)
                            .color(Color::Muted)
                            .into_any_element()
                    })
                    .child(
                        HighlightedLabel::new(thread.display_title(), highlight_positions.clone())
                            .size(LabelSize::Custom(title_size))
                            .color(Color::Custom(title_color))
                            .truncate(),
                    )
                    .end_slot(
                        Label::new(format_history_entry_timestamp(thread.display_time()))
                            .size(LabelSize::Small)
                            .color(Color::Custom(timestamp_color)),
                    );
                // A right-click on a picker row normally opens the thread, so the row stops the event and shows a menu instead.
                Some(
                    div()
                        .on_mouse_up(
                            MouseButton::Right,
                            cx.listener(move |picker, event: &MouseUpEvent, window, cx| {
                                cx.stop_propagation();
                                picker
                                    .delegate
                                    .deploy_context_menu(ix, event.position, window, cx);
                            }),
                        )
                        .child(row)
                        .into_any_element(),
                )
            }
        }
    }
}
