use std::rc::Rc;
use std::sync::Arc;

use acp_thread::{AgentModelId, AgentModelInfo, AgentModelList, AgentModelSelector};
use agent_settings::AgentSettings;
use anyhow::{Context as _, Result, anyhow};
use collections::HashSet;
use fs::Fs;
use gpui::{Entity, FocusHandle, Task, WeakEntity};
use language_model::{
    FastModeConfirmation, LanguageModel, LanguageModelEffortLevel, LanguageModelRegistry, Speed,
};
use language_model_selector::effort_slider;
use settings::{LanguageModelSelection, Settings as _, SettingsStore, update_settings_file};
use ui::{PopoverMenuHandle, Switch, SwitchLabelPosition, ToggleState, prelude::*};

use crate::ModelSelectorPopover;
use crate::conversation_view::fast_mode_warning_dismissed;
use crate::model_selector::ModelOptions;

/// The agent panel's model picker, over the `agent.inline_assistant_model`
/// setting. Inline assists send a single request, so only the options that
/// affect it are offered: effort and fast mode, not the context window.
pub(crate) fn inline_model_selector_popover(
    fs: Arc<dyn Fs>,
    focus_handle: FocusHandle,
    window: &mut Window,
    cx: &mut App,
) -> Entity<ModelSelectorPopover> {
    cx.new(|cx| {
        let selector = Rc::new(InlineModelSelector { fs: fs.clone() });
        let mut popover = ModelSelectorPopover::new(
            selector,
            PopoverMenuHandle::default(),
            focus_handle,
            window,
            cx,
        )
        .right_aligned();
        popover.set_model_options(model_options(fs, cx.weak_entity()), cx);
        // The trigger label and the picker read the saved selection, which
        // changes only once the settings file has been written and reloaded.
        cx.observe_global::<SettingsStore>(|_, cx| cx.notify()).detach();
        popover
    })
}

/// Thinking effort and speed for an inline assist request to `model`, matching
/// what the inline assistant's model picker shows.
pub(crate) fn inline_request_options(
    model: &LanguageModel,
    cx: &App,
) -> (Option<String>, Option<Speed>) {
    let effort = effort_levels(model, cx)
        .and_then(|(levels, index)| levels.into_iter().nth(index))
        .map(|level| level.value.to_string());
    let speed = if model.supports_fast_mode() {
        selection_for_model(model, cx).speed
    } else {
        None
    };
    (effort, speed)
}

struct InlineModelSelector {
    fs: Arc<dyn Fs>,
}

impl AgentModelSelector for InlineModelSelector {
    fn list_models(&self, cx: &mut App) -> Task<Result<AgentModelList>> {
        let models = available_models(cx).iter().map(model_info).collect();
        Task::ready(Ok(AgentModelList::Flat(models)))
    }

    fn select_model(&self, model_id: AgentModelId, cx: &mut App) -> Task<Result<()>> {
        let Some(model) = find_model(&model_id, cx) else {
            return Task::ready(Err(anyhow!("未找到模型 {model_id}")));
        };
        save_selection(&model, self.fs.clone(), |_| {}, cx);
        Task::ready(Ok(()))
    }

    fn selected_model(&self, cx: &mut App) -> Task<Result<AgentModelInfo>> {
        Task::ready(
            LanguageModelRegistry::read_global(cx)
                .inline_assistant_model()
                .map(|model| model_info(&model))
                .context("未配置内联助手模型"),
        )
    }

    fn favorite_model_ids(&self, cx: &mut App) -> HashSet<AgentModelId> {
        AgentSettings::get_global(cx)
            .favorite_model_ids()
            .into_iter()
            .map(AgentModelId::from)
            .collect()
    }
}

fn available_models(cx: &App) -> Vec<LanguageModel> {
    LanguageModelRegistry::read_global(cx)
        .visible_providers()
        .into_iter()
        .filter(|provider| provider.is_authenticated(cx))
        .flat_map(|provider| provider.provided_models(cx))
        .collect()
}

fn agent_model_id(model: &LanguageModel) -> AgentModelId {
    AgentModelId::new(format!("{}/{}", model.provider_id().0, model.id().0))
}

fn find_model(model_id: &AgentModelId, cx: &App) -> Option<LanguageModel> {
    available_models(cx)
        .into_iter()
        .find(|model| agent_model_id(model) == *model_id)
}

fn model_info(model: &LanguageModel) -> AgentModelInfo {
    AgentModelInfo {
        id: agent_model_id(model),
        name: model.name().0,
        description: None,
        icon: None,
        is_latest: model.is_latest(),
        cost: model.model_cost_info().map(|cost| cost.to_shared_string()),
        disabled: model.is_disabled(),
    }
}

/// The inline assistant selection when it's for `model`, otherwise the options
/// saved for `model` elsewhere, which the agent panel would use for it.
fn selection_for_model(model: &LanguageModel, cx: &App) -> LanguageModelSelection {
    let settings = AgentSettings::get_global(cx);
    settings
        .inline_assistant_model
        .as_ref()
        .filter(|selection| {
            selection.provider.0 == model.provider_id().0.as_ref()
                && selection.model == model.id().0.as_ref()
        })
        .cloned()
        .unwrap_or_else(|| settings.selection_for_model(model))
}

/// Makes `model` the inline assistant model, with `update` applied to its options.
fn save_selection(
    model: &LanguageModel,
    fs: Arc<dyn Fs>,
    update: impl FnOnce(&mut LanguageModelSelection),
    cx: &App,
) {
    let mut selection = selection_for_model(model, cx);
    selection.context_window = None;
    update(&mut selection);
    update_settings_file(fs, cx, move |settings, _| {
        settings.agent.get_or_insert_default().inline_assistant_model = Some(selection);
    });
}

/// The model's effort levels and the index of the one inline assists use: the
/// saved effort, otherwise the model's default.
fn effort_levels(
    model: &LanguageModel,
    cx: &App,
) -> Option<(Vec<LanguageModelEffortLevel>, usize)> {
    if !model.supports_thinking() {
        return None;
    }
    let levels = model.supported_effort_levels();
    let saved = selection_for_model(model, cx).effort;
    let index = saved
        .and_then(|effort| {
            levels
                .iter()
                .position(|level| level.value.as_ref() == effort.as_str())
        })
        .or_else(|| levels.iter().position(|level| level.is_default))
        .or_else(|| (!levels.is_empty()).then_some(0))?;
    Some((levels, index))
}

fn pending_fast_mode_confirmation(
    model: &LanguageModel,
    cx: &App,
) -> Option<FastModeConfirmation> {
    let provider_id = model.provider_id();
    let confirmation = LanguageModelRegistry::read_global(cx)
        .provider(&provider_id)?
        .fast_mode_confirmation(cx)?;
    (!fast_mode_warning_dismissed(&provider_id, &model.id(), cx)).then_some(confirmation)
}

/// Marks `model_id` as selected in the picker, since changing a model's options
/// also makes it the inline assistant model.
fn show_selected_model(
    popover: &WeakEntity<ModelSelectorPopover>,
    model_id: &AgentModelId,
    cx: &mut App,
) {
    popover
        .update(cx, |popover, cx| popover.show_selected_model(model_id, cx))
        .ok();
}

fn model_options(fs: Arc<dyn Fs>, popover: WeakEntity<ModelSelectorPopover>) -> ModelOptions {
    let effort_fs = fs.clone();
    let effort_popover = popover.clone();
    ModelOptions {
        label: Rc::new(|model_id, cx| {
            let model = find_model(model_id, cx)?;
            let (levels, index) = effort_levels(&model, cx)?;
            levels.into_iter().nth(index).map(|level| level.name)
        }),
        can_edit: Rc::new(|model_id, cx| {
            find_model(model_id, cx).is_some_and(|model| model.supports_fast_mode())
        }),
        render: Rc::new(move |model_id, _window, cx| {
            render_fast_mode_options(model_id, &fs, &popover, cx)
        }),
        render_effort: Rc::new(move |model_id, _window, cx| {
            render_effort(model_id, &effort_fs, &effort_popover, cx)
        }),
        opens_down: Rc::new(|_| true),
    }
}

fn render_effort(
    model_id: &AgentModelId,
    fs: &Arc<dyn Fs>,
    popover: &WeakEntity<ModelSelectorPopover>,
    cx: &mut App,
) -> Option<AnyElement> {
    let model = find_model(model_id, cx)?;
    let (levels, index) = effort_levels(&model, cx)?;
    let fs = fs.clone();
    let popover = popover.clone();
    let model_id = model_id.clone();
    let on_select = move |effort: &SharedString, _window: &mut Window, cx: &mut App| {
        let effort = effort.to_string();
        save_selection(
            &model,
            fs.clone(),
            |selection| selection.effort = Some(effort),
            cx,
        );
        show_selected_model(&popover, &model_id, cx);
    };
    Some(
        effort_slider(
            levels,
            Some(index),
            LabelSize::Custom(rems_from_px(15.4)),
            on_select,
            cx,
        )
        .into_any_element(),
    )
}

fn render_fast_mode_options(
    model_id: &AgentModelId,
    fs: &Arc<dyn Fs>,
    popover: &WeakEntity<ModelSelectorPopover>,
    cx: &mut App,
) -> Option<AnyElement> {
    let model = find_model(model_id, cx)?;
    if !model.supports_fast_mode() {
        return None;
    }
    let is_fast = matches!(selection_for_model(&model, cx).speed, Some(Speed::Fast));
    let confirmation = (!is_fast)
        .then(|| pending_fast_mode_confirmation(&model, cx))
        .flatten();
    let fs = fs.clone();
    let popover = popover.clone();
    let model_id = model_id.clone();

    Some(
        v_flex()
            .p_1()
            .gap_0p5()
            .child(
                div()
                    .px(ui::DynamicSpacing::Base04.rems(cx))
                    .py_1()
                    .child(
                        Label::new("选项")
                            .size(LabelSize::Custom(rems_from_px(15.4)))
                            .color(Color::Muted),
                    ),
            )
            .child(
                Switch::new(
                    "model-fast-mode",
                    if is_fast {
                        ToggleState::Selected
                    } else {
                        ToggleState::Unselected
                    },
                )
                .label("Fast")
                .label_color(Color::Muted)
                .label_position(SwitchLabelPosition::Start)
                .full_width(true)
                .tab_index(0_isize)
                .on_click(move |state, _window, cx| {
                    cx.stop_propagation();
                    let speed = if *state == ToggleState::Selected {
                        Speed::Fast
                    } else {
                        Speed::Standard
                    };
                    save_selection(
                        &model,
                        fs.clone(),
                        |selection| selection.speed = Some(speed),
                        cx,
                    );
                    show_selected_model(&popover, &model_id, cx);
                }),
            )
            .when_some(confirmation, |this, confirmation| {
                this.child(
                    v_flex()
                        .gap_1()
                        .child(
                            Label::new(confirmation.title)
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .child(
                            Label::new(confirmation.message)
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                )
            })
            .into_any_element(),
    )
}
