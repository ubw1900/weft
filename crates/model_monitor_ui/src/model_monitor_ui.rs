use chrono::{DateTime, Local};
use editor::Editor;
use gpui::{
    Entity, PromptLevel, Subscription, Task, TextStyleRefinement, TitlebarOptions, WindowBounds,
    WindowDecorations, WindowKind, WindowOptions, point, size,
};
use language::{Language, language_settings::SoftWrap};
use language_model::{ModelCallRecord, ModelCallStatus};
use language_models::{AllLanguageModelSettings, ModelCallStore};
use platform_title_bar::PlatformTitleBar;
use project::DisableAiSettings;
use release_channel::ReleaseChannel;
use settings::{Settings as _, SettingsStore, update_settings_file};
use std::{ops::Range, sync::Arc};
use ui::{
    Checkbox, ColumnWidthConfig, ContextMenu, ResizableColumnsState, Table, TableInteractionState,
    TableResizeBehavior, Tooltip, UncheckedTableRow, prelude::*,
};
use util::ResultExt as _;
use workspace::{
    ActivityBarSettings, AppState, HideStatusItem, ItemHandle, StatusItemView,
    client_side_decorations,
    notifications::DetachAndPromptErr,
};
use zed_actions::agent::OpenModelMonitor;

const COLUMNS: [(&str, f32); 19] = [
    ("状态", 70.),
    ("模型名称", 140.),
    ("时间", 135.),
    ("思考强度", 70.),
    ("Finish Reason", 90.),
    ("HTTP", 60.),
    ("耗时", 90.),
    ("响应头", 90.),
    ("首输出", 90.),
    ("Input Token", 100.),
    ("Output Token", 100.),
    ("Total Token", 100.),
    ("Cache Read", 100.),
    ("Cache Write", 100.),
    ("Reasoning Token", 120.),
    ("消息数", 70.),
    ("工具数", 70.),
    ("详细", 60.),
    ("操作", 60.),
];

pub fn init(cx: &mut App) {
    cx.on_action(|_: &OpenModelMonitor, cx| toggle_monitor_window(cx));
}

fn toggle_monitor_window(cx: &mut App) {
    let existing = cx
        .windows()
        .into_iter()
        .find_map(|window| window.downcast::<ModelMonitor>());
    if let Some(existing) = existing {
        existing
            .update(cx, |_, window, _| window.remove_window())
            .log_err();
        return;
    }

    cx.open_window(
        WindowOptions {
            titlebar: Some(TitlebarOptions {
                title: Some("模型调用记录".into()),
                appears_transparent: true,
                traffic_light_position: Some(point(px(12.), px(12.))),
            }),
            kind: WindowKind::Normal,
            window_background: cx.theme().window_background_appearance(),
            app_id: Some(ReleaseChannel::global(cx).app_id().to_owned()),
            window_decorations: Some(WindowDecorations::Client),
            window_bounds: Some(WindowBounds::centered(None, size(px(1400.), px(800.)), cx)),
            window_min_size: Some(size(px(640.), px(400.))),
            ..Default::default()
        },
        |_, cx| cx.new(ModelMonitor::new),
    )
    .log_err();
}

/// The status bar button that opens the monitor window. The activity bar has its own
/// entry for the monitor, so this is only shown while the activity bar is hidden.
pub struct ModelMonitorButton;

impl Render for ModelMonitorButton {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let button = div();

        if DisableAiSettings::get_global(cx).disable_ai || ActivityBarSettings::get_global(cx).show
        {
            return button.hidden();
        }

        button.child(
            IconButton::new("model-monitor-status-button", IconName::Activity)
                .icon_size(IconSize::Small)
                .tab_index(0isize)
                .aria_label("模型调用记录")
                .tooltip(|_window, cx| Tooltip::for_action("模型调用记录", &OpenModelMonitor, cx))
                .on_click(|_, _, cx| toggle_monitor_window(cx)),
        )
    }
}

impl StatusItemView for ModelMonitorButton {
    fn set_active_pane_item(
        &mut self,
        _active_pane_item: Option<&dyn ItemHandle>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        None
    }
}

struct ModelMonitor {
    title_bar: Entity<PlatformTitleBar>,
    store: Entity<ModelCallStore>,
    table_state: Entity<TableInteractionState>,
    columns: Entity<ResizableColumnsState>,
    detail: Option<Entity<ModelCallDetail>>,
    _store_subscription: Subscription,
    _settings_subscription: Subscription,
}

impl ModelMonitor {
    fn new(cx: &mut Context<Self>) -> Self {
        let store = ModelCallStore::global(cx);
        let store_subscription = cx.observe(&store, |_, _, cx| cx.notify());
        let settings_subscription = cx.observe_global::<SettingsStore>(|_, cx| cx.notify());
        Self {
            title_bar: cx.new(|cx| PlatformTitleBar::new("model-monitor-title-bar", cx)),
            store,
            table_state: cx.new(|cx| TableInteractionState::new(cx)),
            columns: cx.new(|_| {
                ResizableColumnsState::new(
                    COLUMNS.len(),
                    COLUMNS
                        .iter()
                        .map(|(_, width)| px(*width))
                        .collect::<Vec<_>>(),
                    vec![TableResizeBehavior::Resizable; COLUMNS.len()],
                )
            }),
            detail: None,
            _store_subscription: store_subscription,
            _settings_subscription: settings_subscription,
        }
    }

    fn open_detail(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(record) = self.store.read(cx).calls().get(index).cloned() {
            self.detail = Some(cx.new(|cx| ModelCallDetail::new(record, window, cx)));
            cx.notify();
        }
    }

    fn set_detailed(&mut self, detailed: bool, cx: &mut Context<Self>) {
        let fs = AppState::global(cx).fs.clone();
        update_settings_file(fs, cx, move |settings, _| {
            settings
                .language_models
                .get_or_insert_default()
                .request_monitor
                .get_or_insert_default()
                .detailed = Some(detailed);
        });
    }

    fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let answer = window.prompt(
            PromptLevel::Warning,
            "清空全部模型调用记录?",
            Some("已保存的调用记录和报文都会被删除,此操作无法撤销。进行中的调用不受影响。"),
            &["清空", "取消"],
            cx,
        );
        let store = self.store.clone();
        cx.spawn(async move |_, cx| {
            if answer.await.ok() != Some(0) {
                return Ok(());
            }
            store.update(cx, |store, cx| store.clear(cx)).await
        })
        .detach_and_prompt_err("无法清空数据库", window, cx, |_, _, _| None);
    }

    fn render_table(&self, row_count: usize, cx: &mut Context<Self>) -> AnyElement {
        let headers = COLUMNS
            .iter()
            .map(|(title, _)| {
                Label::new(*title)
                    .size(LabelSize::Small)
                    .color(Color::Muted)
            })
            .collect::<Vec<_>>();

        Table::new(COLUMNS.len())
            .interactable(&self.table_state)
            .width_config(ColumnWidthConfig::Resizable(self.columns.clone()))
            .header(headers)
            .striped()
            .uniform_list(
                "model-calls",
                row_count,
                cx.processor(|this, range: Range<usize>, _window, cx| {
                    let calls = this.store.read(cx).calls();
                    range
                        .filter_map(|index| calls.get(index))
                        .map(render_row)
                        .collect()
                }),
            )
            .map_row({
                let this = cx.weak_entity();
                move |(index, row), _window, _cx| {
                    let this = this.clone();
                    row.cursor_pointer()
                        .on_click(move |_, window, cx| {
                            this.update(cx, |this, cx| this.open_detail(index, window, cx))
                                .ok();
                        })
                        .into_any_element()
                }
            })
            .empty_table_callback(|_window, _cx| {
                div()
                    .p_4()
                    .child(Label::new("暂无调用记录").color(Color::Muted))
                    .into_any_element()
            })
            .into_any_element()
    }
}

fn dash_or(value: Option<impl ToString>) -> String {
    value.map_or_else(|| "-".to_string(), |value| value.to_string())
}

fn milliseconds(value: Option<u64>) -> String {
    value.map_or_else(|| "-".to_string(), |value| format!("{value} ms"))
}

fn yes_or_no(value: bool) -> &'static str {
    if value { "是" } else { "否" }
}

fn format_time(timestamp_ms: i64) -> String {
    dash_or(DateTime::from_timestamp_millis(timestamp_ms).map(|time| {
        time.with_timezone(&Local)
            .format("%Y/%-m/%-d %H:%M:%S")
            .to_string()
    }))
}

fn status_label(status: ModelCallStatus) -> Label {
    let (text, color) = match status {
        ModelCallStatus::Running => ("running", Color::Accent),
        ModelCallStatus::Completed => ("completed", Color::Success),
        ModelCallStatus::Failed => ("failed", Color::Error),
        ModelCallStatus::Cancelled => ("cancelled", Color::Muted),
    };
    Label::new(text).size(LabelSize::Small).color(color)
}

fn upstream_kind(url: &str) -> &'static str {
    if url.ends_with("/responses") {
        "openai-responses"
    } else if url.ends_with("/chat/completions") {
        "openai-chat"
    } else if url.ends_with("/messages") {
        "anthropic-messages"
    } else if url.ends_with("/api/chat") {
        "ollama-chat"
    } else if url.starts_with("acp://") {
        "acp"
    } else {
        "-"
    }
}

fn render_row(record: &ModelCallRecord) -> UncheckedTableRow<AnyElement> {
    fn cell(text: impl Into<SharedString>) -> AnyElement {
        Label::new(text).size(LabelSize::Small).into_any_element()
    }

    vec![
        status_label(record.status).into_any_element(),
        cell(record.model_id.clone()),
        cell(format_time(record.created_at_ms)),
        cell(dash_or(record.thinking_effort.as_ref())),
        cell(dash_or(record.finish_reason.as_ref())),
        cell(dash_or(record.http_status)),
        cell(milliseconds(record.duration_ms)),
        cell(milliseconds(record.response_headers_ms)),
        cell(milliseconds(record.first_output_ms)),
        cell(dash_or(record.input_tokens)),
        cell(dash_or(record.output_tokens)),
        cell(dash_or(record.total_tokens)),
        cell(dash_or(record.cache_read_tokens)),
        cell(dash_or(record.cache_write_tokens)),
        cell(dash_or(record.reasoning_tokens)),
        cell(record.message_count.to_string()),
        cell(record.tool_count.to_string()),
        cell(yes_or_no(record.detailed)),
        Icon::new(IconName::Eye)
            .size(IconSize::Small)
            .color(Color::Muted)
            .into_any_element(),
    ]
}

impl Render for ModelMonitor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The title bar consumes its children on every render.
        self.title_bar.update(cx, |title_bar, _| {
            title_bar.set_children([Label::new("模型调用记录")
                .size(LabelSize::Small)
                .into_any_element()]);
        });
        let row_count = self.store.read(cx).calls().len();
        let detailed = AllLanguageModelSettings::get_global(cx)
            .request_monitor
            .detailed;
        let is_fullscreen = window.is_fullscreen();
        let (toolbar_start, content) = match &self.detail {
            Some(detail) => (
                Button::new("model-monitor-back", "返回列表")
                    .start_icon(Icon::new(IconName::ArrowLeft).size(IconSize::Small))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.detail = None;
                        cx.notify();
                    }))
                    .into_any_element(),
                detail.clone().into_any_element(),
            ),
            None => (
                Label::new(format!("{row_count} 条记录,只保留最近三天"))
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .into_any_element(),
                self.render_table(row_count, cx),
            ),
        };

        client_side_decorations(
            v_flex()
                .size_full()
                .text_color(cx.theme().colors().text)
                .bg(cx.theme().colors().editor_background)
                .child(self.title_bar.clone())
                .child(
                    h_flex()
                        .p_2()
                        .justify_between()
                        .border_b_1()
                        .border_color(cx.theme().colors().border_variant)
                        .child(toolbar_start)
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    Checkbox::new("model-monitor-detailed", detailed.into())
                                        .label("详细模式")
                                        .tooltip(Tooltip::text(
                                            "额外保存完整请求和流响应,其中包含你的代码和提示词。对之后的调用生效。",
                                        ))
                                        .on_click(cx.listener(
                                            |this, state: &ToggleState, _, cx| {
                                                this.set_detailed(state.selected(), cx)
                                            },
                                        )),
                                )
                                .child(
                                    Button::new("clear-model-calls", "清空数据库")
                                        .start_icon(
                                            Icon::new(IconName::Trash).size(IconSize::Small),
                                        )
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.clear(window, cx)
                                        })),
                                )
                                .child(
                                    Button::new(
                                        "toggle-model-monitor-fullscreen",
                                        if is_fullscreen { "退出全屏" } else { "全屏" },
                                    )
                                    .start_icon(
                                        Icon::new(if is_fullscreen {
                                            IconName::Minimize
                                        } else {
                                            IconName::Maximize
                                        })
                                        .size(IconSize::Small),
                                    )
                                    .on_click(|_, window, _| window.toggle_fullscreen()),
                                ),
                        ),
                )
                .child(v_flex().flex_1().min_h_0().child(content)),
            window,
            cx,
        )
    }
}

#[derive(Clone, Copy, PartialEq)]
enum DetailTab {
    Info,
    Request,
    Response,
}

enum Bodies {
    Unavailable(SharedString),
    Loaded {
        request: Arc<str>,
        response: Arc<str>,
        json_language: Option<Arc<Language>>,
    },
}

struct ModelCallDetail {
    record: ModelCallRecord,
    store: Entity<ModelCallStore>,
    tab: DetailTab,
    bodies: Bodies,
    fields: Vec<(&'static str, Entity<Editor>)>,
    editor: Entity<Editor>,
    _load_bodies: Task<()>,
    _store_subscription: Subscription,
}

impl ModelCallDetail {
    fn new(record: ModelCallRecord, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = ModelCallStore::global(cx);
        let store_subscription = cx.observe_in(&store, window, |this, _, window, cx| {
            this.refresh_record(window, cx)
        });
        let fields = info_fields(&record)
            .into_iter()
            .map(|(title, value)| {
                let editor = cx.new(|cx| {
                    let mut editor = Editor::auto_height_unbounded(1, window, cx);
                    editor.set_show_gutter(false, cx);
                    editor.set_offset_content(false, cx);
                    editor.disable_scrollbars_and_minimap(window, cx);
                    editor.disable_mouse_wheel_zoom();
                    let style = ui::utils::buffer_text_style(cx);
                    editor.set_text_style_refinement(TextStyleRefinement {
                        font_family: Some(style.font_family),
                        font_features: Some(style.font_features),
                        font_fallbacks: style.font_fallbacks,
                        font_weight: Some(style.font_weight),
                        font_size: Some(TextSize::Small.rems(cx).into()),
                        line_height: Some(gpui::TextStyle::default().line_height),
                        ..Default::default()
                    });
                    configure_read_only_editor(&mut editor, window, cx);
                    editor.set_text(value, window, cx);
                    editor
                });
                (title, editor)
            })
            .collect();
        let editor = cx.new(|cx| {
            let mut editor = Editor::multi_line(window, cx);
            editor.hide_minimap_by_default(window, cx);
            editor.set_show_git_diff_gutter(false, cx);
            editor.set_show_runnables(false, cx);
            editor.set_show_bookmarks(false, cx);
            configure_read_only_editor(&mut editor, window, cx);
            editor
        });
        let mut this = Self {
            record,
            store,
            tab: DetailTab::Info,
            bodies: Bodies::Unavailable(SharedString::default()),
            fields,
            editor,
            _load_bodies: Task::ready(()),
            _store_subscription: store_subscription,
        };
        this.load_bodies(cx);
        this
    }

    /// A call opened while running is only a snapshot until it finishes.
    fn refresh_record(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.record.status != ModelCallStatus::Running {
            return;
        }
        let record = self.store.read(cx).call(&self.record.id).cloned();
        if let Some(record) = record
            && record.status != ModelCallStatus::Running
        {
            self.record = record;
            for ((_, editor), (_, value)) in self.fields.iter().zip(info_fields(&self.record)) {
                editor.update(cx, |editor, cx| editor.set_text(value, window, cx));
            }
            self.load_bodies(cx);
            cx.notify();
        }
    }

    fn load_bodies(&mut self, cx: &mut Context<Self>) {
        if !self.record.detailed {
            self.bodies = Bodies::Unavailable("未记录,需开启详细模式".into());
            return;
        }
        if self.record.status == ModelCallStatus::Running {
            self.bodies = Bodies::Unavailable("调用结束后可查看".into());
            return;
        }

        self.bodies = Bodies::Unavailable("加载中…".into());
        let load = self.store.read(cx).load_bodies(self.record.id.clone(), cx);
        let json_language = AppState::global(cx).languages.language_for_name("JSON");
        self._load_bodies = cx.spawn(async move |this, cx| {
            let bodies = match load.await {
                Ok(Some(bodies)) => {
                    let (request, response) = cx
                        .background_spawn(async move {
                            (
                                pretty_json(&bodies.request),
                                String::from_utf8_lossy(&bodies.response).into_owned(),
                            )
                        })
                        .await;
                    Bodies::Loaded {
                        request: request.into(),
                        response: response.into(),
                        json_language: json_language.await.ok(),
                    }
                }
                Ok(None) => Bodies::Unavailable("记录已清除".into()),
                Err(error) => Bodies::Unavailable(format!("读取记录失败:{error:#}").into()),
            };
            this.update(cx, |this, cx| {
                this.bodies = bodies;
                this.sync_editor(cx);
                cx.notify();
            })
            .ok();
        });
    }

    fn select_tab(&mut self, tab: DetailTab, cx: &mut Context<Self>) {
        self.tab = tab;
        self.sync_editor(cx);
        cx.notify();
    }

    fn sync_editor(&self, cx: &mut Context<Self>) {
        let Bodies::Loaded {
            request,
            response,
            json_language,
        } = &self.bodies
        else {
            return;
        };
        let (text, language) = match self.tab {
            DetailTab::Info => return,
            DetailTab::Request => (request.clone(), json_language.clone()),
            DetailTab::Response => (response.clone(), None),
        };
        let Some(buffer) = self.editor.read(cx).buffer().read(cx).as_singleton() else {
            return;
        };
        buffer.update(cx, |buffer, cx| {
            buffer.set_text(text, cx);
            buffer.set_language(language, cx);
        });
    }

    fn render_tab(
        &self,
        id: &'static str,
        label: &'static str,
        tab: DetailTab,
        cx: &Context<Self>,
    ) -> Button {
        Button::new(id, label)
            .toggle_state(self.tab == tab)
            .on_click(cx.listener(move |this, _, _, cx| this.select_tab(tab, cx)))
    }

    fn render_info(&self, cx: &Context<Self>) -> AnyElement {
        let border_color = cx.theme().colors().border_variant;
        v_flex()
            .id("model-call-info")
            .flex_1()
            .min_h_0()
            .p_2()
            .overflow_y_scroll()
            .children(self.fields.chunks(2).map(|pair| {
                h_flex()
                    .items_start()
                    .border_b_1()
                    .border_color(border_color)
                    .children(pair.iter().map(|(title, editor)| {
                        h_flex()
                            .w_1_2()
                            .items_start()
                            .gap_2()
                            .px_2()
                            .py_1()
                            .child(
                                div().w(px(140.)).flex_none().child(
                                    Label::new(*title)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                            )
                            .child(v_flex().flex_1().min_w_0().child(editor.clone()))
                    }))
            }))
            .into_any_element()
    }

    fn render_body(&self) -> AnyElement {
        match &self.bodies {
            Bodies::Loaded { .. } => div()
                .flex_1()
                .min_h_0()
                .child(self.editor.clone())
                .into_any_element(),
            Bodies::Unavailable(message) => div()
                .p_4()
                .child(Label::new(message.clone()).color(Color::Muted))
                .into_any_element(),
        }
    }
}

fn configure_read_only_editor(editor: &mut Editor, window: &mut Window, cx: &mut Context<Editor>) {
    editor.set_read_only(true);
    editor.set_show_edit_predictions(Some(false), window, cx);
    editor.set_soft_wrap_mode(SoftWrap::EditorWidth, cx);
    editor.set_custom_context_menu(|editor, _, window, cx| {
        let has_selection = editor.has_non_empty_selection(&editor.display_snapshot(cx));
        Some(ContextMenu::build(window, cx, |menu, _, _| {
            menu.action_disabled_when(!has_selection, "复制", Box::new(editor::actions::Copy))
        }))
    });
}

/// Requests are one long line of JSON, which editors handle poorly. A truncated
/// body no longer parses and is shown as it was captured.
fn pretty_json(body: &[u8]) -> String {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|value| serde_json::to_string_pretty(&value).ok())
        .unwrap_or_else(|| String::from_utf8_lossy(body).into_owned())
}

fn info_fields(record: &ModelCallRecord) -> Vec<(&'static str, String)> {
    vec![
        ("Call ID", record.id.clone()),
        ("Run ID", dash_or(record.run_id.as_ref())),
        ("Conversation ID", dash_or(record.conversation_id.as_ref())),
        ("上游调用序号", record.upstream_sequence.to_string()),
        ("上游地址", dash_or(record.upstream_url.as_ref())),
        (
            "上游类型",
            record
                .upstream_url
                .as_deref()
                .map_or("-", upstream_kind)
                .to_string(),
        ),
        ("Model ID", record.model_id.clone()),
        ("思考强度", dash_or(record.thinking_effort.as_ref())),
        ("状态", format!("{:?}", record.status).to_lowercase()),
        ("Finish Reason", dash_or(record.finish_reason.as_ref())),
        ("HTTP Status", dash_or(record.http_status)),
        (
            "Created At",
            format!(
                "{} · {}",
                record.created_at_ms,
                format_time(record.created_at_ms)
            ),
        ),
        ("耗时", milliseconds(record.duration_ms)),
        ("响应头", milliseconds(record.response_headers_ms)),
        ("首输出", milliseconds(record.first_output_ms)),
        ("Input Token", dash_or(record.input_tokens)),
        ("Output Token", dash_or(record.output_tokens)),
        ("Total Token", dash_or(record.total_tokens)),
        ("Cache Read Token", dash_or(record.cache_read_tokens)),
        ("Cache Write Token", dash_or(record.cache_write_tokens)),
        ("Reasoning Token", dash_or(record.reasoning_tokens)),
        ("消息数", record.message_count.to_string()),
        ("工具数", record.tool_count.to_string()),
        ("详细记录", yes_or_no(record.detailed).to_string()),
        ("报文已截断", yes_or_no(record.body_truncated).to_string()),
        ("Error Kind", dash_or(record.error_kind.as_ref())),
        ("Error Message", dash_or(record.error_message.as_ref())),
    ]
}

impl Render for ModelCallDetail {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .p_2()
                    .gap_1()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(self.render_tab("model-call-info-tab", "调用信息", DetailTab::Info, cx))
                    .child(self.render_tab(
                        "model-call-request-tab",
                        "请求",
                        DetailTab::Request,
                        cx,
                    ))
                    .child(self.render_tab(
                        "model-call-response-tab",
                        "响应流",
                        DetailTab::Response,
                        cx,
                    )),
            )
            .child(match self.tab {
                DetailTab::Info => self.render_info(cx),
                DetailTab::Request | DetailTab::Response => self.render_body(),
            })
    }
}
