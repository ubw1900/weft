use std::sync::Arc;

use agent_settings::{
    AgentSettings, DEFAULT_SUBAGENT_MCP_TOOLS, GENERAL_SUBAGENT_DESCRIPTION, GENERAL_SUBAGENT_TYPE,
    SEARCH_SUBAGENT_DESCRIPTION, SEARCH_SUBAGENT_INSTRUCTIONS, SEARCH_SUBAGENT_TYPE,
    SUBAGENT_TOOL_NAMES, SubagentConfig, default_subagent_tool_enabled,
};
use editor::{Editor, EditorMode, MinimapVisibility, SizingBehavior};
use gpui::{
    DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, ScrollHandle, Subscription, Task,
    prelude::*,
};
use language_model::{DisabledReason, LanguageModel, LanguageModelEffortLevel, LanguageModelRegistry};
use language_model_selector::{
    ModelSelectorListItem, context_window_options, effort_slider, format_context_tokens,
    model_picker_surface_bg,
};
use picker::{Picker, PickerDelegate};
use settings::{
    BuiltinSubagentContent, CustomSubagentContent, LanguageModelSelection, Settings as _,
    SettingsStore,
};
use theme_settings::ThemeSettings;
use ui::{
    ButtonLike, Chip, Divider, PopoverMenu, Switch, ToggleState, Tooltip, prelude::*,
    utils::WithRemSize,
};

use crate::{SettingField, SettingItem, SettingsPageItem, SettingsWindow, USER};

const FOLLOW_THREAD_MODEL: &str = "跟随对话模型";

pub(crate) fn render_subagents_page(
    settings_window: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let enabled_setting = SettingsPageItem::SettingItem(SettingItem {
        title: "启用子代理",
        description: "关闭后，代理不再提供 spawn_agent 工具，无法把任务委派给子代理。",
        field: Box::new(SettingField {
            json_path: Some("agent.subagents.enabled"),
            pick: |settings_content| {
                settings_content
                    .agent
                    .as_ref()?
                    .subagents
                    .as_ref()?
                    .enabled
                    .as_ref()
            },
            write: |settings_content, value, _| {
                settings_content
                    .agent
                    .get_or_insert_default()
                    .subagents
                    .get_or_insert_default()
                    .enabled = value;
            },
        }),
        metadata: None,
        files: USER,
    })
    .render(settings_window, 0, false, false, window, cx);

    let rows = AgentSettings::get_global(cx)
        .subagent_configs()
        .into_iter()
        .map(|config| render_subagent_row(config, cx))
        .collect::<Vec<_>>();

    v_flex()
        .id("subagents-page")
        .track_scroll(scroll_handle)
        .size_full()
        .pt_2p5()
        .pb_16()
        .overflow_y_scroll()
        .child(enabled_setting)
        .child(
            v_flex()
                .w_full()
                .px_8()
                .pt_4()
                .gap_2()
                .child(
                    v_flex().child(Label::new("子代理类型")).child(
                        Label::new(
                            "主代理根据描述选择子代理类型。模型为“跟随对话模型”时，使用当前对话的模型和强度。",
                        )
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    ),
                )
                .child(Divider::horizontal())
                .child(v_flex().w_full().children(itertools::intersperse_with(
                    rows.into_iter(),
                    || Divider::horizontal_dashed().into_any_element(),
                ))),
        )
        .into_any_element()
}

pub(crate) fn render_add_subagent_button(cx: &mut Context<SettingsWindow>) -> impl IntoElement {
    Button::new("add-subagent", "添加子代理")
        .tab_index(0_isize)
        .style(ButtonStyle::OutlinedGhost)
        .on_click(cx.listener(|this, _, window, cx| {
            open_subagent_form(this, None, window, cx);
        }))
}

fn render_subagent_row(config: SubagentConfig, cx: &mut Context<SettingsWindow>) -> AnyElement {
    let target = SubagentTarget::from_config(&config);
    let row_id = target.id();
    let is_builtin = target.is_builtin();

    h_flex()
        .id(SharedString::from(format!("subagent-row-{row_id}")))
        .w_full()
        .py_2()
        .gap_4()
        .justify_between()
        .child(
            v_flex()
                .min_w_0()
                .gap_0p5()
                .child(
                    h_flex()
                        .gap_1p5()
                        .child(Label::new(target.display_name()))
                        .when(is_builtin, |this| {
                            this.child(
                                Label::new(config.name.clone())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                        })
                        .child(Chip::new(if is_builtin { "内置" } else { "自定义" }))
                        .child(Chip::new(format!("{} 个工具", config.tools.len())))
                        .when(config.mcp_tools, |this| this.child(Chip::new("MCP"))),
                )
                .child(
                    Label::new(config.description.clone())
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                ),
        )
        .child(
            h_flex()
                .flex_none()
                .gap_1()
                .child(render_model_picker(
                    ModelTarget::Subagent(target.clone()),
                    model_trigger_label(config.model.as_ref(), cx),
                ))
                .child(
                    IconButton::new(
                        SharedString::from(format!("subagent-edit-{row_id}")),
                        IconName::Pencil,
                    )
                    .icon_size(IconSize::Small)
                    .tab_index(0isize)
                    .tooltip(Tooltip::text("编辑子代理"))
                    .on_click(cx.listener({
                        let target = target.clone();
                        move |this, _, window, cx| {
                            open_subagent_form(this, Some(target.clone()), window, cx);
                        }
                    })),
                )
                .when_some(target.custom_name(), |this, name| {
                    this.child(
                        IconButton::new(
                            SharedString::from(format!("subagent-delete-{row_id}")),
                            IconName::Trash,
                        )
                        .icon_size(IconSize::Small)
                        .tab_index(0isize)
                        .tooltip(Tooltip::text("删除子代理"))
                        .on_click(move |_, _, cx| {
                            delete_custom_subagent(name.clone(), cx);
                        }),
                    )
                }),
        )
        .into_any_element()
}

fn delete_custom_subagent(name: Arc<str>, cx: &mut App) {
    settings::update_settings_file(<dyn fs::Fs>::global(cx), cx, move |settings, _| {
        if let Some(custom) = settings
            .agent
            .as_mut()
            .and_then(|agent| agent.subagents.as_mut())
            .and_then(|subagents| subagents.custom.as_mut())
        {
            custom.shift_remove(&name);
        }
    });
}

/// One subagent type, identifying where its settings are stored.
#[derive(Clone)]
pub(crate) enum SubagentTarget {
    General,
    Search,
    Custom(Arc<str>),
}

impl SubagentTarget {
    fn from_config(config: &SubagentConfig) -> Self {
        match config.name.as_ref() {
            GENERAL_SUBAGENT_TYPE if config.is_builtin => Self::General,
            SEARCH_SUBAGENT_TYPE if config.is_builtin => Self::Search,
            name => Self::Custom(name.into()),
        }
    }

    /// The name the agent passes as `agent_type`.
    fn name(&self) -> &str {
        match self {
            Self::General => GENERAL_SUBAGENT_TYPE,
            Self::Search => SEARCH_SUBAGENT_TYPE,
            Self::Custom(name) => name.as_ref(),
        }
    }

    fn display_name(&self) -> SharedString {
        match self {
            Self::General => "通用".into(),
            Self::Search => "搜索".into(),
            Self::Custom(name) => SharedString::from(name.to_string()),
        }
    }

    fn is_builtin(&self) -> bool {
        matches!(self, Self::General | Self::Search)
    }

    fn custom_name(&self) -> Option<Arc<str>> {
        match self {
            Self::Custom(name) => Some(name.clone()),
            Self::General | Self::Search => None,
        }
    }

    fn id(&self) -> String {
        match self {
            Self::General | Self::Search => self.name().to_string(),
            Self::Custom(name) => format!("custom-{name}"),
        }
    }
}

// === Model picker ===

#[derive(Clone)]
enum ModelTarget {
    Subagent(SubagentTarget),
    FastContextSearch,
}

impl ModelTarget {
    fn model_selection(&self, cx: &App) -> Option<LanguageModelSelection> {
        let settings = AgentSettings::get_global(cx);
        match self {
            Self::FastContextSearch => settings.fast_context_search_model.clone(),
            Self::Subagent(SubagentTarget::General) => settings.subagent_model.clone(),
            Self::Subagent(SubagentTarget::Search) => settings.subagents.search_model.clone(),
            Self::Subagent(SubagentTarget::Custom(name)) => {
                settings.subagents.custom.get(name)?.model.clone()
            }
        }
    }

    fn set_model_selection(&self, selection: Option<LanguageModelSelection>, cx: &mut App) {
        let target = self.clone();
        settings::update_settings_file(<dyn fs::Fs>::global(cx), cx, move |settings, _| {
            let agent = settings.agent.get_or_insert_default();
            match target {
                Self::FastContextSearch => agent.fast_context_search_model = selection,
                Self::Subagent(SubagentTarget::General) => agent.subagent_model = selection,
                Self::Subagent(SubagentTarget::Search) => {
                    agent.subagents.get_or_insert_default().search_model = selection;
                }
                Self::Subagent(SubagentTarget::Custom(name)) => {
                    if let Some(custom) = agent
                        .subagents
                        .as_mut()
                        .and_then(|subagents| subagents.custom.as_mut())
                        .and_then(|custom| custom.get_mut(&name))
                    {
                        custom.model = selection;
                    }
                }
            }
        });
    }
}

fn search_models(cx: &App) -> Vec<LanguageModel> {
    LanguageModelRegistry::read_global(cx)
        .visible_providers()
        .into_iter()
        .filter(|provider| provider.is_added(cx))
        .flat_map(|provider| {
            let authenticated = provider.is_authenticated(cx);
            let mut models = provider.provided_models(cx);
            for model in &mut models {
                if !authenticated {
                    model.disabled_reason = Some(DisabledReason::new("请先登录服务商"));
                } else if model.disabled_reason.is_none() && !model.supports_tools() {
                    model.disabled_reason = Some(DisabledReason::new("此模型不支持工具调用"));
                }
            }
            models
        })
        .collect()
}

/// Models of authenticated providers.
fn available_models(cx: &App) -> Vec<LanguageModel> {
    LanguageModelRegistry::read_global(cx)
        .visible_providers()
        .into_iter()
        .filter(|provider| provider.is_authenticated(cx))
        .flat_map(|provider| provider.provided_models(cx))
        .collect()
}

fn is_selected_model(model: &LanguageModel, selection: &LanguageModelSelection) -> bool {
    selection.provider.0 == model.provider_id.0.as_ref() && selection.model == model.id.0.as_ref()
}

fn new_model_selection(model: &LanguageModel) -> LanguageModelSelection {
    LanguageModelSelection {
        provider: model.provider_id.0.to_string().into(),
        model: model.id.0.to_string(),
        effort: None,
        speed: None,
        context_window: None,
    }
}

fn find_model(selection: &LanguageModelSelection, cx: &App) -> Option<LanguageModel> {
    available_models(cx)
        .into_iter()
        .find(|model| is_selected_model(model, selection))
}

/// The model's effort levels and the index of the one that applies: the saved
/// effort when `selection` is for this model, otherwise the model's default.
fn effort_levels(
    model: &LanguageModel,
    selection: Option<&LanguageModelSelection>,
) -> Option<(Vec<LanguageModelEffortLevel>, usize)> {
    if !model.supports_thinking() {
        return None;
    }
    let levels = model.supported_effort_levels();
    let saved = selection
        .filter(|selection| is_selected_model(model, selection))
        .and_then(|selection| selection.effort.as_deref());
    let index = saved
        .and_then(|effort| {
            levels
                .iter()
                .position(|level| level.value.as_ref() == effort)
        })
        .or_else(|| levels.iter().position(|level| level.is_default))
        .or_else(|| (!levels.is_empty()).then_some(0))?;
    Some((levels, index))
}

fn effort_name(
    model: &LanguageModel,
    selection: Option<&LanguageModelSelection>,
) -> Option<SharedString> {
    let (levels, index) = effort_levels(model, selection)?;
    levels.get(index).map(|level| level.name.clone())
}

/// Muted suffix shown after a model name, e.g. `550K High`.
fn model_detail(model: &LanguageModel, selection: Option<&LanguageModelSelection>) -> SharedString {
    let context_window = selection
        .filter(|selection| is_selected_model(model, selection))
        .and_then(|selection| selection.context_window)
        .unwrap_or_else(|| model.max_token_count());
    let context = format_context_tokens(context_window);
    match effort_name(model, selection) {
        Some(effort) => format!("{context} {effort}").into(),
        None => context.into(),
    }
}

fn model_trigger_label(selection: Option<&LanguageModelSelection>, cx: &App) -> SharedString {
    let Some(selection) = selection else {
        return FOLLOW_THREAD_MODEL.into();
    };
    let Some(model) = find_model(selection, cx) else {
        return selection.model.clone().into();
    };
    match effort_name(&model, Some(selection)) {
        Some(effort) => format!("{} {}", model.name().0, effort).into(),
        None => model.name().0,
    }
}

pub(crate) fn render_search_model_picker(label: SharedString) -> AnyElement {
    render_model_picker(ModelTarget::FastContextSearch, label)
}

fn render_model_picker(target: ModelTarget, label: SharedString) -> AnyElement {
    let (id, aria_label) = match &target {
        ModelTarget::FastContextSearch => ("fast-context-search".to_owned(), "检索模型"),
        ModelTarget::Subagent(target) => (target.id(), "子代理模型"),
    };
    let handle = ui::PopoverMenuHandle::default();
    PopoverMenu::new(SharedString::from(format!("subagent-model-picker-{id}")))
        .trigger(crate::wire_picker_trigger_a11y(
            crate::render_picker_trigger_button(format!("subagent-model-trigger-{id}").into(), label)
                .aria_label(aria_label),
            handle.clone(),
        ))
        .with_handle(handle)
        .menu(move |window, cx| {
            let target = target.clone();
            let picker = cx.new(|cx| subagent_model_picker(target, window, cx));
            Some(cx.new(|cx| AgentSizedModelPicker::new(picker, cx)))
        })
        .anchor(gpui::Anchor::TopRight)
        .offset(gpui::Point {
            x: px(0.0),
            y: px(2.0),
        })
        .into_any_element()
}

type SubagentModelPicker = Picker<SubagentModelPickerDelegate>;

/// The composer's model picker inherits the agent panel's rem size and font,
/// while the settings window uses the UI font size. Render the picker at the
/// agent sizes so both pickers look the same, without resizing the trigger.
struct AgentSizedModelPicker {
    picker: Entity<SubagentModelPicker>,
    _dismiss_subscription: Subscription,
}

impl AgentSizedModelPicker {
    fn new(picker: Entity<SubagentModelPicker>, cx: &mut Context<Self>) -> Self {
        let dismiss_subscription =
            cx.subscribe(&picker, |_, _, _: &DismissEvent, cx| cx.emit(DismissEvent));
        Self {
            picker,
            _dismiss_subscription: dismiss_subscription,
        }
    }
}

impl EventEmitter<DismissEvent> for AgentSizedModelPicker {}

impl Focusable for AgentSizedModelPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl Render for AgentSizedModelPicker {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme_settings = ThemeSettings::get_global(cx);
        WithRemSize::new(theme_settings.agent_ui_font_size(cx))
            .font_family(theme_settings.agent_ui_font.family.clone())
            .child(self.picker.clone())
    }
}

struct SubagentModelPickerDelegate {
    target: ModelTarget,
    models: Vec<LanguageModel>,
    selected_index: usize,
    keyboard_selection: bool,
    /// Index of the model whose context options panel is open.
    editing_model: Option<usize>,
    _settings_subscription: Subscription,
}

impl SubagentModelPickerDelegate {
    /// Selects `model` with `context_window`, keeping its saved effort when it
    /// is already the selected model.
    fn set_context_window(
        target: &ModelTarget,
        model: &LanguageModel,
        context_window: Option<u64>,
        cx: &mut App,
    ) {
        let mut selection = target
            .model_selection(cx)
            .filter(|selection| is_selected_model(model, selection))
            .unwrap_or_else(|| new_model_selection(model));
        selection.context_window = context_window;
        target.set_model_selection(Some(selection), cx);
    }

    /// Context window choices for the model being edited, shown in a panel to
    /// the left of the list since the picker opens at the window's right edge.
    fn render_context_options(&self, cx: &App) -> Option<AnyElement> {
        let model = self.models.get(self.editing_model?)?.clone();
        let max_tokens = model.max_token_count();
        let current = self
            .target
            .model_selection(cx)
            .filter(|selection| is_selected_model(&model, selection))
            .and_then(|selection| selection.context_window)
            .filter(|window| *window != max_tokens);

        let mut content = v_flex().p_1().gap_0p5().child(
            div()
                .px(ui::DynamicSpacing::Base04.rems(cx))
                .py_1()
                .child(
                    Label::new("上下文")
                        .size(LabelSize::Custom(rems_from_px(15.4)))
                        .color(Color::Muted),
                ),
        );
        for (context_window, label) in context_window_options(max_tokens) {
            let target = self.target.clone();
            let model = model.clone();
            content = content.child(render_context_option(
                SharedString::from(format!(
                    "subagent-context-{}",
                    context_window.unwrap_or(0)
                )),
                label,
                context_window == current,
                move |cx| Self::set_context_window(&target, &model, context_window, cx),
            ));
        }

        Some(
            div()
                .relative()
                .w_full()
                .h_0()
                .child(
                    // -1px offsets the picker's border so the top edges line up.
                    div().absolute().top(px(-1.)).right_full().mr_1().child(
                        gpui::deferred(
                            gpui::anchored()
                                .anchor(gpui::Anchor::TopRight)
                                .snap_to_window_with_margin(px(8.))
                                .child(
                                    div()
                                        .id("subagent-context-options")
                                        .w(rems(12.5))
                                        .occlude()
                                        .elevation_3(cx)
                                        .bg(model_picker_surface_bg(cx))
                                        .rounded(rems_from_px(6.))
                                        .border_color(cx.theme().colors().border.opacity(0.75))
                                        .child(content),
                                ),
                        )
                        .with_priority(2),
                    ),
                )
                .into_any_element(),
        )
    }
}

fn render_context_option(
    id: SharedString,
    label: SharedString,
    is_selected: bool,
    on_select: impl Fn(&mut App) + 'static,
) -> impl IntoElement {
    div()
        // Selecting on mouse down keeps focus in the picker so it stays open.
        .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
            cx.stop_propagation();
            window.prevent_default();
            on_select(cx);
        })
        .child(
            ButtonLike::new(id)
                .full_width()
                .height(rems_from_px(30_f32).into())
                .style(ButtonStyle::Transparent)
                .selected_style(ButtonStyle::Subtle)
                .aria_label(label.clone())
                .toggle_state(is_selected)
                .child(
                    h_flex()
                        .w_full()
                        .justify_between()
                        .child(
                            Label::new(label)
                                .size(LabelSize::Custom(rems_from_px(15.4)))
                                .color(Color::Muted),
                        )
                        .when(is_selected, |this| {
                            this.child(
                                Icon::new(IconName::Check)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                        }),
                ),
        )
}

fn subagent_model_picker(
    target: ModelTarget,
    window: &mut Window,
    cx: &mut Context<SubagentModelPicker>,
) -> SubagentModelPicker {
    let selection = target.model_selection(cx);
    let models = match target {
        ModelTarget::Subagent(_) => available_models(cx),
        ModelTarget::FastContextSearch => search_models(cx),
    };
    let selected_index = selection
        .as_ref()
        .and_then(|selection| {
            models
                .iter()
                .position(|model| is_selected_model(model, selection))
        })
        .unwrap_or(0);
    let delegate = SubagentModelPickerDelegate {
        target,
        models,
        selected_index,
        keyboard_selection: false,
        editing_model: None,
        // The list and the effort slider read the saved selection, which changes
        // only once the settings file has been written and reloaded.
        _settings_subscription: cx.observe_global::<SettingsStore>(|_, cx| cx.notify()),
    };
    Picker::nonsearchable_list(delegate, window, cx)
        .show_scrollbar(true)
        .initial_width(rems(16.6))
        .popover()
}

impl PickerDelegate for SubagentModelPickerDelegate {
    type ListItem = AnyElement;

    fn container_background(&self, cx: &App) -> Option<gpui::Hsla> {
        Some(model_picker_surface_bg(cx))
    }

    fn container_corner_radius(&self) -> Option<gpui::Rems> {
        Some(rems_from_px(6.))
    }

    fn container_border_color(&self, cx: &App) -> Option<gpui::Hsla> {
        Some(cx.theme().colors().border.opacity(0.75))
    }

    fn name() -> &'static str {
        "模型选择器"
    }

    fn match_count(&self) -> usize {
        self.models.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(
        &mut self,
        ix: usize,
        _window: &mut Window,
        cx: &mut Context<SubagentModelPicker>,
    ) {
        self.selected_index = ix.min(self.models.len().saturating_sub(1));
        self.keyboard_selection = true;
        cx.notify();
    }

    fn set_hovered_index(
        &mut self,
        ix: usize,
        _window: &mut Window,
        cx: &mut Context<SubagentModelPicker>,
    ) {
        self.selected_index = ix.min(self.models.len().saturating_sub(1));
        self.keyboard_selection = false;
        cx.notify();
    }

    fn can_select(
        &self,
        ix: usize,
        _window: &mut Window,
        _cx: &mut Context<SubagentModelPicker>,
    ) -> bool {
        self.models
            .get(ix)
            .is_some_and(|model| model.disabled_reason.is_none())
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "选择模型".into()
    }

    fn update_matches(
        &mut self,
        _query: String,
        _window: &mut Window,
        _cx: &mut Context<SubagentModelPicker>,
    ) -> Task<()> {
        Task::ready(())
    }

    fn confirm(
        &mut self,
        _secondary: bool,
        _window: &mut Window,
        cx: &mut Context<SubagentModelPicker>,
    ) {
        let Some(model) = self.models.get(self.selected_index) else {
            return;
        };
        if model.disabled_reason.is_some() {
            return;
        }
        // Re-selecting the current model keeps its saved effort.
        let is_current = self
            .target
            .model_selection(cx)
            .is_some_and(|selection| is_selected_model(model, &selection));
        if !is_current {
            self.target
                .set_model_selection(Some(new_model_selection(model)), cx);
        }
        cx.emit(DismissEvent);
    }

    fn dismissed(&mut self, _window: &mut Window, cx: &mut Context<SubagentModelPicker>) {
        self.keyboard_selection = false;
        self.editing_model = None;
        cx.emit(DismissEvent);
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _window: &mut Window,
        cx: &mut Context<SubagentModelPicker>,
    ) -> Option<Self::ListItem> {
        let model = self.models.get(ix)?;
        let selection = self.target.model_selection(cx);
        let is_selected = selection
            .as_ref()
            .is_some_and(|selection| is_selected_model(model, selection));
        let is_editing = self.editing_model == Some(ix);
        let item = ModelSelectorListItem::new(ix, model.name().0)
            .spacious()
            .detail(Some(model_detail(model, selection.as_ref())))
            .disabled(model.disabled_reason.clone())
            .is_selected(is_selected)
            .is_focused(selected && self.keyboard_selection)
            .on_edit(
                is_editing,
                cx.listener(move |picker, _, _window, cx| {
                    picker.delegate.editing_model = if is_editing { None } else { Some(ix) };
                    cx.notify();
                }),
            );
        if matches!(self.target, ModelTarget::FastContextSearch) && model.disabled_reason.is_none() {
            return Some(
                div()
                    .id(("search-model", ix))
                    .tooltip(Tooltip::text(crate::search_model_detail(model)))
                    .child(item)
                    .into_any_element(),
            );
        }
        Some(item.into_any_element())
    }

    fn render_header(
        &self,
        _window: &mut Window,
        cx: &mut Context<SubagentModelPicker>,
    ) -> Option<AnyElement> {
        let default_label = match self.target {
            ModelTarget::Subagent(_) => FOLLOW_THREAD_MODEL,
            ModelTarget::FastContextSearch => "自动 · 最低输入价格",
        };
        let is_selected = self.target.model_selection(cx).is_none();
        Some(
            v_flex()
                .flex_none()
                .children(self.render_context_options(cx))
                .child(
                    div().p_1().child(
                        ButtonLike::new("follow-thread-model")
                            .aria_label(default_label)
                            .full_width()
                            .height(rems_from_px(28_f32).into())
                            .style(ButtonStyle::Filled)
                            .child(
                                h_flex()
                                    .w_full()
                                    .px_1()
                                    .justify_between()
                                    .child(
                                        Label::new(default_label)
                                            .size(LabelSize::Custom(rems_from_px(15.4)))
                                            .color(Color::Muted),
                                    )
                                    .when(is_selected, |this| {
                                        this.child(
                                            Icon::new(IconName::Check)
                                                .size(IconSize::XSmall)
                                                .color(Color::Muted),
                                        )
                                    }),
                            )
                            .on_click(cx.listener(move |picker, _, window, cx| {
                                if !is_selected {
                                    picker.delegate.target.set_model_selection(None, cx);
                                }
                                picker.delegate.dismissed(window, cx);
                            })),
                    ),
                )
                .child(Divider::horizontal())
                .into_any_element(),
        )
    }

    fn render_footer(
        &self,
        _window: &mut Window,
        cx: &mut Context<SubagentModelPicker>,
    ) -> Option<AnyElement> {
        let selection = self.target.model_selection(cx)?;
        let model = self.models.iter().find(|model| {
            model.disabled_reason.is_none() && is_selected_model(model, &selection)
        })?;
        let (levels, selected_ix) = effort_levels(model, Some(&selection))?;
        let target = self.target.clone();
        let on_select = move |effort: &SharedString, _window: &mut Window, cx: &mut App| {
            let mut selection = selection.clone();
            selection.effort = Some(effort.to_string());
            target.set_model_selection(Some(selection), cx);
        };
        Some(
            effort_slider(
                levels,
                Some(selected_ix),
                LabelSize::Custom(rems_from_px(15.4)),
                on_select,
                cx,
            )
            .into_any_element(),
        )
    }
}

// === Add/edit form ===

/// Editor-backed state for the subagent add/edit form.
pub(crate) struct SubagentForm {
    /// The subagent being edited, or `None` when adding a custom subagent.
    target: Option<SubagentTarget>,
    name: Entity<Editor>,
    description: Entity<Editor>,
    instructions: Entity<Editor>,
    /// Every tool in [`SUBAGENT_TOOL_NAMES`] and whether it is enabled.
    tools: Vec<(&'static str, bool)>,
    mcp_tools: bool,
    error: Option<SharedString>,
    _language_server_subscription: Option<Subscription>,
}

/// Creates the form state and pushes the form sub-page onto the stack.
pub(crate) fn open_subagent_form(
    settings_window: &mut SettingsWindow,
    target: Option<SubagentTarget>,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) {
    let config = target.as_ref().and_then(|target| {
        AgentSettings::get_global(cx).subagent_config(Some(target.name()))
    });
    // A custom subagent removed meanwhile is added again instead.
    let target = target.filter(|_| config.is_some());
    let is_edit = target.is_some();
    let tools = SUBAGENT_TOOL_NAMES
        .iter()
        .map(|tool| {
            let enabled = config.as_ref().is_none_or(|config| {
                config
                    .tools
                    .iter()
                    .any(|enabled_tool| enabled_tool.as_ref() == *tool)
            });
            (*tool, enabled)
        })
        .collect();
    let language_server_subscription = if target
        .as_ref()
        .is_some_and(|target| target.name() == SEARCH_SUBAGENT_TYPE)
        && let Some(project) = settings_window.active_project(cx)
    {
        Some(cx.subscribe(&project, |_, _, event, cx| {
            if matches!(
                event,
                project::Event::LanguageServerAdded(..) | project::Event::LanguageServerRemoved(_)
            ) {
                cx.notify();
            }
        }))
    } else {
        None
    };

    settings_window.subagent_form = Some(SubagentForm {
        name: new_input(
            "my-reviewer",
            target.as_ref().map(|target| target.name()),
            window,
            cx,
        ),
        description: new_text_area(
            "例如：审查代码改动，找出潜在缺陷并给出修改建议。",
            config.as_ref().map(|config| config.description.as_ref()),
            window,
            cx,
        ),
        instructions: new_text_area(
            "例如：只汇报问题，不要修改文件。",
            config
                .as_ref()
                .and_then(|config| config.instructions.as_deref()),
            window,
            cx,
        ),
        tools,
        mcp_tools: config.as_ref().is_none_or(|config| config.mcp_tools),
        target,
        error: None,
        _language_server_subscription: language_server_subscription,
    });

    settings_window.push_dynamic_sub_page(
        if is_edit {
            "编辑子代理"
        } else {
            "添加子代理"
        },
        "子代理",
        Some("agent.subagents.custom"),
        false,
        render_subagent_form_page,
        window,
        cx,
    );
}

pub(crate) fn new_input(
    placeholder: &str,
    initial: Option<&str>,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> Entity<Editor> {
    cx.new(|cx| {
        let mut editor = Editor::single_line(window, cx);
        editor.set_placeholder_text(placeholder, window, cx);
        if let Some(text) = initial {
            editor.set_text(text, window, cx);
        }
        editor
    })
}

pub(crate) fn new_text_area(
    placeholder: &str,
    initial: Option<&str>,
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
            show_active_line_background: false,
            sizing_behavior: SizingBehavior::ExcludeOverscrollMargin,
        });
        editor.set_placeholder_text(placeholder, window, cx);
        if let Some(text) = initial {
            editor.set_text(text, window, cx);
        }
        editor.set_show_gutter(false, cx);
        editor.set_minimap_visibility(MinimapVisibility::Disabled, window, cx);
        editor.set_soft_wrap_mode(language::language_settings::SoftWrap::EditorWidth, cx);
        editor
    })
}

fn render_subagent_form_page(
    settings_window: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let Some(form) = settings_window.subagent_form.as_ref() else {
        return div().into_any_element();
    };
    let error = form.error.clone();
    let builtin = form.target.as_ref().filter(|target| target.is_builtin());
    let search_without_language_server = builtin.is_some_and(|target| {
        target.name() == SEARCH_SUBAGENT_TYPE
            && !settings_window.active_project(cx).is_some_and(|project| {
                project.read(cx).language_server_statuses(cx).next().is_some()
            })
    });

    let name_control = match builtin {
        Some(target) => h_flex()
            .gap_1p5()
            .child(Label::new(target.display_name()))
            .child(
                Label::new(target.name().to_string())
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .into_any_element(),
        None => input_box(&form.name, cx).into_any_element(),
    };
    let (name_description, description_description, instructions_description) =
        if builtin.is_some() {
            (
                "内置子代理的名称不能修改。",
                "主代理据此决定何时调用这个子代理。清空后恢复内置描述。",
                "可选。追加到子代理系统提示中的指令，清空则不使用附加指令。",
            )
        } else {
            (
                "必填。主代理调用时使用的名称，只能包含英文字母、数字、- 和 _。",
                "必填。说明这个子代理适合做什么，主代理据此决定何时调用它。",
                "可选。追加到子代理系统提示中的指令。",
            )
        };

    let fields = v_flex()
        .w_full()
        .gap_4()
        .child(
            crate::render_settings_item_layout(
                settings_window,
                "名称",
                name_description,
                None,
                name_control,
                None,
                None,
                None,
                false,
                cx,
            )
            .into_any_element(),
        )
        .child(render_text_area_field(
            "描述",
            description_description,
            &form.description,
            rems(5.),
            cx,
        ))
        .child(render_text_area_field(
            "附加指令",
            instructions_description,
            &form.instructions,
            rems(14.),
            cx,
        ))
        .child(render_tools_field(form, search_without_language_server, cx))
        .when_some(error, |this, error| this.child(render_form_error(error)))
        .child(render_form_actions(cx));

    v_flex()
        .id("subagent-form-page")
        .size_full()
        .pt_2p5()
        .px_8()
        .pb_16()
        .track_scroll(scroll_handle)
        .overflow_y_scroll()
        .child(fields)
        .into_any_element()
}

fn tool_label(tool: &'static str) -> &'static str {
    match tool {
        "read_file" => "读取文件",
        "grep" => "搜索内容",
        "find_path" => "查找路径",
        "list_directory" => "列出目录",
        "diagnostics" => "诊断",
        "find_references" => "查找引用",
        "go_to_definition" => "跳转到定义",
        "fetch" => "抓取网页",
        "search_web" => "联网搜索",
        "skill" => "技能",
        "ask_user" => "询问用户",
        "update_todos" => "待办列表",
        "terminal" => "终端",
        "edit_file" => "编辑文件",
        "write_file" => "写入文件",
        "delete_path" => "删除路径",
        "rename_symbol" => "重命名符号",
        _ => tool,
    }
}

fn toggle_state(enabled: bool) -> ToggleState {
    if enabled {
        ToggleState::Selected
    } else {
        ToggleState::Unselected
    }
}

fn render_tool_toggle(
    id: SharedString,
    label: &'static str,
    detail: &'static str,
    enabled: bool,
    disabled: bool,
    on_toggle: impl Fn(&mut SubagentForm, bool) + 'static,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    h_flex()
        .w_1_2()
        .px_2()
        .py_1()
        .gap_2()
        .justify_between()
        .child(
            h_flex()
                .min_w_0()
                .gap_1p5()
                .child(Label::new(label).size(LabelSize::Small))
                .child(
                    Label::new(detail)
                        .size(LabelSize::XSmall)
                        .color(Color::Muted)
                        .truncate(),
                ),
        )
        .child(
            Switch::new(id, toggle_state(enabled && !disabled))
                .disabled(disabled)
                .tab_index(0isize)
                .on_click(cx.listener(move |this, state: &ToggleState, _window, cx| {
                    if let Some(form) = this.subagent_form.as_mut() {
                        on_toggle(form, *state == ToggleState::Selected);
                    }
                    cx.notify();
                })),
        )
        .into_any_element()
}

fn render_tools_field(
    form: &SubagentForm,
    search_without_language_server: bool,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let mut toggles = form
        .tools
        .iter()
        .map(|(tool, enabled)| {
            let tool = *tool;
            let disabled = search_without_language_server
                && matches!(tool, "find_references" | "go_to_definition");
            render_tool_toggle(
                SharedString::from(format!("subagent-form-tool-{tool}")),
                tool_label(tool),
                tool,
                *enabled,
                disabled,
                move |form, enabled| {
                    if let Some(entry) = form.tools.iter_mut().find(|(name, _)| *name == tool) {
                        entry.1 = enabled;
                    }
                },
                cx,
            )
        })
        .collect::<Vec<_>>();
    toggles.push(render_tool_toggle(
        "subagent-form-mcp-tools".into(),
        "MCP 工具",
        "全部 MCP 服务器",
        form.mcp_tools,
        false,
        |form, enabled| form.mcp_tools = enabled,
        cx,
    ));

    v_flex()
        .w_full()
        .gap_2()
        .child(
            v_flex()
                .child(Label::new("可用工具"))
                .child(
                    Label::new(
                        "关闭的工具不会提供给这个子代理。实际可用的工具还要与主代理当前模式启用的工具取交集。",
                    )
                    .size(LabelSize::Small)
                    .color(Color::Muted),
                )
                .when(search_without_language_server, |this| {
                    this.child(
                        Label::new("当前工作区没有运行中的语言服务器，无法查找引用或跳转到定义。")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                }),
        )
        .child(
            h_flex()
                .w_full()
                .flex_wrap()
                .py_1()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().colors().border_variant)
                .children(toggles),
        )
}

fn input_box(editor: &Entity<Editor>, cx: &App) -> impl IntoElement {
    let colors = cx.theme().colors();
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

pub(crate) fn render_text_area_field(
    title: &'static str,
    description: &'static str,
    editor: &Entity<Editor>,
    height: Rems,
    cx: &App,
) -> impl IntoElement {
    let colors = cx.theme().colors();
    let focus_handle = editor.focus_handle(cx).tab_index(0).tab_stop(true);
    v_flex()
        .w_full()
        .gap_2()
        .child(
            v_flex().child(Label::new(title)).child(
                Label::new(description)
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            ),
        )
        .child(
            div()
                .w_full()
                .h(height)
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

pub(crate) fn render_form_error(error: SharedString) -> impl IntoElement {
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

fn render_form_actions(cx: &mut Context<SettingsWindow>) -> impl IntoElement {
    h_flex()
        .w_full()
        .gap_2()
        .justify_end()
        .pt_2()
        .child(
            Button::new("subagent-form-cancel", "取消")
                .style(ButtonStyle::Subtle)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.subagent_form = None;
                    this.pop_sub_page(window, cx);
                })),
        )
        .child(
            Button::new("subagent-form-save", "保存")
                .style(ButtonStyle::Filled)
                .on_click(cx.listener(|this, _, window, cx| {
                    save_subagent_form(this, window, cx);
                })),
        )
}

fn save_subagent_form(
    settings_window: &mut SettingsWindow,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) {
    let Some(form) = settings_window.subagent_form.as_ref() else {
        return;
    };
    let target = form.target.clone();
    let name = form.name.read(cx).text(cx);
    let description = form.description.read(cx).text(cx);
    let instructions = form.instructions.read(cx).text(cx);
    let tools = form.tools.clone();
    let mcp_tools = form.mcp_tools;

    match target {
        Some(target) if target.is_builtin() => {
            let overrides = build_builtin_overrides(
                target.name(),
                &description,
                &instructions,
                &tools,
                mcp_tools,
            );
            settings::update_settings_file(<dyn fs::Fs>::global(cx), cx, move |settings, _| {
                let subagents = settings
                    .agent
                    .get_or_insert_default()
                    .subagents
                    .get_or_insert_default();
                match target {
                    SubagentTarget::General => subagents.general = overrides,
                    SubagentTarget::Search => subagents.search = overrides,
                    SubagentTarget::Custom(_) => {}
                }
            });
        }
        target => {
            let original_name = target.and_then(|target| target.custom_name());
            let existing = AgentSettings::get_global(cx).subagents.custom.clone();
            let built = build_custom_subagent(
                &name,
                &description,
                &instructions,
                &tools,
                mcp_tools,
                original_name.as_deref(),
                existing.keys().map(|name| name.as_ref()),
            );
            let (name, mut content) = match built {
                Ok(built) => built,
                Err(error) => {
                    if let Some(form) = settings_window.subagent_form.as_mut() {
                        form.error = Some(error);
                    }
                    cx.notify();
                    return;
                }
            };
            // The model is chosen in the list, so editing keeps the one already saved.
            content.model = original_name
                .as_ref()
                .and_then(|original_name| existing.get(original_name))
                .and_then(|existing| existing.model.clone());

            settings::update_settings_file(<dyn fs::Fs>::global(cx), cx, move |settings, _| {
                let custom = settings
                    .agent
                    .get_or_insert_default()
                    .subagents
                    .get_or_insert_default()
                    .custom
                    .get_or_insert_default();
                if let Some(original_name) = &original_name
                    && *original_name != name
                {
                    custom.shift_remove(original_name);
                }
                custom.insert(name, content);
            });
        }
    }

    settings_window.subagent_form = None;
    settings_window.pop_sub_page(window, cx);
}

/// Overrides that differ from the built-in defaults of the subagent `name`, or
/// `None` when nothing differs.
fn build_builtin_overrides(
    name: &str,
    description: &str,
    instructions: &str,
    tools: &[(&'static str, bool)],
    mcp_tools: bool,
) -> Option<BuiltinSubagentContent> {
    let (default_description, default_instructions) = if name == SEARCH_SUBAGENT_TYPE {
        (SEARCH_SUBAGENT_DESCRIPTION, SEARCH_SUBAGENT_INSTRUCTIONS)
    } else {
        (GENERAL_SUBAGENT_DESCRIPTION, "")
    };
    let description = description.trim();
    let instructions = instructions.trim();
    let tools_differ = tools
        .iter()
        .any(|(tool, enabled)| *enabled != default_subagent_tool_enabled(name, tool));
    let overrides = BuiltinSubagentContent {
        description: (!description.is_empty() && description != default_description)
            .then(|| description.to_string()),
        // An empty string is kept, so clearing the search instructions removes them.
        instructions: (instructions != default_instructions).then(|| instructions.to_string()),
        tools: tools_differ.then(|| {
            tools
                .iter()
                .map(|(tool, enabled)| (Arc::<str>::from(*tool), *enabled))
                .collect()
        }),
        mcp_tools: (mcp_tools != DEFAULT_SUBAGENT_MCP_TOOLS).then_some(mcp_tools),
    };
    (overrides != BuiltinSubagentContent::default()).then_some(overrides)
}

/// Editor-free validation, so it can be tested without a GPUI context.
fn build_custom_subagent<'a>(
    name: &str,
    description: &str,
    instructions: &str,
    tools: &[(&'static str, bool)],
    mcp_tools: bool,
    original_name: Option<&str>,
    existing_names: impl IntoIterator<Item = &'a str>,
) -> Result<(Arc<str>, CustomSubagentContent), SharedString> {
    let name = name.trim();
    if name.is_empty() {
        return Err("请填写子代理名称。".into());
    }
    if !name
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || character == '-' || character == '_')
    {
        return Err("名称只能包含英文字母、数字、- 和 _。".into());
    }
    if name == GENERAL_SUBAGENT_TYPE || name == SEARCH_SUBAGENT_TYPE {
        return Err(format!("\"{name}\" 是内置子代理的名称，请换一个。").into());
    }
    if original_name != Some(name)
        && existing_names
            .into_iter()
            .any(|existing_name| existing_name == name)
    {
        return Err(format!("名为 \"{name}\" 的子代理已存在。").into());
    }
    let description = description.trim();
    if description.is_empty() {
        return Err("请填写描述，主代理据此决定何时调用这个子代理。".into());
    }
    let instructions = instructions.trim();
    Ok((
        name.into(),
        CustomSubagentContent {
            description: description.to_string(),
            instructions: (!instructions.is_empty()).then(|| instructions.to_string()),
            model: None,
            tools: Some(
                tools
                    .iter()
                    .map(|(tool, enabled)| (Arc::<str>::from(*tool), *enabled))
                    .collect(),
            ),
            mcp_tools: Some(mcp_tools),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_tools(enabled: bool) -> Vec<(&'static str, bool)> {
        SUBAGENT_TOOL_NAMES
            .iter()
            .map(|tool| (*tool, enabled))
            .collect()
    }

    fn default_tools(name: &str) -> Vec<(&'static str, bool)> {
        SUBAGENT_TOOL_NAMES
            .iter()
            .map(|tool| (*tool, default_subagent_tool_enabled(name, tool)))
            .collect()
    }

    fn build_error(name: &str, description: &str) -> SharedString {
        build_custom_subagent(
            name,
            description,
            "",
            &all_tools(true),
            true,
            None,
            ["reviewer"],
        )
        .map(|_| ())
        .unwrap_err()
    }

    #[test]
    fn requires_name() {
        assert_eq!(build_error("   ", "描述").as_ref(), "请填写子代理名称。");
    }

    #[test]
    fn rejects_invalid_characters() {
        for name in ["my reviewer", "审查", "a/b"] {
            assert_eq!(
                build_error(name, "描述").as_ref(),
                "名称只能包含英文字母、数字、- 和 _。"
            );
        }
    }

    #[test]
    fn rejects_built_in_names() {
        for name in [GENERAL_SUBAGENT_TYPE, SEARCH_SUBAGENT_TYPE] {
            assert!(build_error(name, "描述").contains("内置子代理"));
        }
    }

    #[test]
    fn rejects_duplicate_names() {
        assert!(build_error("reviewer", "描述").contains("已存在"));
    }

    #[test]
    fn editing_keeps_own_name() {
        let (name, _) = build_custom_subagent(
            "reviewer",
            "描述",
            "",
            &all_tools(true),
            true,
            Some("reviewer"),
            ["reviewer"],
        )
        .unwrap();
        assert_eq!(name.as_ref(), "reviewer");
    }

    #[test]
    fn requires_description() {
        assert_eq!(
            build_error("tester", "  ").as_ref(),
            "请填写描述，主代理据此决定何时调用这个子代理。"
        );
    }

    #[test]
    fn builds_trimmed_content() {
        let mut tools = all_tools(true);
        tools[0].1 = false;
        let (name, content) = build_custom_subagent(
            " tester_1 ",
            " 运行测试并汇报失败 ",
            "   ",
            &tools,
            false,
            None,
            ["reviewer"],
        )
        .unwrap();
        assert_eq!(name.as_ref(), "tester_1");
        assert_eq!(content.description, "运行测试并汇报失败");
        assert_eq!(content.instructions, None);
        assert_eq!(content.model, None);
        assert_eq!(content.mcp_tools, Some(false));
        let saved_tools = content.tools.unwrap();
        assert_eq!(saved_tools.len(), SUBAGENT_TOOL_NAMES.len());
        assert_eq!(saved_tools.get(SUBAGENT_TOOL_NAMES[0]), Some(&false));
    }

    #[test]
    fn builtin_defaults_store_no_overrides() {
        assert_eq!(
            build_builtin_overrides(
                SEARCH_SUBAGENT_TYPE,
                SEARCH_SUBAGENT_DESCRIPTION,
                SEARCH_SUBAGENT_INSTRUCTIONS,
                &default_tools(SEARCH_SUBAGENT_TYPE),
                true,
            ),
            None
        );
        assert_eq!(
            build_builtin_overrides(
                GENERAL_SUBAGENT_TYPE,
                "  ",
                "",
                &default_tools(GENERAL_SUBAGENT_TYPE),
                true,
            ),
            None
        );
    }

    #[test]
    fn builtin_changes_store_overrides() {
        let mut tools = default_tools(SEARCH_SUBAGENT_TYPE);
        let terminal = tools
            .iter_mut()
            .find(|(tool, _)| *tool == "terminal")
            .unwrap();
        terminal.1 = false;
        let overrides = build_builtin_overrides(
            SEARCH_SUBAGENT_TYPE,
            "Finds things.",
            "",
            &tools,
            false,
        )
        .unwrap();
        assert_eq!(overrides.description.as_deref(), Some("Finds things."));
        assert_eq!(overrides.instructions.as_deref(), Some(""));
        assert_eq!(overrides.tools.unwrap().get("terminal"), Some(&false));
        assert_eq!(overrides.mcp_tools, Some(false));
    }
}
