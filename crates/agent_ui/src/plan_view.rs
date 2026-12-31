//! Plan mode UI: the `.plan.md` tab (`PlanView`), the plan card shown for
//! `create_plan` tool calls, and the Build action that executes a plan.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use acp_thread::{AgentThreadEntry, MentionUri, ThreadStatus, ToolCall, ToolCallStatus};
use agent::plan_document::{PlanDocument, PlanTodo, PlanTodoStatus, plan_items};
use agent::{AgentTool as _, CreatePlanTool, TodoUpdate, UpdateTodosTool, UpdateTodosToolInput};
use agent_client_protocol::v2::schema as acp_v2;
use agent_settings::{AgentProfileId, builtin_profiles};
use editor::Editor;
use fs::Fs;
use futures::StreamExt as _;
use gpui::{
    Animation, AnimationExt as _, AnyElement, App, ClickEvent, Entity, EventEmitter, FocusHandle,
    Focusable, SharedString, Subscription, Task, TaskExt as _, WeakEntity, Window,
};
use markdown::{Markdown, MarkdownElement, MarkdownOptions};
use settings::Settings as _;
use theme_settings::ThemeSettings;
use ui::{
    ButtonLike, ContextMenu, Divider, IconPosition, KeyBinding, PopoverMenu, Tooltip, prelude::*,
    utils::WithRemSize,
};
use util::ResultExt as _;
use util::paths::PathStyle;
use workspace::{Workspace, item::Item};

use crate::{AgentPanel, BuildPlan, collaboration_view};
use crate::conversation_view::{ThreadView, open_link, tool_status_icon};
use crate::model_draft::ModelDraft;
use crate::model_selector_popover::ModelSelectorPopover;
use crate::thread_metadata_store::ThreadMetadataStore;

/// The plan body's text size: one rem inside the plan tab.
const BODY_LABEL_SIZE: LabelSize = LabelSize::Custom(gpui::rems(1.));

/// Opens the plan at `path` in a tab, reusing an existing tab for the same file.
/// A model chosen in `model_selector` reaches the source thread on Build.
pub(crate) fn open_plan(
    path: PathBuf,
    thread_view: WeakEntity<ThreadView>,
    model_selector: Option<Entity<ModelSelectorPopover>>,
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(workspace) = workspace.upgrade() else {
        return;
    };
    let weak_workspace = workspace.downgrade();
    workspace.update(cx, |workspace, cx| {
        let existing = workspace
            .items_of_type::<PlanView>(cx)
            .find(|view| view.read(cx).path == path);
        if let Some(existing) = existing {
            if let Some(view) = thread_view.upgrade() {
                existing.update(cx, |plan, cx| plan.observe_thread(&view, cx));
            }
            workspace.activate_item(&existing, true, true, window, cx);
            return;
        }
        let view = cx.new(|cx| {
            PlanView::new(path, thread_view, model_selector, weak_workspace, cx)
        });
        workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
    });
}

/// The plan path and name when `message` is a Build request sent by `build_plan`.
pub(crate) fn plan_build_request(message: &acp_thread::UserMessage) -> Option<(PathBuf, String)> {
    message
        .content
        .source_blocks()
        .iter()
        .find_map(|block| match block {
            acp_v2::ContentBlock::Resource(resource) => match &resource.resource {
                acp_v2::EmbeddedResourceResource::TextResourceContents(contents) => {
                    match MentionUri::parse(&contents.uri, PathStyle::local()).ok()? {
                        MentionUri::Plan { abs_path, name } => Some((abs_path, name)),
                        _ => None,
                    }
                }
                _ => None,
            },
            _ => None,
        })
}


/// The message that asks the agent to execute an approved plan.
fn build_message(path: &Path, document: &PlanDocument) -> (String, agent::ApprovedPlan) {
    let mut message = format!("按照已确认的计划开始实施。计划文件：`{}`", path.display());
    let todos = &document.frontmatter.todos;
    if !todos.is_empty() {
        message.push_str(
            "\n\n计划中的待办已经创建，不要重新创建。用 `update_todos`（merge: true）跟踪进度：\
             把它和开始下一项待办的工具调用放在同一次回复里，一次调用同时把完成的待办标为 completed、\
             下一项标为 in_progress，直到全部待办完成。",
        );
    }
    message.push_str("\n\n");
    let approval = agent::ApprovedPlan {
        body_start: message.len(),
        has_todos: !todos.is_empty(),
        finished: document.todos_finished(),
    };
    message.push_str(document.body.trim());
    if !todos.is_empty() {
        message.push_str("\n\n待办：");
        for todo in todos {
            message.push_str(&format!("\n- `{}`：{}", todo.id, todo.content));
        }
    }
    (message, approval)
}

/// What an `update_todos` call changed, as Cursor words it: started first, then
/// completed, added and cancelled. `todos` is the list after the update; the
/// to-do's text is shown when a single one changed.
fn todo_update_summary(
    updates: &[TodoUpdate],
    todos: &[PlanTodo],
) -> (PlanTodoStatus, String, Option<String>) {
    for status in [
        PlanTodoStatus::InProgress,
        PlanTodoStatus::Completed,
        PlanTodoStatus::Pending,
        PlanTodoStatus::Cancelled,
    ] {
        let changed = updates
            .iter()
            .filter(|update| update.status == status)
            .collect::<Vec<_>>();
        let Some(first) = changed.first() else {
            continue;
        };
        let count = changed.len();
        let action = match (status, count) {
            (PlanTodoStatus::Completed, _) => {
                let done = todos
                    .iter()
                    .filter(|todo| todo.status == PlanTodoStatus::Completed)
                    .count();
                format!("已完成 {done} / {}", todos.len())
            }
            (PlanTodoStatus::InProgress, 1) => "开始待办".into(),
            (PlanTodoStatus::InProgress, _) => format!("开始 {count} 个待办"),
            (PlanTodoStatus::Pending, 1) => "添加待办".into(),
            (PlanTodoStatus::Pending, _) => format!("添加 {count} 个待办"),
            (PlanTodoStatus::Cancelled, 1) => "取消待办".into(),
            (PlanTodoStatus::Cancelled, _) => format!("取消 {count} 个待办"),
        };
        let detail = (count == 1)
            .then(|| todos.iter().find(|todo| todo.id == first.id))
            .flatten()
            .map(|todo| todo.content.clone());
        return (status, action, detail);
    }
    (PlanTodoStatus::Pending, "更新待办".into(), None)
}

impl ThreadView {
    /// Switches this thread to the Agent profile, with the model chosen in
    /// `model_draft` or else its current one, and sends the plan at `path` for
    /// execution.
    fn plan_thread(&self, cx: &App) -> Option<Entity<agent::Thread>> {
        self.as_native_thread(cx).or_else(|| agent::antigravity_tool_thread(self.thread.read(cx)))
    }

    pub(crate) fn build_plan(
        &mut self,
        path: PathBuf,
        model_draft: Option<Entity<ModelDraft>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(reason) = self.mode_switch_blocker(cx) {
            self.handle_thread_error(anyhow::anyhow!("无法执行计划：{reason}"), cx);
            return;
        }
        if self.pending_plan_build.is_some() || self.is_building_plan(&path, cx) {
            return;
        }
        let Some(thread) = self.plan_thread(cx) else {
            return;
        };
        if self.as_native_connection(cx).is_none()
            && thread.read(cx).current_plan_path().as_deref() != Some(path.as_path())
        {
            self.handle_thread_error(anyhow::anyhow!("只能执行当前 Antigravity 会话最近创建的计划"), cx);
            return;
        }
        self.pending_plan_build = Some(path.clone());
        cx.notify();
        let guard = cx.new(|_| ());
        cx.observe_release(&guard, |this, _, cx| {
            this.pending_plan_build = None;
            cx.notify();
        })
        .detach();
        let fs = <dyn Fs>::global(cx);
        cx.spawn_in(window, async move |this, cx| {
            let document = PlanDocument::parse(&fs.load(&path).await?)?;
            this.update_in(cx, |this, window, cx| {
                if let Some(reason) = this.mode_switch_blocker(cx) {
                    this.handle_thread_error(anyhow::anyhow!("无法执行计划：{reason}"), cx);
                    return;
                }
                if collaboration_view::enabled(this, cx) {
                    this.disable_team(window, cx);
                }
                let previous_id = thread.read(cx).selected_model_id();
                let previous_model = thread.read(cx).model().cloned();
                let previous_antigravity = thread.read(cx).antigravity_model().map(str::to_owned);
                if let Some(connection) = this.as_native_connection(cx) {
                    let write = AgentProfileId(builtin_profiles::WRITE.into());
                    thread.update(cx, |thread, cx| {
                        // Switching profiles may otherwise replace the selected model.
                        thread.set_profile(write, cx);
                        if let Some(model) = &previous_model {
                            thread.set_model(model.clone(), cx);
                        } else if let Some(model) = previous_antigravity && thread.antigravity_model().is_none() {
                            thread.set_antigravity_model(model, cx);
                        }
                        thread.save_default_profile(cx);
                    });
                    if let Some(model_draft) = &model_draft {
                        this.apply_model_draft(model_draft, cx);
                    }
                    connection.notify_model_selection_changed(cx);
                } else {
                    this.thread.update(cx, |thread, cx| thread.set_plan_mode(false, cx));
                }

                // Show the plan's to-dos right away; `update_todos` takes over from here.
                this.thread.update(cx, |thread, cx| {
                    thread.upsert_plan_items(plan_items(&document.frontmatter.todos), None, cx)
                });

                // The UI shows this as a compact Build card; the model reads the
                // mention's content as the instruction.
                let name = document.frontmatter.name.as_str();
                let uri = MentionUri::Plan {
                    abs_path: path.clone(),
                    name: if name.is_empty() { document.title() } else { name }.to_string(),
                };
                let (message, approval) = build_message(&path, &document);
                let mut meta = acp_v2::Meta::from_iter([(
                    agent::APPROVED_PLAN_META.into(),
                    serde_json::json!(approval),
                )]);
                let resource = acp_v2::EmbeddedResource::new(
                    acp_v2::EmbeddedResourceResource::TextResourceContents(
                        acp_v2::TextResourceContents::new(
                            message,
                            uri.to_uri().to_string(),
                        ),
                    ),
                );
                if let (Some(before), Some(after)) = (previous_id, thread.read(cx).selected_model_id())
                    && before != after
                {
                    meta.insert(
                        agent::PLAN_BUILD_MODEL_META.into(),
                        after.as_str().into(),
                    );
                }
                let resource = resource.meta(meta);
                let contents = cx.spawn(async move |_, _| {
                    let _guard = guard;
                    Ok(Some((vec![acp_v2::ContentBlock::Resource(resource)], Vec::new())))
                });
                this.send_content(contents, false, window, cx);
            })
        })
        .detach_and_log_err(cx);
    }

    /// A Build request renders as a compact card naming the plan instead of the
    /// instruction text the model receives; progress shows in the plan bar.
    pub(crate) fn render_plan_build_message(
        &self,
        entry_ix: usize,
        message: &acp_thread::UserMessage,
        cx: &Context<Self>,
    ) -> AnyElement {
        let Some((path, name)) = plan_build_request(message) else {
            return gpui::Empty.into_any_element();
        };

        v_flex()
            .px_3()
            .pt_3()
            .pb_2()
            .w_full()
            .child(
                v_flex()
                    .w_full()
                    .rounded(px(14.))
                    .border_1()
                    .border_color(Self::card_border_color(cx))
                    .bg(Self::chat_surface_bg(cx))
                    .overflow_hidden()
                    .child(
                        h_flex()
                            .px_3()
                            .py_2()
                            .gap_2()
                            .child(
                                Label::new("执行")
                                    .weight(gpui::FontWeight::MEDIUM)
                                    .color(Color::Muted),
                            )
                            .child(
                                h_flex()
                                    .id(("plan-build-open", entry_ix))
                                    .min_w_0()
                                    .gap_1()
                                    .cursor_pointer()
                                    .child(
                                        Icon::new(IconName::PlanMode)
                                            .size(IconSize::Small)
                                            .color(Color::Warning),
                                    )
                                    .child(Label::new(name).truncate())
                                    .tooltip(Tooltip::text("打开计划"))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let model_selector =
                                            this.new_model_selector_popover(window, cx);
                                        open_plan(
                                            path.clone(),
                                            cx.weak_entity(),
                                            model_selector,
                                            &this.workspace,
                                            window,
                                            cx,
                                        );
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }

    pub(crate) fn is_plan_tool_call(tool_call: &ToolCall) -> bool {
        tool_call
            .tool_name
            .as_ref()
            .is_some_and(|name| name.as_ref() == CreatePlanTool::NAME)
    }

    pub(crate) fn is_completed_plan_tool_call(tool_call: &ToolCall) -> bool {
        Self::is_plan_tool_call(tool_call)
            && tool_call.status() == ToolCallStatus::Completed
            && Self::plan_path(tool_call).is_some()
    }

    pub(crate) fn is_todo_tool_call(tool_call: &ToolCall) -> bool {
        tool_call
            .tool_name
            .as_ref()
            .is_some_and(|name| name.as_ref() == UpdateTodosTool::NAME)
    }

    /// An `update_todos` call renders as one line naming the change; the list
    /// itself lives in the Build card and the plan bar.
    pub(crate) fn render_todo_update(&self, tool_call: &ToolCall, running: bool) -> AnyElement {
        let (icon, color, action, detail) = match tool_call.status() {
            ToolCallStatus::Pending | ToolCallStatus::InProgress => (
                IconName::LoadCircle,
                Color::Muted,
                "正在更新待办".to_string(),
                None,
            ),
            ToolCallStatus::Completed => {
                let input = tool_call
                    .raw_input
                    .clone()
                    .and_then(|input| serde_json::from_value::<UpdateTodosToolInput>(input).ok());
                let todos: Vec<PlanTodo> = tool_call
                    .raw_output
                    .as_ref()
                    .and_then(|output| serde_json::from_value(output.get("todos")?.clone()).ok())
                    .unwrap_or_default();
                let (status, action, detail) = todo_update_summary(
                    input.as_ref().map_or(&[][..], |input| &input.todos[..]),
                    &todos,
                );
                let (icon, color) = match status {
                    PlanTodoStatus::Pending => (IconName::TodoPending, Color::Muted),
                    PlanTodoStatus::InProgress => (IconName::TodoProgress, Color::Accent),
                    PlanTodoStatus::Completed => (IconName::TodoComplete, Color::Success),
                    PlanTodoStatus::Cancelled => (IconName::Close, Color::Muted),
                };
                (icon, color, action, detail)
            }
            _ => (IconName::Close, Color::Error, "更新待办失败".to_string(), None),
        };
        let settled = (!running).then(|| Icon::new(icon).color(color));

        h_flex()
            .py_1()
            .gap_1p5()
            .min_w_0()
            .child(tool_status_icon(running, IconSize::Small, settled))
            .child(Label::new(action).color(Color::Muted))
            .when_some(detail, |this, detail| this.child(Label::new(detail).truncate()))
            .into_any_element()
    }

    fn plan_path(tool_call: &ToolCall) -> Option<PathBuf> {
        tool_call
            .raw_output
            .as_ref()
            .and_then(|output| output.get("path")?.as_str())
            .map(PathBuf::from)
    }

    /// The plan call still awaiting review: the latest one since the last user message.
    fn pending_plan<'a>(&self, cx: &'a App) -> Option<&'a ToolCall> {
        let thread = self.thread.read(cx);
        if thread.status() != ThreadStatus::Idle
            || agent::antigravity_tool_thread(thread).is_some_and(|tools| !tools.read(cx).external_plan_pending())
        {
            return None;
        }
        thread
            .entries()
            .iter()
            .rev()
            .take_while(|entry| !matches!(entry, AgentThreadEntry::UserMessage(_)))
            .find_map(|entry| match entry {
                AgentThreadEntry::ToolCall(call) if Self::is_plan_tool_call(call) => Some(call),
                _ => None,
            })
    }

    /// The Build shortcut only applies to an empty composer, so it never replaces
    /// sending or editing a message.
    pub(crate) fn can_build_pending_plan(&self, window: &Window, cx: &App) -> bool {
        (self.focus_handle.is_focused(window)
            || self.message_editor.focus_handle(cx).is_focused(window))
            && self.mode_switch_blocker(cx).is_none()
            && self.message_editor.read(cx).is_empty(cx)
            && self.pending_plan(cx).and_then(Self::plan_path).is_some()
    }

    pub(crate) fn build_pending_plan(
        &mut self,
        _: &BuildPlan,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The key context is from the last render; the state may have changed since.
        if !self.can_build_pending_plan(window, cx) {
            cx.propagate();
            return;
        }
        if let Some(path) = self.pending_plan(cx).and_then(Self::plan_path) {
            self.build_plan(path, None, window, cx);
        }
    }

    fn is_building_plan(&self, path: &Path, cx: &App) -> bool {
        if self.pending_plan_build.as_deref() == Some(path) {
            return true;
        }
        let thread = self.thread.read(cx);
        if thread.status() == ThreadStatus::Idle {
            return false;
        }
        let Some(native) = self.plan_thread(cx) else {
            return false;
        };
        let Some((build_path, follow_up)) = native.read(cx).building_plan_path() else {
            return false;
        };
        build_path == path
            && (!follow_up || thread.plan().is_some_and(|plan| plan.stats().pending > 0))
    }

    fn render_build_button(
        &self,
        tool_call: &ToolCall,
        path: PathBuf,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let is_pending = self
            .pending_plan(cx)
            .is_some_and(|pending| pending.id == tool_call.id);
        build_button(
            &tool_call.id.0,
            is_pending.then(|| self.message_editor.focus_handle(cx)),
            self.mode_switch_blocker(cx).is_some(),
            self.is_building_plan(&path, cx),
            "切换到 Agent 模式，用当前模型执行计划",
            cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.build_plan(path.clone(), None, window, cx);
            }),
            cx,
        )
    }

    /// The card shown in the conversation for a `create_plan` tool call.
    pub(crate) fn render_plan_card(
        &self,
        tool_call: &ToolCall,
        running: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let input = tool_call.raw_input.as_ref();
        let path = Self::plan_path(tool_call);
        let failed = matches!(
            tool_call.status(),
            ToolCallStatus::Failed | ToolCallStatus::Canceled | ToolCallStatus::Rejected
        );

        let title = tool_call
            .raw_output
            .as_ref()
            .and_then(|output| output.get("name")?.as_str())
            .or_else(|| input.and_then(|input| input.get("name")?.as_str()))
            .unwrap_or("计划");
        let overview = input
            .and_then(|input| input.get("overview")?.as_str())
            .filter(|overview| !overview.is_empty());
        let status_label = if failed {
            "计划生成失败"
        } else if path.is_none() {
            "正在生成计划…"
        } else {
            "已创建计划"
        };

        v_flex()
            .id(SharedString::from(format!("plan-card-{}", tool_call.id.0)))
            .my_1()
            .p_3()
            .rounded(px(14.))
            .border_1()
            .border_color(Self::card_border_color(cx))
            .bg(cx.theme().colors().editor_background)
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Label::new(status_label)
                            .color(if failed { Color::Error } else { Color::Muted }),
                    )
                    .child(tool_status_icon(running, IconSize::Small, None)),
            )
            .child(
                Label::new(title.to_owned())
                    .weight(gpui::FontWeight::SEMIBOLD)
                    .truncate(),
            )
            .when_some(overview, |this, overview| {
                this.child(div().mt_2().child(Label::new(overview.to_owned())))
            })
            .when_some(path, |this, path| {
                this.child(
                    h_flex()
                        .mt_3()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new(
                                SharedString::from(format!("open-plan-{}", tool_call.id.0)),
                                "查看计划",
                            )
                            .size(ButtonSize::Medium)
                            .color(Color::Muted)
                            .on_click(cx.listener({
                                let path = path.clone();
                                move |this, _, window, cx| {
                                    let model_selector =
                                        this.new_model_selector_popover(window, cx);
                                    open_plan(
                                        path.clone(),
                                        cx.weak_entity(),
                                        model_selector,
                                        &this.workspace,
                                        window,
                                        cx,
                                    );
                                }
                            })),
                        )
                        .child(self.render_build_button(tool_call, path, cx)),
                )
            })
            .into_any_element()
    }
}

/// Background and text colors of Cursor's Build button: deep orange with white text on light
/// themes, pastel orange with dark text on dark themes. The theme's warning color is too olive.
fn build_button_colors(cx: &App) -> (gpui::Hsla, gpui::Hsla) {
    if cx.theme().appearance().is_light() {
        (gpui::hsla(34. / 360., 0.65, 0.47, 1.), gpui::white())
    } else {
        (gpui::hsla(30. / 360., 0.75, 0.64, 1.), gpui::black().opacity(0.85))
    }
}

/// The solid Build button shared by the plan card and the plan tab.
fn build_button(
    id: &str,
    shortcut_focus: Option<FocusHandle>,
    disabled: bool,
    loading: bool,
    tooltip: &'static str,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let (bg, text) = build_button_colors(cx);
    let text_color = Color::Custom(text);
    let button_id = SharedString::from(format!("build-plan-{id}"));

    h_flex()
        .flex_none()
        .rounded_md()
        .bg(bg)
        .when(disabled && !loading, |this| this.opacity(0.5))
        .when(!disabled && !loading, |this| this.hover(|style| style.opacity(0.9)))
        .child(
            ButtonLike::new(button_id.clone())
                .size(ButtonSize::Large)
                .style(ButtonStyle::Transparent)
                .disabled(disabled || loading)
                .aria_label(if loading { "执行中" } else { "执行" })
                .tooltip(Tooltip::text(tooltip))
                .on_click(on_click)
                .child(
                    h_flex()
                        .gap_1()
                        .px_3()
                        .child(
                            Label::new(if loading { "执行中" } else { "执行" })
                                .size(LabelSize::Large)
                                .color(text_color),
                        )
                        .when(loading, |this| {
                            this.child(build_spinner(gpui::ElementId::Name(button_id), cx))
                        })
                        .when(!loading, |this| {
                            this.children(
                                shortcut_focus.map(|focus_handle| BuildShortcut { focus_handle }),
                            )
                        }),
                ),
        )
        .into_any_element()
}

fn build_spinner(button_id: gpui::ElementId, cx: &App) -> impl IntoElement {
    // Cursor 3.12.17 uses a CSS border ring here, not an icon glyph. The breadcrumb
    // overrides its colors with editor-background alpha 0.3 and 0.8 for the bottom border.
    let color = cx.theme().colors().editor_background;
    div().size(px(12.)).flex_none().with_animation(
        (button_id, "loading"),
        Animation::new(Duration::from_secs(1)).repeat(),
        move |this, progress| {
            this.child(
                gpui::canvas(
                    |_, _, _| {},
                    move |bounds, _, window, _| {
                        let center = bounds.center();
                        let radius = px(5.);
                        let start_angle =
                            progress * std::f32::consts::TAU + std::f32::consts::FRAC_PI_4;
                        let end_angle = start_angle + std::f32::consts::FRAC_PI_2;
                        let start = gpui::point(
                            center.x + radius * start_angle.cos(),
                            center.y + radius * start_angle.sin(),
                        );
                        let end = gpui::point(
                            center.x + radius * end_angle.cos(),
                            center.y + radius * end_angle.sin(),
                        );
                        for (from, to, large_arc, color) in [
                            (start, end, false, color.opacity(0.8)),
                            (end, start, true, color.opacity(0.3)),
                        ] {
                            let mut builder = gpui::PathBuilder::stroke(px(2.));
                            builder.move_to(from);
                            builder.arc_to(
                                gpui::point(radius, radius),
                                px(0.),
                                large_arc,
                                true,
                                to,
                            );
                            if let Some(path) = builder.build().log_err() {
                                window.paint_path(path, color);
                            }
                        }
                    },
                )
                .size_full(),
            )
        },
    )
}

/// The Build shortcut as Cursor writes it, e.g. `Ctrl+⏎`.
#[derive(IntoElement)]
struct BuildShortcut {
    focus_handle: FocusHandle,
}

impl RenderOnce for BuildShortcut {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = Color::Custom(build_button_colors(cx).1.opacity(0.75));
        let text = KeyBinding::for_action_in(&BuildPlan, &self.focus_handle, cx)
            .keyboard_shortcut_text(window, cx)
            .unwrap_or_default()
            .replace('-', "+");
        let (text, is_enter) = match text.strip_suffix("Enter") {
            Some(modifiers) => (modifiers.to_string(), true),
            None => (text, false),
        };
        h_flex()
            .child(Label::new(text).size(LabelSize::Large).color(color))
            .when(is_enter, |this| {
                this.child(Icon::new(IconName::Return).size(IconSize::Medium).color(color))
            })
    }
}

pub struct PlanView {
    path: PathBuf,
    fs: Arc<dyn Fs>,
    workspace: WeakEntity<Workspace>,
    document: Option<PlanDocument>,
    error: Option<SharedString>,
    markdown: Entity<Markdown>,
    /// The thread that created the plan; Build runs there.
    thread_view: WeakEntity<ThreadView>,
    model_selector: Option<Entity<ModelSelectorPopover>>,
    new_todo_editor: Option<Entity<Editor>>,
    focus_handle: FocusHandle,
    pending_build: Option<Subscription>,
    _thread_subscription: Option<Subscription>,
    /// The Build shortcut resolves against the previous frame, so the first render needs a repaint.
    has_rendered: bool,
    _watch_task: Task<()>,
}

impl PlanView {
    fn new(
        path: PathBuf,
        thread_view: WeakEntity<ThreadView>,
        model_selector: Option<Entity<ModelSelectorPopover>>,
        workspace: WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        let fs = <dyn Fs>::global(cx);
        let focus_handle = cx.focus_handle();
        let thread_subscription = thread_view
            .upgrade()
            .map(|thread_view| cx.observe(&thread_view, |_, _, cx| cx.notify()));

        let watch_task = cx.spawn({
            let fs = fs.clone();
            let path = path.clone();
            async move |this, cx| {
                let watched_dir = path.parent().unwrap_or(&path).to_path_buf();
                let (mut events, _watcher) =
                    fs.watch(&watched_dir, Duration::from_millis(100)).await;
                Self::reload(&this, &fs, &path, cx).await;
                while let Some(events) = events.next().await {
                    if events
                        .iter()
                        .any(|event| event.path.file_name() == path.file_name())
                    {
                        Self::reload(&this, &fs, &path, cx).await;
                    }
                }
            }
        });

        Self {
            path,
            fs,
            workspace,
            document: None,
            error: None,
            markdown: cx.new(|cx| {
                Markdown::new_with_options(
                    SharedString::default(),
                    None,
                    None,
                    MarkdownOptions {
                        render_mermaid_diagrams: true,
                        ..Default::default()
                    },
                    cx,
                )
            }),
            thread_view,
            model_selector,
            new_todo_editor: None,
            focus_handle,
            pending_build: None,
            _thread_subscription: thread_subscription,
            has_rendered: false,
            _watch_task: watch_task,
        }
    }

    async fn reload(
        this: &WeakEntity<Self>,
        fs: &Arc<dyn Fs>,
        path: &Path,
        cx: &mut gpui::AsyncApp,
    ) {
        let result = match fs.load(path).await {
            Ok(text) => PlanDocument::parse(&text),
            Err(error) => Err(error),
        };
        this.update(cx, |this, cx| {
            match result {
                Ok(document) => {
                    this.markdown.update(cx, |markdown, cx| {
                        if markdown.source().as_ref() != document.body {
                            markdown.replace(document.body.clone(), cx);
                        }
                    });
                    this.document = Some(document);
                    this.error = None;
                }
                Err(error) => this.error = Some(format!("无法读取计划：{error}").into()),
            }
            cx.notify();
        })
        .ok();
    }

    /// Applies `update` to the plan's to-dos and writes the file back.
    fn update_todos(&mut self, cx: &mut Context<Self>, update: impl FnOnce(&mut Vec<PlanTodo>)) {
        let Some(document) = self.document.as_mut() else {
            return;
        };
        update(&mut document.frontmatter.todos);
        if document.todos_finished()
            && let Some(view) = self.thread_view.upgrade()
            && let Some(thread) = view.read(cx).plan_thread(cx)
        {
            thread.update(cx, |thread, cx| thread.finish_approved_plan(&self.path, cx));
        }
        cx.notify();
        let Some(text) = document.to_markdown().log_err() else {
            return;
        };
        let fs = self.fs.clone();
        let path = self.path.clone();
        cx.background_spawn(async move { fs.atomic_write(path, text).await })
            .detach_and_log_err(cx);
    }

    fn show_new_todo_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("描述新的待办，按 Enter 添加", window, cx);
            editor.set_text_style_refinement(gpui::TextStyleRefinement {
                font_size: Some(gpui::rems(1.).into()),
                ..Default::default()
            });
            editor
        });
        editor.focus_handle(cx).focus(window, cx);
        self.new_todo_editor = Some(editor);
        cx.notify();
    }

    fn confirm_new_todo(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.new_todo_editor.take() else {
            return;
        };
        let content = editor.read(cx).text(cx).trim().to_string();
        if !content.is_empty() {
            self.update_todos(cx, |todos| {
                let id = (todos.len() + 1..)
                    .map(|n| format!("todo-{n}"))
                    .find(|id| todos.iter().all(|todo| &todo.id != id))
                    .unwrap_or_default();
                todos.push(PlanTodo {
                    id,
                    content,
                    status: PlanTodoStatus::Pending,
                });
            });
        }
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn cancel_new_todo(&mut self, _: &menu::Cancel, window: &mut Window, cx: &mut Context<Self>) {
        self.new_todo_editor = None;
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn session_id(&self) -> Option<acp_v2::SessionId> {
        self.document
            .as_ref()?
            .frontmatter
            .session_id
            .clone()
            .map(acp_v2::SessionId::new)
    }

    fn build(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_build(cx) {
            return;
        }
        let Some(session_id) = self.session_id() else {
            return;
        };
        let Some(panel) = self
            .workspace
            .update(cx, |workspace, cx| workspace.focus_panel::<AgentPanel>(window, cx))
            .ok()
            .flatten()
        else {
            return;
        };
        panel.update(cx, |panel, cx| {
            panel.open_thread(session_id.clone(), None, None, window, cx)
        });
        let path = self.path.clone();
        let model_draft = self
            .model_selector
            .as_ref()
            .and_then(|selector| selector.read(cx).draft());
        if let Some(thread_view) = self.thread_view.upgrade() {
            thread_view.update(cx, |view, cx| view.build_plan(path, model_draft, window, cx));
            return;
        }
        if let Some(thread_view) = try_build(&panel, &session_id, &path, &model_draft, window, cx) {
            self.observe_thread(&thread_view, cx);
            return;
        }
        // The source thread was closed and loads asynchronously; build once the panel shows it.
        self.pending_build = Some(cx.observe_in(&panel, window, move |this, panel, window, cx| {
            if let Some(thread_view) = try_build(&panel, &session_id, &path, &model_draft, window, cx) {
                this.pending_build = None;
                this.observe_thread(&thread_view, cx);
            }
        }));
        cx.notify();
    }

    fn observe_thread(&mut self, thread_view: &Entity<ThreadView>, cx: &mut Context<Self>) {
        self.thread_view = thread_view.downgrade();
        self._thread_subscription = Some(cx.observe(thread_view, |_, _, cx| cx.notify()));
        cx.notify();
    }

    fn open_source_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session_id) = self.session_id() else {
            return;
        };
        if let Some(panel) = self
            .workspace
            .update(cx, |workspace, cx| workspace.focus_panel::<AgentPanel>(window, cx))
            .ok()
            .flatten()
        {
            panel.update(cx, |panel, cx| panel.open_thread(session_id, None, None, window, cx));
        }
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let file_name = self
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let can_build = self.can_build(cx);
        let this = cx.weak_entity();

        h_flex()
            .w_full()
            .px_3()
            .py_1p5()
            .gap_2()
            .justify_between()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                h_flex()
                    .min_w_0()
                    .gap_1()
                    .child(Label::new("计划").size(LabelSize::Small).color(Color::Muted))
                    .child(
                        Icon::new(IconName::ChevronRight)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        Icon::new(IconName::PlanMode)
                            .size(IconSize::Small)
                            .color(Color::Warning),
                    )
                    .child(
                        Label::new(file_name)
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    ),
            )
            .child(
                h_flex()
                    .flex_none()
                    .gap_1()
                    .children(self.model_selector.clone())
                    .child(build_button(
                        "tab",
                        can_build.then(|| self.focus_handle.clone()),
                        !can_build,
                        self.is_building(cx),
                        "在来源对话中切换到 Agent 模式并执行计划",
                        cx.listener(|this, _: &ClickEvent, window, cx| this.build(window, cx)),
                        cx,
                    ))
                    .child(
                        PopoverMenu::new("plan-menu")
                            .trigger(
                                IconButton::new("plan-menu-trigger", IconName::Ellipsis)
                                    .icon_size(IconSize::Small)
                                    .icon_color(Color::Muted)
                                    .aria_label("更多选项"),
                            )
                            .anchor(gpui::Anchor::TopRight)
                            .attach(gpui::Anchor::BottomRight)
                            .menu(move |window, cx| {
                                let this = this.clone();
                                Some(ContextMenu::build(window, cx, move |menu, _, _| {
                                    menu.header("编辑器模式")
                                        .toggleable_entry(
                                            "预览",
                                            true,
                                            IconPosition::End,
                                            None,
                                            |_, _| {},
                                        )
                                        .entry("Markdown", None, move |window, cx| {
                                            this.update(cx, |this, cx| {
                                                this.open_source_file(window, cx)
                                            })
                                            .ok();
                                        })
                                }))
                            }),
                    ),
            )
    }

    fn open_source_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.path.clone();
        self.workspace
            .update(cx, |workspace, cx| {
                workspace
                    .open_abs_path(path, Default::default(), window, cx)
                    .detach_and_log_err(cx);
            })
            .ok();
    }

    fn is_building(&self, cx: &App) -> bool {
        self.pending_build.is_some()
            || self
                .thread_view
                .upgrade()
                .is_some_and(|thread_view| thread_view.read(cx).is_building_plan(&self.path, cx))
    }

    fn can_build(&self, cx: &App) -> bool {
        self.session_id().is_some_and(|id| !collaboration_view::is_active(&id.0, cx))
            && !self.thread_view.upgrade().is_some_and(|view| view.read(cx).send_pending())
            && !self.is_building(cx)
    }

    fn build_from_shortcut(&mut self, _: &BuildPlan, window: &mut Window, cx: &mut Context<Self>) {
        if self.can_build(cx) && self.new_todo_editor.is_none() {
            self.build(window, cx);
        } else {
            cx.propagate();
        }
    }

    fn render_todos(&self, document: &PlanDocument, cx: &mut Context<Self>) -> impl IntoElement {
        let todos = &document.frontmatter.todos;
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        Label::new(format!("{} 个待办", todos.len()))
                            .size(BODY_LABEL_SIZE)
                            .color(Color::Muted),
                    )
                    .child(
                        Button::new("new-todo", "新建")
                            .label_size(BODY_LABEL_SIZE)
                            .style(ButtonStyle::Filled)
                            .color(Color::Muted)
                            .start_icon(
                                Icon::new(IconName::Plus)
                                    .size(IconSize::Small)
                                    .color(Color::Muted),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.show_new_todo_editor(window, cx)
                            })),
                    ),
            )
            .child(Divider::horizontal())
            .when(todos.is_empty() && self.new_todo_editor.is_none(), |this| {
                this.child(
                    Label::new("添加一个待办开始规划")
                        .size(BODY_LABEL_SIZE)
                        .color(Color::Muted),
                )
            })
            .children(todos.iter().enumerate().map(|(index, todo)| {
                let (icon, color) = match todo.status {
                    PlanTodoStatus::Pending => (IconName::TodoPending, Color::Muted),
                    PlanTodoStatus::InProgress => (IconName::TodoProgress, Color::Accent),
                    PlanTodoStatus::Completed => (IconName::TodoComplete, Color::Success),
                    PlanTodoStatus::Cancelled => (IconName::Close, Color::Muted),
                };
                let done = matches!(
                    todo.status,
                    PlanTodoStatus::Completed | PlanTodoStatus::Cancelled
                );
                h_flex()
                    .gap_1p5()
                    .min_h(rems_from_px(26.0_f32))
                    .child(
                        IconButton::new(("plan-todo-status", index), icon)
                            .icon_size(IconSize::Small)
                            .icon_color(color)
                            .tooltip(Tooltip::text(if done {
                                "标记为未完成"
                            } else {
                                "标记为已完成"
                            }))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.update_todos(cx, |todos| {
                                    if let Some(todo) = todos.get_mut(index) {
                                        todo.status = if done {
                                            PlanTodoStatus::Pending
                                        } else {
                                            PlanTodoStatus::Completed
                                        };
                                    }
                                });
                            })),
                    )
                    .child(
                        Label::new(todo.content.clone())
                            .size(BODY_LABEL_SIZE)
                            .color(Color::Muted)
                            .when(done, |label| label.strikethrough()),
                    )
            }))
            .when_some(self.new_todo_editor.clone(), |this, editor| {
                this.child(
                    h_flex()
                        .gap_1p5()
                        .px_1()
                        .py_0p5()
                        .rounded_sm()
                        .border_1()
                        .border_color(cx.theme().colors().border_focused)
                        .on_action(cx.listener(Self::confirm_new_todo))
                        .on_action(cx.listener(Self::cancel_new_todo))
                        .child(
                            Icon::new(IconName::TodoPending)
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        )
                        .child(div().flex_1().child(editor)),
                )
            })
    }
}

/// Builds the plan in the panel's active thread if it is the plan's source thread.
fn try_build(
    panel: &Entity<AgentPanel>,
    session_id: &acp_v2::SessionId,
    path: &Path,
    model_draft: &Option<Entity<ModelDraft>>,
    window: &mut Window,
    cx: &mut App,
) -> Option<Entity<ThreadView>> {
    let thread_view = panel.read(cx).active_thread_view(cx)?;
    if thread_view.read(cx).session_id != *session_id {
        return None;
    }
    thread_view.update(cx, |view, cx| {
        view.build_plan(path.to_path_buf(), model_draft.clone(), window, cx)
    });
    Some(thread_view)
}

impl Render for PlanView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let document = self.document.clone();
        let source_title: Option<SharedString> = self.session_id().map(|session_id| {
            ThreadMetadataStore::try_global(cx)
                .and_then(|store| {
                    store
                        .read(cx)
                        .entry_by_session(&session_id)
                        .and_then(|metadata| metadata.title.clone())
                })
                .unwrap_or_else(|| "来源对话".into())
        });
        let workspace = self.workspace.clone();

        if !self.has_rendered {
            self.has_rendered = true;
            cx.defer_in(window, |_, _, cx| cx.notify());
        }

        let content = v_flex()
            .key_context("PlanView")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::build_from_shortcut))
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(self.render_header(cx))
            .child(
                div().id("plan-view-scroll").flex_1().overflow_y_scroll().child(
                    v_flex()
                        .w_full()
                        .max_w(rems(64.))
                        .mx_auto()
                        .px_6()
                        .py_4()
                        .gap_4()
                        .when_some(self.error.clone(), |this, error| {
                            this.child(Label::new(error).color(Color::Error))
                        })
                        .child(
                            MarkdownElement::new(
                                self.markdown.clone(),
                                ThreadView::prose_markdown_style(window, cx),
                            )
                            .on_url_click(move |url, window, cx| {
                                open_link(url, &workspace, window, cx)
                            }),
                        )
                        .when_some(document, |this, document| {
                            this.child(self.render_todos(&document, cx))
                        })
                        .child(
                            v_flex()
                                .gap_1()
                                .child(
                                    Label::new(if source_title.is_some() {
                                        "被 1 个代理引用"
                                    } else {
                                        "未关联代理"
                                    })
                                    .size(BODY_LABEL_SIZE)
                                    .color(Color::Muted),
                                )
                                .child(Divider::horizontal())
                                .when_some(source_title, |this, title| {
                                    this.child(
                                        Button::new(
                                            "plan-source-thread",
                                            format!("{title} · 作者"),
                                        )
                                            .label_size(BODY_LABEL_SIZE)
                                            .color(Color::Muted)
                                            .start_icon(
                                                Icon::new(IconName::Chat)
                                                    .size(IconSize::Small)
                                                    .color(Color::Muted),
                                            )
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.open_source_thread(window, cx)
                                            })),
                                    )
                                }),
                        ),
                ),
            );

        // Same rem size as the agent panel, so headings and labels match the conversation too.
        WithRemSize::new(ThemeSettings::get_global(cx).agent_ui_font_size(cx))
            .size_full()
            .child(content)
    }
}

impl EventEmitter<()> for PlanView {}

impl Focusable for PlanView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for PlanView {
    type Event = ();

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        self.document
            .as_ref()
            .map(|document| document.title().to_string())
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| "计划".into())
            .into()
    }

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::PlanMode).color(Color::Warning))
    }

    fn tab_tooltip_text(&self, _cx: &App) -> Option<SharedString> {
        Some(self.path.to_string_lossy().into_owned().into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent::plan_document::PlanFrontmatter;

    #[test]
    fn build_message_lists_todos_with_ids() {
        let document = PlanDocument {
            frontmatter: PlanFrontmatter {
                todos: vec![PlanTodo {
                    id: "add-tool".into(),
                    content: "新增工具".into(),
                    status: PlanTodoStatus::Pending,
                }],
                ..Default::default()
            },
            body: "# 计划\n".into(),
        };
        let (message, approval) = build_message(Path::new("/plans/a.plan.md"), &document);
        assert!(approval.has_todos && !approval.finished);
        assert_eq!(message.get(approval.body_start..), Some("# 计划\n\n待办：\n- `add-tool`：新增工具"));
        assert!(message.contains("# 计划"));
        assert!(message.contains("- `add-tool`：新增工具"));
        assert!(message.contains("update_todos"));
        let mut document = document;
        for status in [PlanTodoStatus::Completed, PlanTodoStatus::Cancelled] {
            document.frontmatter.todos.first_mut().expect("todo").status = status;
            assert!(build_message(Path::new("/plans/a.plan.md"), &document).1.finished);
        }
        document.frontmatter.todos.clear();
        assert!(!document.todos_finished());
    }

    #[test]
    fn todo_update_summary_names_the_change() {
        let todo = |id: &str, status| PlanTodo {
            id: id.into(),
            content: format!("步骤 {id}"),
            status,
        };
        let update = |id: &str, status| TodoUpdate {
            id: id.into(),
            content: None,
            status,
        };
        let todos = [
            todo("a", PlanTodoStatus::Completed),
            todo("b", PlanTodoStatus::InProgress),
            todo("c", PlanTodoStatus::Pending),
        ];

        let (status, action, detail) = todo_update_summary(
            &[
                update("a", PlanTodoStatus::Completed),
                update("b", PlanTodoStatus::InProgress),
            ],
            &todos,
        );
        assert_eq!(status, PlanTodoStatus::InProgress);
        assert_eq!(action, "开始待办");
        assert_eq!(detail.as_deref(), Some("步骤 b"));

        let (_, action, detail) =
            todo_update_summary(&[update("a", PlanTodoStatus::Completed)], &todos);
        assert_eq!(action, "已完成 1 / 3");
        assert_eq!(detail.as_deref(), Some("步骤 a"));
    }
}
