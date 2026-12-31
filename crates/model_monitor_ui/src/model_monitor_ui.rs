use chrono::{DateTime, Local};
use editor::Editor;
use gpui::{
    Entity, PromptLevel, Subscription, Task, TextStyleRefinement, TitlebarOptions, WindowBounds,
    WindowDecorations, WindowKind, WindowOptions, point, size,
};
use language::{Language, language_settings::SoftWrap};
use language_model::{AcpRolloverReason, AcpSessionMode, AcpUsageSource, ModelCallRecord, ModelCallStatus};
use language_models::{AcpCacheDiagnostics, AcpCacheStatus, AllLanguageModelSettings, ModelCallStore};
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
    ("首字", 90.),
    ("速度", 90.),
    ("输入token", 100.),
    ("缓存读取", 100.),
    ("输出token", 100.),
    ("总token", 100.),
    ("缓存写入", 100.),
    ("思考", 120.),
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
    .detach_and_log_err(cx);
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
                let label = Label::new(*title).size(LabelSize::Small).color(Color::Muted);
                let tooltip = match *title {
                    "首字" => "从请求开始到首次有效输出的时间，包括思考、正文或工具调用。",
                    "速度" => "输出 Token（含思考）÷ 上游响应耗时。若无上游计时，则按本地总耗时估算，包含等待、重试和网络耗时。",
                    _ => return label.into_any_element(),
                };
                div()
                    .id(*title)
                    .child(label)
                    .tooltip(Tooltip::text(tooltip))
                    .into_any_element()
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

fn upstream_response_ms(record: &ModelCallRecord) -> Option<u64> {
    // ACP generation rows already store the upstream duration, not the whole prompt's latency.
    let duration = if record.acp_generation.is_some() {
        record.duration_ms
    } else {
        record.upstream_response_ms
    };
    duration.filter(|ms| *ms > 0)
}

fn output_speed(record: &ModelCallRecord) -> String {
    let duration_ms = upstream_response_ms(record).or(record.duration_ms);
    match (record.output_tokens, duration_ms) {
        (Some(tokens), Some(ms)) if tokens > 0 && ms > 0 => {
            let speed = tokens as f64 * 1000.0 / ms as f64;
            format!("{speed:.1} tok/s")
        }
        _ => "-".to_string(),
    }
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

fn call_time(record: &ModelCallRecord) -> String {
    let time = format_time(record.created_at_ms);
    if record.time_is_prompt_start {
        format!("整轮 {time}")
    } else {
        time
    }
}

fn render_row(record: &ModelCallRecord) -> UncheckedTableRow<AnyElement> {
    fn cell(text: impl Into<SharedString>) -> AnyElement {
        Label::new(text).size(LabelSize::Small).into_any_element()
    }

    vec![
        status_label(record.status).into_any_element(),
        cell(record.model_id.clone()),
        cell(call_time(record)),
        cell(dash_or(record.thinking_effort.as_ref())),
        cell(dash_or(record.finish_reason.as_ref())),
        cell(dash_or(record.http_status)),
        cell(milliseconds(record.duration_ms)),
        cell(milliseconds(record.first_output_ms)),
        cell(output_speed(record)),
        cell(dash_or(record.input_tokens)),
        cell(dash_or(record.cache_read_tokens)),
        cell(dash_or(record.output_tokens)),
        cell(dash_or(record.total_tokens)),
        cell(dash_or(record.cache_write_tokens)),
        cell(dash_or(record.reasoning_tokens)),
        cell(record.message_count.to_string()),
        cell(dash_or(record.tool_count)),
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
    cache: Option<AcpCacheDiagnostics>,
    store: Entity<ModelCallStore>,
    tab: DetailTab,
    bodies: Bodies,
    body_call_id: Option<String>,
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
        let cache = store.read(cx).acp_cache_diagnostics(&record);
        let fields = info_fields(&record, cache)
            .into_iter()
            .map(|(title, value)| {
                let editor = cx.new(|cx| {
                    let mut editor = Editor::auto_height_unbounded(1, window, cx);
                    editor.set_show_gutter(false, cx);
                    editor.set_offset_content(false, cx);
                    editor.set_show_scrollbars(false, cx);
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
            editor.set_show_git_diff_gutter(false, cx);
            editor.set_show_runnables(false, cx);
            configure_read_only_editor(&mut editor, window, cx);
            editor
        });
        let mut this = Self {
            record,
            cache,
            store,
            tab: DetailTab::Info,
            bodies: Bodies::Unavailable(SharedString::default()),
            body_call_id: None,
            fields,
            editor,
            _load_bodies: Task::ready(()),
            _store_subscription: store_subscription,
        };
        this.load_bodies(cx);
        this
    }

    fn refresh_record(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        if (self.record.status == ModelCallStatus::Running || self.record.acp_generation.is_some())
            && let Some((record, cache)) = store.call(&self.record.id)
                .map(|record| (record, store.acp_cache_diagnostics(record)))
            && (record != &self.record || cache != self.cache)
        {
            self.record = record.clone();
            self.cache = cache;
            for ((_, editor), (_, value)) in self.fields.iter().zip(info_fields(&self.record, cache)) {
                editor.update(cx, |editor, cx| editor.set_text(value, window, cx));
            }
            self.load_bodies(cx);
            cx.notify();
        } else if self.record.acp_generation.is_some()
            && self.record.detailed
            && !matches!(self.bodies, Bodies::Loaded { .. })
        {
            self.load_bodies(cx);
        }
    }

    fn load_bodies(&mut self, cx: &mut Context<Self>) {
        if !self.record.detailed {
            self.bodies = Bodies::Unavailable("未记录,需开启详细模式".into());
            return;
        }
        let store = self.store.read(cx);
        // ACP exposes one transcript for the entire prompt, saved with its last generation.
        let source = if self.record.acp_generation.is_some() && self.record.run_id.is_some() {
            store
                .calls()
                .iter()
                .filter(|call| call.run_id == self.record.run_id)
                .max_by_key(|call| call.upstream_sequence)
                .unwrap_or(&self.record)
        } else {
            &self.record
        };
        if source.status == ModelCallStatus::Running {
            self._load_bodies = Task::ready(());
            self.body_call_id = None;
            self.bodies = Bodies::Unavailable("调用结束后可查看".into());
            return;
        }
        if self.body_call_id.as_ref() == Some(&source.id) {
            return;
        }
        self.body_call_id = Some(source.id.clone());
        self.bodies = Bodies::Unavailable("加载中…".into());
        let load = store.load_bodies(source.id.clone(), cx);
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
            .when_some(self.cache.and_then(|cache| cache.warning_uncached), |this, tokens| {
                this.child(Label::new(format!(
                    "最近 3 次大上下文调用均未命中缓存，累计未缓存输入 {tokens} Token"
                )).color(Color::Warning))
            })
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

fn cache_percentage(read: Option<u64>, input: Option<u64>) -> String {
    dash_or(read.zip(input).filter(|(_, total)| *total > 0).map(|(read, total)| {
        format!("{:.2}%", read.min(total) as f64 * 100.0 / total as f64)
    }))
}

fn cache_fields(record: &ModelCallRecord, cache: AcpCacheDiagnostics) -> Vec<(&'static str, String)> {
    let context = record.acp_context.as_ref();
    let mode = context.map(|context| context.mode);
    let status = match cache.status {
        AcpCacheStatus::Hit => "正常命中",
        AcpCacheStatus::ColdStart => "新会话首次生成，未命中缓存",
        AcpCacheStatus::SessionRollover => "会话重建",
        AcpCacheStatus::ModelSwitch => "模型或思考强度变化",
        AcpCacheStatus::NativeCheckpoint => "检测到原生上下文检查点",
        AcpCacheStatus::ContextShrink => "上下文缩短",
        AcpCacheStatus::LongGap => "请求间隔较长，可能过期",
        AcpCacheStatus::RetryAfterError => "上游出错后自动重试",
        AcpCacheStatus::PrefixOnly => "部分前缀命中（估计）",
        AcpCacheStatus::Zero => "非预期零命中，原因未知",
        AcpCacheStatus::Unknown => "数据不足",
    };
    let reason = match mode {
        Some(AcpSessionMode::Rollover(reason)) => match reason {
            AcpRolloverReason::HistoryChanged => "已同步的历史发生变化",
            AcpRolloverReason::CancelledAfterOutput => "已有可见输出后取消",
            AcpRolloverReason::CancelledAfterToolCall => "调用工具后取消",
            AcpRolloverReason::CancellationUnconfirmed => "取消未确认",
            AcpRolloverReason::SessionNotFound => "原会话不存在",
            AcpRolloverReason::ContextDeltaTooLarge => "规则或工具变化过大",
            AcpRolloverReason::RecoveryUnavailable => "无法恢复原会话",
            AcpRolloverReason::ConnectionLost => "原连接已断开",
            AcpRolloverReason::SubmissionUncertain => "上次请求执行状态不确定",
        },
        _ => "-",
    };
    let scenario = match (cache.same_run, mode) {
        (Some(true), _) => "同一轮连续推理",
        (_, Some(AcpSessionMode::ColdStart)) => "新建会话",
        (_, Some(AcpSessionMode::StickyDelta)) => "原会话增量发送",
        (_, Some(AcpSessionMode::ResumedDelta)) => "恢复会话后增量发送",
        (_, Some(AcpSessionMode::Rollover(_))) => "重建会话",
        (Some(false), None) => "同会话新一轮",
        (None, None) if record.acp_generation == Some(0) => "会话首次生成",
        _ => "-",
    };
    let reused = match mode {
        _ if cache.same_run == Some(true) => Some(true),
        Some(AcpSessionMode::ColdStart | AcpSessionMode::Rollover(_)) => Some(false),
        Some(AcpSessionMode::StickyDelta | AcpSessionMode::ResumedDelta) => Some(true),
        None if record.acp_generation == Some(0) => Some(false),
        None => cache.previous_input.map(|_| true),
    };
    let growth = cache.input.zip(cache.previous_input)
        .map(|(input, previous)| format!("{:+}", i128::from(input) - i128::from(previous)));
    let checkpoint = record.acp_usage.as_ref().and_then(|usage| usage.native_checkpoint);
    let changed = |value: Option<bool>| dash_or(value.map(yes_or_no));
    vec![
        ("缓存诊断", status.into()),
        ("调用场景", scenario.into()),
        ("会话复用", changed(reused)),
        ("本轮会话重建原因", reason.into()),
        ("原生检查点", changed(checkpoint)),
        ("输入总量", dash_or(cache.input)),
        ("上次输入总量", dash_or(cache.previous_input)),
        ("输入增长量", dash_or(growth)),
        ("距上次完成", milliseconds(cache.gap_ms)),
        ("输入缓存命中率", cache_percentage(record.cache_read_tokens, cache.input)),
        ("上次输入复用率（估计）", cache_percentage(record.cache_read_tokens, cache.previous_input)),
        ("初始提示词变化", changed(cache.system_changed)),
        ("初始工具声明变化", changed(cache.tools_changed)),
        ("工作区变化", changed(cache.workspace_changed)),
        ("本轮追加规则差异", changed(context.map(|context| context.instructions_changed))),
        ("本轮追加工具差异", changed(context.map(|context| context.tools_changed))),
        ("初始提示词指纹", dash_or(context.map(|context| &context.system_prompt_hash))),
        ("工具声明指纹", dash_or(context.map(|context| &context.tool_catalog_hash))),
        ("工作区指纹", dash_or(context.map(|context| &context.workspace_hash))),
        ("已同步历史指纹", dash_or(context.and_then(|context| context.history_prefix_hash.as_deref()))),
    ]
}

fn info_fields(record: &ModelCallRecord, cache: Option<AcpCacheDiagnostics>) -> Vec<(&'static str, String)> {
    let upstream_ms = upstream_response_ms(record);
    let timing_source = if upstream_ms.is_some() {
        "上游计时"
    } else if record.duration_ms.is_some_and(|ms| ms > 0) {
        "本地计时"
    } else {
        "-"
    };
    let after_first_output_ms = record
        .duration_ms
        .zip(record.first_output_ms)
        .and_then(|(duration, first)| duration.checked_sub(first));
    let mut fields = vec![
        ("Call ID", record.id.clone()),
        ("Run ID", dash_or(record.run_id.as_ref())),
        ("Conversation ID", dash_or(record.conversation_id.as_ref())),
        (
            "上游调用序号",
            match record.acp_generation {
                Some(index) => format!("{} (gen_metadata #{index})", record.upstream_sequence),
                None => record.upstream_sequence.to_string(),
            },
        ),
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
        (
            "Finish Reason",
            match (&record.finish_reason, &record.acp_stop_reason) {
                (None, Some(reason)) => format!("- (整轮 ACP: {reason})"),
                (reason, _) => dash_or(reason.as_ref()),
            },
        ),
        ("HTTP Status", dash_or(record.http_status)),
        (
            "Created At",
            format!(
                "{} · {}",
                record.created_at_ms,
                call_time(record)
            ),
        ),
        ("总耗时", milliseconds(record.duration_ms)),
        ("响应头", milliseconds(record.response_headers_ms)),
        ("首字", milliseconds(record.first_output_ms)),
        ("首字后耗时", milliseconds(after_first_output_ms)),
        ("上游响应耗时", milliseconds(upstream_ms)),
        ("输出速度", output_speed(record)),
        ("计时来源", timing_source.to_string()),
    ];
    if let Some(usage) = &record.acp_usage {
        let source = match usage.source {
            AcpUsageSource::GenMetadata => "gen_metadata",
            AcpUsageSource::Step => "steps",
            AcpUsageSource::Prompt if record.input_tokens.is_some() => "ACP usage",
            AcpUsageSource::Prompt => "-",
        };
        let text_output = usage
            .text_output_tokens
            .or_else(|| record.output_tokens?.checked_sub(record.reasoning_tokens?));
        fields.extend([
            ("实际服务模型", dash_or(usage.served_model.as_ref())),
            ("用量来源", source.to_string()),
            ("未缓存输入", dash_or(record.input_tokens)),
            ("非思考输出", dash_or(text_output)),
        ]);
    } else {
        fields.push(("输入token", dash_or(record.input_tokens)));
    }
    fields.extend([
        ("输出token", dash_or(record.output_tokens)),
        ("总token", dash_or(record.total_tokens)),
        ("缓存读取", dash_or(record.cache_read_tokens)),
        ("缓存写入", dash_or(record.cache_write_tokens)),
        ("思考", dash_or(record.reasoning_tokens)),
        ("消息数", record.message_count.to_string()),
        ("工具数", dash_or(record.tool_count)),
        ("详细记录", yes_or_no(record.detailed).to_string()),
        ("报文已截断", yes_or_no(record.body_truncated).to_string()),
        ("Error Kind", dash_or(record.error_kind.as_ref())),
        ("Error Message", dash_or(record.error_message.as_ref())),
    ]);
    if let Some(cache) = cache {
        fields.extend(cache_fields(record, cache));
    }
    fields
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
