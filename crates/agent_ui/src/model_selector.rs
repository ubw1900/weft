use std::{rc::Rc, sync::Arc};

use acp_thread::{AgentModelId, AgentModelInfo, AgentModelList, AgentModelSelector};

use anyhow::Result;
use collections::{HashSet, IndexMap};
use gpui::{
    AsyncWindowContext, DismissEvent, FocusHandle, Focusable as _, Subscription, Task,
    TaskExt, WeakEntity,
};
use itertools::Itertools;
use picker::{Picker, PickerDelegate};
use settings::SettingsStore;
use ui::{ButtonLike, Divider, DocumentationAside, IntoElement, prelude::*};
use util::ResultExt;

#[cfg(test)]
use {
    futures::FutureExt, fuzzy_nucleo::StringMatchCandidate, gpui::BackgroundExecutor,
};

#[cfg(test)]
use crate::model_search;
use crate::ui::{ModelSelectorHeader, ModelSelectorListItem, documentation_aside_side};

pub type ModelSelector = Picker<ModelPickerDelegate>;

pub(crate) struct ModelOptions {
    pub label: Rc<dyn Fn(&AgentModelId, &App) -> Option<SharedString>>,
    /// Whether `model_id`'s row offers an Edit button for its options panel.
    pub can_edit: Rc<dyn Fn(&AgentModelId, &App) -> bool>,
    pub render: Rc<dyn Fn(&AgentModelId, &mut Window, &mut App) -> Option<AnyElement>>,
    /// Effort slider row shown at the bottom of the model list.
    pub render_effort: Rc<dyn Fn(&AgentModelId, &mut Window, &mut App) -> Option<AnyElement>>,
    /// Whether the picker opens below its trigger (composer not at the bottom).
    pub opens_down: Rc<dyn Fn(&App) -> bool>,
}

pub fn acp_model_selector(
    selector: Rc<dyn AgentModelSelector>,
    _focus_handle: FocusHandle,
    window: &mut Window,
    cx: &mut Context<ModelSelector>,
) -> ModelSelector {
    let delegate = ModelPickerDelegate::new(selector, window, cx);
    Picker::nonsearchable_list(delegate, window, cx)
        .show_scrollbar(true)
        .initial_width(rems(16.6))
        .popover()
}

enum ModelPickerEntry {
    Separator(SharedString),
    Model(AgentModelInfo, bool),
}

pub struct ModelPickerDelegate {
    pub(crate) model_options: Option<ModelOptions>,
    editing_model: Option<usize>,
    selector: Rc<dyn AgentModelSelector>,
    filtered_entries: Vec<ModelPickerEntry>,
    models: Option<AgentModelList>,
    selected_index: usize,
    keyboard_selection: bool,
    selected_description: Option<(usize, SharedString)>,
    selected_model: Option<AgentModelInfo>,
    favorites: HashSet<AgentModelId>,
    _refresh_models_task: Task<()>,
    _refresh_selected_model_task: Task<()>,
    _settings_subscription: Subscription,
    options_focus_handle: FocusHandle,
    /// Tracks the effort slider so tabbing into it doesn't dismiss the picker.
    effort_focus_handle: FocusHandle,
}

impl ModelPickerDelegate {
    fn new(
        selector: Rc<dyn AgentModelSelector>,
        window: &mut Window,
        cx: &mut Context<ModelSelector>,
    ) -> Self {
        let rx = selector.watch(cx);
        let refresh_models_task = {
            cx.spawn_in(window, {
                async move |this, cx| {
                    async fn refresh(
                        this: &WeakEntity<Picker<ModelPickerDelegate>>,
                        cx: &mut AsyncWindowContext,
                    ) -> Result<()> {
                        let (models_task, selected_model_task) = this.update(cx, |this, cx| {
                            (
                                this.delegate.selector.list_models(cx),
                                this.delegate.selector.selected_model(cx),
                            )
                        })?;

                        let (models, selected_model) =
                            futures::join!(models_task, selected_model_task);

                        this.update_in(cx, |this, window, cx| {
                            let delegate = &mut this.delegate;
                            delegate.selected_model = selected_model.ok();
                            let models = models.ok();
                            // Saving an option can broadcast the same list again. A full
                            // refresh would close the editor and reset the scroll position.
                            if delegate.editing_model.is_some()
                                && let (Some(previous), Some(current)) = (&delegate.models, &models)
                                && same_model_list(previous, current)
                            {
                                cx.notify();
                                return;
                            }
                            delegate.models = models;
                            this.refresh(window, cx)
                        })
                    }

                    refresh(&this, cx).await.log_err();
                    if let Some(mut rx) = rx {
                        while let Ok(()) = rx.recv().await {
                            refresh(&this, cx).await.log_err();
                        }
                    }
                }
            })
        };

        let selector_for_subscription = selector.clone();
        let settings_subscription =
            cx.observe_global_in::<SettingsStore>(window, move |picker, window, cx| {
                // Only refresh if the favorites actually changed to avoid redundant work
                // when other settings are modified (e.g., user editing settings.json)
                let new_favorites = selector_for_subscription.favorite_model_ids(cx);
                if new_favorites != picker.delegate.favorites {
                    picker.delegate.favorites = new_favorites;
                    picker.refresh(window, cx);
                }
            });
        let favorites = selector.favorite_model_ids(cx);
        let options_focus_handle = cx.focus_handle();
        let effort_focus_handle = cx.focus_handle();
        for handle in [&options_focus_handle, &effort_focus_handle] {
            cx.on_focus_out(handle, window, |picker, _, window, cx| {
                if window.is_window_active()
                    && !picker.focus_handle(cx).contains_focused(window, cx)
                {
                    picker.delegate.dismissed(window, cx);
                    cx.emit(DismissEvent);
                }
            })
            .detach();
        }

        Self {
            model_options: None,
            editing_model: None,
            selector,
            filtered_entries: Vec::new(),
            models: None,
            selected_model: None,
            selected_index: 0,
            keyboard_selection: false,
            selected_description: None,
            favorites,
            _refresh_models_task: refresh_models_task,
            _refresh_selected_model_task: Task::ready(()),
            _settings_subscription: settings_subscription,
            options_focus_handle,
            effort_focus_handle,
        }
    }

    pub fn active_model(&self) -> Option<&AgentModelInfo> {
        self.selected_model.as_ref()
    }

    /// Marks `model_id` as the selected model without selecting it in the thread.
    pub(crate) fn show_selected_model(&mut self, model_id: &AgentModelId) {
        let model = match self.models.as_ref() {
            Some(AgentModelList::Flat(models)) => models.iter().find(|model| &model.id == model_id),
            Some(AgentModelList::Grouped(groups)) => groups
                .values()
                .flatten()
                .find(|model| &model.id == model_id),
            None => None,
        };
        if let Some(model) = model.cloned() {
            self.selected_model = Some(model);
        }
    }

    fn opens_down(&self, cx: &App) -> bool {
        self.model_options
            .as_ref()
            .is_some_and(|options| (options.opens_down)(cx))
    }

    /// A zero-height anchor for the options panel of the model being edited,
    /// placed at the picker's top (`at_top`) or bottom edge so the panel sits to
    /// the right of the list and lines up with that edge.
    fn render_options_anchor(
        &self,
        at_top: bool,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        let model_id = match self.filtered_entries.get(self.editing_model?)? {
            ModelPickerEntry::Model(model_info, _) => model_info.id.clone(),
            ModelPickerEntry::Separator(_) => return None,
        };
        let options = (self.model_options.as_ref()?.render)(&model_id, window, cx)?;

        Some(
            div()
                .relative()
                .w_full()
                .h_0()
                .child(
                    // ±1px offsets the picker's border so the edges line up.
                    div()
                        .absolute()
                        .top(if at_top { px(-1.) } else { px(1.) })
                        .left_full()
                        .ml_1()
                        .child(
                            gpui::deferred(
                                gpui::anchored()
                                    .anchor(if at_top {
                                        gpui::Anchor::TopLeft
                                    } else {
                                        gpui::Anchor::BottomLeft
                                    })
                                    .snap_to_window_with_margin(px(8.))
                                    .child(
                                        div()
                                            .id("model-options-panel")
                                            .track_focus(&self.options_focus_handle)
                                            .w(rems(12.5))
                                            .occlude()
                                            .elevation_3(cx)
                                            .bg(crate::conversation_view::ThreadView::chat_surface_bg(cx))
                                            .rounded(rems_from_px(6.))
                                            .border_color(cx.theme().colors().border.opacity(0.75))
                                            .child(options),
                                    ),
                            )
                            .with_priority(2),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Effort slider for the model being edited, otherwise the active model.
    fn render_effort_footer(&self, window: &mut Window, cx: &mut App) -> Option<AnyElement> {
        let model_id = match self
            .editing_model
            .and_then(|ix| self.filtered_entries.get(ix))
        {
            Some(ModelPickerEntry::Model(model_info, _)) => model_info.id.clone(),
            _ => self.selected_model.as_ref()?.id.clone(),
        };
        let slider = (self.model_options.as_ref()?.render_effort)(&model_id, window, cx)?;
        Some(
            div()
                .id("model-effort-slider")
                .track_focus(&self.effort_focus_handle)
                // Keep focus in the picker when clicking with the mouse.
                .on_mouse_down(gpui::MouseButton::Left, |_, window, _| {
                    window.prevent_default()
                })
                .child(slider)
                .into_any_element(),
        )
    }

    pub fn refresh_selected_model(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let selected_model = self.selector.selected_model(cx);
        // Replacing the task drops a refresh that is still waiting, so an older
        // one can't land after a newer one.
        self._refresh_selected_model_task = cx.spawn_in(window, async move |this, cx| {
            let selected_model = selected_model.await.ok();
            this.update_in(cx, |this, window, cx| {
                let delegate = &mut this.delegate;
                let model_changed = delegate.selected_model.as_ref().map(|model| &model.id)
                    != selected_model.as_ref().map(|model| &model.id);
                delegate.selected_model = selected_model;
                // The highlighted row is what Enter picks, so it has to follow the
                // model, and be in view when the picker opens again.
                if model_changed && let Some(index) = delegate.selected_model_index() {
                    let scroll_to_index = delegate.editing_model != Some(index);
                    this.set_selected_index(index, None, scroll_to_index, window, cx);
                }
                cx.notify();
            })
            .ok();
        });
    }

    fn selected_model_index(&self) -> Option<usize> {
        let selected_model = self.selected_model.as_ref()?;
        self.filtered_entries.iter().position(|entry| {
            matches!(entry, ModelPickerEntry::Model(model_info, _) if model_info.id == selected_model.id)
        })
    }

    pub fn favorites_count(&self) -> usize {
        self.favorites.len()
    }

    pub fn cycle_favorite_models(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if self.favorites.is_empty() {
            return;
        }

        let Some(models) = &self.models else {
            return;
        };

        let all_models: Vec<&AgentModelInfo> = match models {
            AgentModelList::Flat(list) => list.iter().collect(),
            AgentModelList::Grouped(index_map) => index_map.values().flatten().collect(),
        };

        let favorite_models: Vec<_> = all_models
            .into_iter()
            .filter(|model| self.favorites.contains(&model.id))
            .unique_by(|model| &model.id)
            .collect();

        if favorite_models.is_empty() {
            return;
        }

        let current_id = self.selected_model.as_ref().map(|m| &m.id);

        let current_index_in_favorites = current_id
            .and_then(|id| favorite_models.iter().position(|m| &m.id == id))
            .unwrap_or(usize::MAX);

        let next_index = if current_index_in_favorites == usize::MAX {
            0
        } else {
            (current_index_in_favorites + 1) % favorite_models.len()
        };

        let next_model = favorite_models[next_index].clone();

        self.selector
            .select_model(next_model.id.clone(), cx)
            .detach_and_log_err(cx);

        self.selected_model = Some(next_model);

        // Keep the picker selection aligned with the newly-selected model
        if let Some(new_index) = self.selected_model_index() {
            self.set_selected_index(new_index, window, cx);
        } else {
            cx.notify();
        }
    }
}

impl PickerDelegate for ModelPickerDelegate {
    type ListItem = AnyElement;

    fn container_background(&self, cx: &App) -> Option<gpui::Hsla> {
        Some(crate::conversation_view::ThreadView::chat_surface_bg(cx))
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
        self.filtered_entries.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, ix: usize, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.selected_index = ix.min(self.filtered_entries.len().saturating_sub(1));
        self.keyboard_selection = true;
        cx.notify();
    }

    fn set_hovered_index(&mut self, ix: usize, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.selected_index = ix.min(self.filtered_entries.len().saturating_sub(1));
        self.keyboard_selection = false;
        cx.notify();
    }

    fn can_select(&self, ix: usize, _window: &mut Window, _cx: &mut Context<Picker<Self>>) -> bool {
        match self.filtered_entries.get(ix) {
            Some(ModelPickerEntry::Model(_, _)) => true,
            Some(ModelPickerEntry::Separator(_)) | None => false,
        }
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "".into()
    }

    fn update_matches(
        &mut self,
        _query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        self.editing_model = None;
        let models = self
            .models
            .clone()
            .unwrap_or_else(|| AgentModelList::Flat(Vec::new()));

        cx.spawn_in(window, async move |this, cx| {
            this.update_in(cx, |this, window, cx| {
                this.delegate.filtered_entries =
                    info_list_to_picker_entries(models, &HashSet::default());
                let new_index = this.delegate.selected_model_index().unwrap_or(0);
                this.set_selected_index(new_index, Some(picker::Direction::Down), true, window, cx);
                this.delegate.keyboard_selection = false;
                cx.notify();
            })
            .ok();
        })
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if let Some(ModelPickerEntry::Model(model_info, _)) =
            self.filtered_entries.get(self.selected_index)
            && model_info.disabled.is_none()
        {
            if secondary {
                self.selector.mark_thread_only(cx);
            }
            self.selector
                .select_model(model_info.id.clone(), cx)
                .detach_and_log_err(cx);
            self.selected_model = Some(model_info.clone());
            let current_index = self.selected_index;
            self.set_selected_index(current_index, window, cx);
            self.dismissed(window, cx);

            cx.emit(DismissEvent);
        }
    }

    fn dismissed(&mut self, _window: &mut Window, _cx: &mut Context<Picker<Self>>) {
        self.editing_model = None;
        self.keyboard_selection = false;
    }

    fn has_another_open_menu(&self, window: &Window, cx: &App) -> bool {
        self.options_focus_handle.contains_focused(window, cx)
            || self.effort_focus_handle.contains_focused(window, cx)
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        match self.filtered_entries.get(ix)? {
            ModelPickerEntry::Separator(title) => {
                Some(ModelSelectorHeader::new(title, ix > 0).into_any_element())
            }
            ModelPickerEntry::Model(model_info, _) => {
                let is_selected = self
                    .selected_model
                    .as_ref()
                    .is_some_and(|selected| selected.id == model_info.id);
                let is_editing = self.editing_model == Some(ix);
                let can_edit = self
                    .model_options
                    .as_ref()
                    .is_some_and(|options| (options.can_edit)(&model_info.id, cx));
                let detail = self
                    .model_options
                    .as_ref()
                    .and_then(|options| (options.label)(&model_info.id, cx));
                Some(
                    div()
                        .id(("model-picker-menu-child", ix))
                        .when_some(model_info.description.clone(), |this, description| {
                            this.on_hover(cx.listener(move |menu, hovered, _, cx| {
                                if *hovered {
                                    menu.delegate.selected_description =
                                        Some((ix, description.clone()));
                                } else if matches!(menu.delegate.selected_description, Some((id, _)) if id == ix) {
                                    menu.delegate.selected_description = None;
                                }
                                cx.notify();
                            }))
                        })
                        .child(
                            ModelSelectorListItem::new(ix, model_info.name.clone())
                                .spacious()
                                .detail(detail)
                                .disabled(model_info.disabled.clone())
                                .is_selected(is_selected)
                                .is_focused(selected && self.keyboard_selection)
                                .when(can_edit, |this| {
                                    this.on_edit(
                                        is_editing,
                                        cx.listener(move |picker, _, window, cx| {
                                            picker.delegate.editing_model = if is_editing {
                                                None
                                            } else {
                                                Some(ix)
                                            };
                                            picker.set_selected_index(ix, None, false, window, cx);
                                            if is_editing {
                                                picker.focus(window, cx);
                                            }
                                            cx.notify();
                                        }),
                                    )
                                }),
                        )
                        .into_any_element(),
                )
            }
        }
    }

    fn render_header(
        &self,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        let anchor = self
            .opens_down(cx)
            .then(|| self.render_options_anchor(true, window, cx))
            .flatten();
        Some(
            v_flex()
                .flex_none()
                .children(anchor)
                .child(
                    div().p_1().child(
                        ButtonLike::new("add-models")
                            .aria_label("添加模型")
                            .full_width()
                            .height(rems_from_px(28_f32).into())
                            .style(ButtonStyle::Filled)
                            .child(
                                h_flex().w_full().px_1().child(
                                    Label::new("添加模型")
                                        .size(LabelSize::Custom(rems_from_px(15.4_f32)))
                                        .color(Color::Muted),
                                ),
                            )
                            .on_click(cx.listener(|picker, _, window, cx| {
                                picker.delegate.dismissed(window, cx);
                                cx.emit(DismissEvent);
                                window.dispatch_action(
                                    Box::new(zed_actions::OpenSettingsPage {
                                        page: "模型配置".to_string(),
                                        target: Some(zed_actions::OpenSettingsAtTarget::User),
                                    }),
                                    cx,
                                );
                            })),
                    ),
                )
                .child(Divider::horizontal())
                .into_any_element(),
        )
    }

    // Effort slider row; when the picker opens upward, the options panel anchor
    // goes below it so the panel lines up with the picker's bottom edge.
    fn render_footer(
        &self,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        let effort = self.render_effort_footer(window, cx);
        let anchor = (!self.opens_down(cx))
            .then(|| self.render_options_anchor(false, window, cx))
            .flatten();
        if effort.is_none() && anchor.is_none() {
            return None;
        }
        Some(
            v_flex()
                .children(effort)
                .children(anchor)
                .into_any_element(),
        )
    }

    fn documentation_aside(
        &self,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<ui::DocumentationAside> {
        if self.editing_model.is_some() {
            return None;
        }
        self.selected_description.as_ref().map(|(_, description)| {
            let description = description.clone();

            let side = documentation_aside_side(cx);

            DocumentationAside::new(
                side,
                Rc::new(move |_| Label::new(description.clone()).into_any_element()),
            )
        })
    }

    fn documentation_aside_index(&self) -> Option<usize> {
        self.selected_description.as_ref().map(|(ix, _)| *ix)
    }
}

fn same_model_list(previous: &AgentModelList, current: &AgentModelList) -> bool {
    match (previous, current) {
        (AgentModelList::Flat(previous), AgentModelList::Flat(current)) => previous == current,
        (AgentModelList::Grouped(previous), AgentModelList::Grouped(current)) => {
            // IndexMap equality ignores group order, but the picker displays it.
            previous.iter().eq(current.iter())
        }
        _ => false,
    }
}

const MIN_MODEL_GROUP_SIZE: usize = 3;
const OTHER_MODEL_GROUP_NAME: &str = "其他";

fn matches_family_prefix(value: &str, prefix: &str) -> bool {
    let Some(rest) = value.strip_prefix(prefix) else {
        return false;
    };
    rest.is_empty()
        || rest.starts_with(|character: char| {
            matches!(character, '-' | '_' | ' ' | '.' | ':') || character.is_ascii_digit()
        })
}

fn matches_token_prefix(value: &str, prefix: &str) -> bool {
    let Some(rest) = value.strip_prefix(prefix) else {
        return false;
    };
    rest.is_empty()
        || rest.starts_with(|character: char| matches!(character, '-' | '_' | ' ' | '.' | ':'))
}

fn model_family_group(model: &AgentModelInfo) -> Option<SharedString> {
    let base_name = model
        .name
        .rsplit('/')
        .find(|segment| !segment.trim().is_empty())
        .unwrap_or(model.name.as_ref())
        .trim();
    if base_name.is_empty() {
        return None;
    }

    let normalized = base_name.to_ascii_lowercase();

    let known_family = if matches_family_prefix(&normalized, "gpt") {
        Some("GPT")
    } else if matches_family_prefix(&normalized, "claude") {
        Some("Claude")
    } else if matches_family_prefix(&normalized, "gemini") {
        Some("Gemini")
    } else if matches_family_prefix(&normalized, "deepseek") {
        Some("DeepSeek")
    } else if matches_family_prefix(&normalized, "kimi")
        || matches_family_prefix(&normalized, "moonshot")
    {
        Some("Kimi")
    } else if matches_family_prefix(&normalized, "qwen")
        || matches_family_prefix(&normalized, "qwq")
    {
        Some("Qwen")
    } else if matches_family_prefix(&normalized, "glm")
        || matches_family_prefix(&normalized, "chatglm")
    {
        Some("GLM")
    } else if matches_family_prefix(&normalized, "llama") {
        Some("Llama")
    } else if matches_family_prefix(&normalized, "mistral")
        || matches_family_prefix(&normalized, "mixtral")
        || matches_family_prefix(&normalized, "codestral")
        || matches_family_prefix(&normalized, "devstral")
    {
        Some("Mistral")
    } else if matches_family_prefix(&normalized, "grok") {
        Some("Grok")
    } else if matches_family_prefix(&normalized, "minimax")
        || matches_family_prefix(&normalized, "abab")
    {
        Some("MiniMax")
    } else if matches_family_prefix(&normalized, "doubao") {
        Some("Doubao")
    } else if matches_family_prefix(&normalized, "hunyuan") {
        Some("Hunyuan")
    } else if matches_family_prefix(&normalized, "ernie") {
        Some("ERNIE")
    } else if matches_token_prefix(&normalized, "o1")
        || matches_token_prefix(&normalized, "o3")
        || matches_token_prefix(&normalized, "o4")
    {
        Some("OpenAI")
    } else if matches_token_prefix(&normalized, "yi") {
        Some("Yi")
    } else if matches_token_prefix(&normalized, "step") {
        Some("Step")
    } else if matches_token_prefix(&normalized, "nova") {
        Some("Nova")
    } else if matches_token_prefix(&normalized, "command") {
        Some("Command")
    } else if matches_token_prefix(&normalized, "sonar") {
        Some("Sonar")
    } else {
        None
    };

    if let Some(family) = known_family {
        return Some(family.into());
    }

    let first_token = normalized
        .split(['-', '_', ' ', '.', ':'])
        .next()
        .unwrap_or_default();
    if first_token.len() >= 2
        && first_token
            .chars()
            .all(|character| character.is_ascii_alphabetic())
    {
        let mut characters = first_token.chars();
        let first_character = characters.next()?;
        let mut title = String::with_capacity(first_token.len());
        title.push(first_character.to_ascii_uppercase());
        title.push_str(characters.as_str());
        return Some(title.into());
    }

    None
}

fn append_grouped_models(
    entries: &mut Vec<ModelPickerEntry>,
    regular_models: Vec<AgentModelInfo>,
    antigravity_models: Vec<AgentModelInfo>,
    favorites: &HashSet<AgentModelId>,
) {
    let mut family_groups: IndexMap<SharedString, Vec<AgentModelInfo>> = IndexMap::default();
    let mut other_models = Vec::new();

    for model in regular_models {
        if let Some(family) = model_family_group(&model) {
            family_groups.entry(family).or_default().push(model);
        } else {
            other_models.push(model);
        }
    }

    for (family, models) in family_groups {
        if models.len() >= MIN_MODEL_GROUP_SIZE {
            entries.push(ModelPickerEntry::Separator(family));
            for model in models {
                let is_favorite = favorites.contains(&model.id);
                entries.push(ModelPickerEntry::Model(model, is_favorite));
            }
        } else {
            other_models.extend(models);
        }
    }

    if !other_models.is_empty() {
        entries.push(ModelPickerEntry::Separator(OTHER_MODEL_GROUP_NAME.into()));
        for model in other_models {
            let is_favorite = favorites.contains(&model.id);
            entries.push(ModelPickerEntry::Model(model, is_favorite));
        }
    }

    if !antigravity_models.is_empty() {
        entries.push(ModelPickerEntry::Separator(
            agent_servers::ANTIGRAVITY_NAME.into(),
        ));
        for model in antigravity_models {
            let is_favorite = favorites.contains(&model.id);
            entries.push(ModelPickerEntry::Model(model, is_favorite));
        }
    }
}

fn info_list_to_picker_entries(
    model_list: AgentModelList,
    favorites: &HashSet<AgentModelId>,
) -> Vec<ModelPickerEntry> {
    let mut entries = Vec::new();

    let all_models: Vec<_> = match &model_list {
        AgentModelList::Flat(list) => list.iter().collect(),
        AgentModelList::Grouped(index_map) => index_map.values().flatten().collect(),
    };

    let favorite_models: Vec<_> = all_models
        .iter()
        .filter(|model| favorites.contains(&model.id))
        .unique_by(|model| &model.id)
        .collect();

    if !favorite_models.is_empty() {
        entries.push(ModelPickerEntry::Separator("收藏".into()));
        for model in favorite_models {
            entries.push(ModelPickerEntry::Model((*model).clone(), true));
        }
    }

    let (regular_models, antigravity_models) = match model_list {
        AgentModelList::Flat(list) => (list, Vec::new()),
        AgentModelList::Grouped(index_map) => {
            let mut regular_models = Vec::new();
            let mut antigravity_models = Vec::new();
            for (group, models) in index_map {
                if group.0.as_ref() == agent_servers::ANTIGRAVITY_NAME {
                    antigravity_models.extend(models);
                } else {
                    regular_models.extend(models);
                }
            }
            (regular_models, antigravity_models)
        }
    };

    append_grouped_models(&mut entries, regular_models, antigravity_models, favorites);

    entries
}

#[cfg(test)]
async fn fuzzy_search(
    model_list: AgentModelList,
    query: String,
    executor: BackgroundExecutor,
) -> AgentModelList {
    async fn fuzzy_search_list(
        model_list: Vec<AgentModelInfo>,
        group_name: Option<SharedString>,
        query: &str,
        executor: BackgroundExecutor,
    ) -> Vec<AgentModelInfo> {
        model_search::search(model_list, query, executor, move |index, model| {
            (
                StringMatchCandidate::new(index, model.name.clone()),
                StringMatchCandidate::new(
                    index,
                    format!(
                        "{} {}",
                        model.name,
                        group_name.as_deref().unwrap_or_default()
                    ),
                ),
            )
        })
        .await
    }

    match model_list {
        AgentModelList::Flat(model_list) => {
            AgentModelList::Flat(fuzzy_search_list(model_list, None, &query, executor).await)
        }
        AgentModelList::Grouped(index_map) => {
            let groups =
                futures::future::join_all(index_map.into_iter().map(|(group_name, models)| {
                    fuzzy_search_list(models, Some(group_name.0.clone()), &query, executor.clone())
                        .map(|results| (group_name, results))
                }))
                .await;
            AgentModelList::Grouped(IndexMap::from_iter(
                groups
                    .into_iter()
                    .filter(|(_, results)| !results.is_empty()),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui::{App, TestAppContext, VisualTestContext};
    use std::cell::{Cell, RefCell};

    use super::*;

    fn create_model_list(grouped_models: Vec<(&str, Vec<&str>)>) -> AgentModelList {
        AgentModelList::Grouped(IndexMap::from_iter(grouped_models.into_iter().map(
            |(group, models)| {
                (
                    acp_thread::AgentModelGroupName(group.to_string().into()),
                    models
                        .into_iter()
                        .map(|model| acp_thread::AgentModelInfo {
                            id: AgentModelId::new(model),
                            name: model.to_string().into(),
                            description: None,
                            icon: None,
                            is_latest: false,
                            disabled: None,
                            cost: None,
                        })
                        .collect::<Vec<_>>(),
                )
            },
        )))
    }

    fn assert_models_eq(result: AgentModelList, expected: Vec<(&str, Vec<&str>)>) {
        let AgentModelList::Grouped(groups) = result else {
            panic!("Expected LanguageModelInfoList::Grouped, got {:?}", result);
        };

        assert_eq!(
            groups.len(),
            expected.len(),
            "Number of groups doesn't match"
        );

        for (i, (expected_group, expected_models)) in expected.iter().enumerate() {
            let (actual_group, actual_models) = groups.get_index(i).unwrap();
            assert_eq!(
                actual_group.0.as_ref(),
                *expected_group,
                "Group at position {} doesn't match expected group",
                i
            );
            assert_eq!(
                actual_models.len(),
                expected_models.len(),
                "Number of models in group {} doesn't match",
                expected_group
            );

            for (j, expected_model_name) in expected_models.iter().enumerate() {
                assert_eq!(
                    actual_models[j].name, *expected_model_name,
                    "Model at position {} in group {} doesn't match expected model",
                    j, expected_group
                );
            }
        }
    }

    fn create_favorites(models: Vec<&str>) -> HashSet<AgentModelId> {
        models.into_iter().map(AgentModelId::new).collect()
    }

    fn get_entry_model_ids(entries: &[ModelPickerEntry]) -> Vec<&str> {
        entries
            .iter()
            .filter_map(|entry| match entry {
                ModelPickerEntry::Model(info, _) => Some(info.id.as_ref()),
                _ => None,
            })
            .collect()
    }

    #[gpui::test]
    fn confirming_model_selects_it_and_secondary_makes_the_thread_thread_only(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });

        let model_selector = Rc::new(TestModelSelector::new());

        let window_handle = cx.add_window({
            let model_selector = model_selector.clone();
            move |window, cx| {
                let selector: Rc<dyn AgentModelSelector> = model_selector;
                acp_model_selector(selector, cx.focus_handle(), window, cx)
            }
        });
        cx.run_until_parked();

        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        for (secondary, expected_thread_only_marks) in [(false, 0), (true, 1)] {
            window_handle
                .update(&mut cx, |picker, window, cx| {
                    let manual_index = picker
                        .delegate
                        .filtered_entries
                        .iter()
                        .position(|entry| {
                            matches!(
                                entry,
                                ModelPickerEntry::Model(model, _) if model.id == AgentModelId::new("manual")
                            )
                        })
                        .expect("manual model should be present");
                    picker.delegate.set_selected_index(manual_index, window, cx);
                    picker.delegate.confirm(secondary, window, cx);
                })
                .unwrap();

            assert_eq!(
                model_selector.selected_models.borrow_mut().split_off(0),
                [AgentModelId::new("manual")]
            );
            assert_eq!(
                model_selector.thread_only_marks.get(),
                expected_thread_only_marks
            );
        }
    }

    #[gpui::test]
    fn highlighted_row_follows_a_model_changed_outside_the_picker(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });

        // Enough models that the list has to scroll to show the last one.
        let model_selector = Rc::new(TestModelSelector::with_extra_models(100));
        let top_model = model_selector.models[2].clone();

        let window_handle = cx.add_window({
            let model_selector = model_selector.clone();
            move |window, cx| {
                let selector: Rc<dyn AgentModelSelector> = model_selector;
                acp_model_selector(selector, cx.focus_handle(), window, cx)
            }
        });
        cx.run_until_parked();

        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        window_handle
            .update(&mut cx, |picker, window, cx| {
                let last_index = picker.delegate.filtered_entries.len() - 1;
                picker.set_selected_index(last_index, None, true, window, cx);
                picker.delegate.confirm(false, window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let bottom_scroll_top = window_handle
            .update(&mut cx, |picker, _window, _cx| {
                let scroll_top = picker.logical_scroll_top_index();
                assert!(scroll_top > 0);
                scroll_top
            })
            .unwrap();

        *model_selector.selected_model.borrow_mut() = top_model.clone();
        window_handle
            .update(&mut cx, |picker, window, cx| {
                picker.delegate.refresh_selected_model(window, cx);
            })
            .unwrap();
        cx.run_until_parked();

        window_handle
            .update(&mut cx, |picker, _window, _cx| {
                let delegate = &picker.delegate;
                assert_eq!(
                    delegate.active_model().map(|model| &model.id),
                    Some(&top_model.id)
                );
                assert!(matches!(
                    delegate.filtered_entries.get(delegate.selected_index),
                    Some(ModelPickerEntry::Model(model, _)) if model.id == top_model.id
                ));
                assert!(picker.logical_scroll_top_index() < bottom_scroll_top);
                assert!(picker.logical_scroll_top_index() <= 1);
            })
            .unwrap();
    }

    struct TestModelSelector {
        models: Vec<AgentModelInfo>,
        selected_model: RefCell<AgentModelInfo>,
        selected_models: RefCell<Vec<AgentModelId>>,
        thread_only_marks: Cell<usize>,
    }

    impl TestModelSelector {
        fn new() -> Self {
            Self::with_extra_models(0)
        }

        fn with_extra_models(count: usize) -> Self {
            let mut models = vec![
                AgentModelInfo {
                    id: AgentModelId::new("auto"),
                    name: "自动".into(),
                    description: None,
                    icon: None,
                    is_latest: false,
                    disabled: None,
                    cost: None,
                },
                AgentModelInfo {
                    id: AgentModelId::new("manual"),
                    name: "手动".into(),
                    description: None,
                    icon: None,
                    is_latest: false,
                    disabled: None,
                    cost: None,
                },
            ];
            models.extend((0..count).map(|index| AgentModelInfo {
                id: AgentModelId::new(format!("extra-{index}")),
                name: format!("Extra {index}").into(),
                description: None,
                icon: None,
                is_latest: false,
                disabled: None,
                cost: None,
            }));

            Self {
                selected_model: RefCell::new(models[0].clone()),
                models,
                selected_models: RefCell::new(Vec::new()),
                thread_only_marks: Cell::new(0),
            }
        }
    }

    impl AgentModelSelector for TestModelSelector {
        fn list_models(&self, _cx: &mut App) -> Task<Result<AgentModelList>> {
            Task::ready(Ok(AgentModelList::Flat(self.models.clone())))
        }

        fn select_model(&self, model_id: AgentModelId, _cx: &mut App) -> Task<Result<()>> {
            self.selected_models.borrow_mut().push(model_id.clone());
            if let Some(model) = self.models.iter().find(|model| model.id == model_id) {
                *self.selected_model.borrow_mut() = model.clone();
            }
            Task::ready(Ok(()))
        }

        fn mark_thread_only(&self, _cx: &mut App) {
            self.thread_only_marks.set(self.thread_only_marks.get() + 1);
        }

        fn selected_model(&self, _cx: &mut App) -> Task<Result<AgentModelInfo>> {
            Task::ready(Ok(self.selected_model.borrow().clone()))
        }
    }

    fn get_entry_labels(entries: &[ModelPickerEntry]) -> Vec<&str> {
        entries
            .iter()
            .map(|entry| match entry {
                ModelPickerEntry::Model(info, _) => info.id.as_ref(),
                ModelPickerEntry::Separator(s) => &s,
            })
            .collect()
    }

    #[gpui::test]
    async fn test_fuzzy_match(cx: &mut TestAppContext) {
        let models = create_model_list(vec![
            (
                "zed",
                vec![
                    "Claude 3.7 Sonnet",
                    "Claude 3.7 Sonnet Thinking",
                    "gpt-5",
                    "gpt-5-mini",
                ],
            ),
            ("openai", vec!["gpt-3.5-turbo", "gpt-5", "gpt-5-mini"]),
            ("ollama", vec!["mistral", "deepseek"]),
        ]);

        // Results should preserve models order whenever possible.
        // In the case below, `zed/gpt-5-mini` and `openai/gpt-5-mini` have identical
        // similarity scores, but `zed/gpt-5-mini` was higher in the models list,
        // so it should appear first in the results.
        let results = fuzzy_search(models.clone(), "mini".into(), cx.executor()).await;
        assert_models_eq(
            results,
            vec![("zed", vec!["gpt-5-mini"]), ("openai", vec!["gpt-5-mini"])],
        );

        // Fuzzy search - test with specific model name
        let results = fuzzy_search(models.clone(), "mistral".into(), cx.executor()).await;
        assert_models_eq(results, vec![("ollama", vec!["mistral"])]);

        let models = create_model_list(vec![
            ("OpenAI", vec!["GPT-5.6 Sol"]),
            ("Anthropic", vec!["Claude Sonnet 4"]),
        ]);
        let results = fuzzy_search(models.clone(), "GPT 5.6".into(), cx.executor()).await;
        assert_models_eq(results, vec![("OpenAI", vec!["GPT-5.6 Sol"])]);

        let results = fuzzy_search(models.clone(), "openai 5.6".into(), cx.executor()).await;
        assert_models_eq(results, vec![("OpenAI", vec!["GPT-5.6 Sol"])]);

        let results = fuzzy_search(models, "openai".into(), cx.executor()).await;
        assert_models_eq(results, vec![("OpenAI", vec!["GPT-5.6 Sol"])]);
    }

    #[gpui::test]
    async fn test_fuzzy_match_prioritizes_names_over_group(cx: &mut TestAppContext) {
        let models = create_model_list(vec![(
            "High Provider",
            vec!["Reasoner", "Extra High", "High"],
        )]);

        let results = fuzzy_search(models, "high".into(), cx.executor()).await;
        assert_models_eq(
            results,
            vec![("High Provider", vec!["High", "Extra High", "Reasoner"])],
        );
    }

    #[gpui::test(iterations = 20)]
    async fn test_model_search_builds_candidates_in_background(executor: BackgroundExecutor) {
        let background_executor = executor.clone();
        let results = model_search::search(
            vec!["High".to_string()],
            "high",
            executor,
            move |index, name| {
                assert!(!background_executor.is_main_thread());
                (
                    StringMatchCandidate::new(index, name.clone()),
                    StringMatchCandidate::new(index, name.clone()),
                )
            },
        )
        .await;

        assert_eq!(results, ["High"]);
    }

    #[gpui::test]
    fn test_favorites_section_appears_when_favorites_exist(_cx: &mut TestAppContext) {
        let models = create_model_list(vec![
            ("zed", vec!["zed/claude", "zed/gemini"]),
            ("openai", vec!["openai/gpt-5"]),
        ]);
        let favorites = create_favorites(vec!["zed/gemini"]);

        let entries = info_list_to_picker_entries(models, &favorites);

        assert!(matches!(
            entries.first(),
            Some(ModelPickerEntry::Separator(s)) if s == "收藏"
        ));

        let model_ids = get_entry_model_ids(&entries);
        assert_eq!(model_ids[0], "zed/gemini");
    }

    #[gpui::test]
    fn test_no_favorites_section_when_no_favorites(_cx: &mut TestAppContext) {
        let models = create_model_list(vec![("zed", vec!["zed/claude", "zed/gemini"])]);
        let favorites = create_favorites(vec![]);

        let entries = info_list_to_picker_entries(models, &favorites);

        assert!(!entries.iter().any(|entry| matches!(
            entry,
            ModelPickerEntry::Separator(title) if title == "收藏"
        )));
        assert_eq!(
            get_entry_labels(&entries),
            vec!["其他", "zed/claude", "zed/gemini"]
        );
    }

    #[gpui::test]
    fn test_models_have_correct_actions(_cx: &mut TestAppContext) {
        let models = create_model_list(vec![
            ("zed", vec!["zed/claude", "zed/gemini"]),
            ("openai", vec!["openai/gpt-5"]),
        ]);
        let favorites = create_favorites(vec!["zed/claude"]);

        let entries = info_list_to_picker_entries(models, &favorites);

        for entry in &entries {
            if let ModelPickerEntry::Model(info, is_favorite) = entry {
                if info.id.as_ref() == "zed/claude" {
                    assert!(is_favorite, "zed/claude should be a favorite");
                } else {
                    assert!(!is_favorite, "{} should not be a favorite", info.id);
                }
            }
        }
    }

    #[gpui::test]
    fn test_favorites_appear_in_both_sections(_cx: &mut TestAppContext) {
        let models = create_model_list(vec![
            ("zed", vec!["zed/claude", "zed/gemini"]),
            ("openai", vec!["openai/gpt-5", "openai/gpt-4"]),
        ]);
        let favorites = create_favorites(vec!["zed/gemini", "openai/gpt-5"]);

        let entries = info_list_to_picker_entries(models, &favorites);
        let model_ids = get_entry_model_ids(&entries);

        assert_eq!(model_ids[0], "zed/gemini");
        assert_eq!(model_ids[1], "openai/gpt-5");

        assert!(model_ids[2..].contains(&"zed/gemini"));
        assert!(model_ids[2..].contains(&"openai/gpt-5"));
    }

    #[gpui::test]
    fn test_favorites_are_not_duplicated_when_repeated_in_other_sections(_cx: &mut TestAppContext) {
        let models = create_model_list(vec![
            ("推荐", vec!["zed/claude", "anthropic/claude"]),
            ("Zed", vec!["zed/claude", "zed/gpt-5"]),
            ("Antropic", vec!["anthropic/claude"]),
            ("OpenAI", vec!["openai/gpt-5"]),
        ]);

        let favorites = create_favorites(vec!["zed/claude"]);

        let entries = info_list_to_picker_entries(models, &favorites);
        let labels = get_entry_labels(&entries);

        assert_eq!(
            labels,
            vec![
                "收藏",
                "zed/claude",
                "Claude",
                "zed/claude",
                "anthropic/claude",
                "zed/claude",
                "anthropic/claude",
                "其他",
                "zed/gpt-5",
                "openai/gpt-5",
            ]
        );
    }

    #[gpui::test]
    fn test_flat_model_list_with_favorites(_cx: &mut TestAppContext) {
        let models = AgentModelList::Flat(vec![
            acp_thread::AgentModelInfo {
                id: AgentModelId::new("zed/claude"),
                name: "Claude".into(),
                description: None,
                icon: None,
                is_latest: false,
                disabled: None,
                cost: None,
            },
            acp_thread::AgentModelInfo {
                id: AgentModelId::new("zed/gemini"),
                name: "Gemini".into(),
                description: None,
                icon: None,
                is_latest: false,
                disabled: None,
                cost: None,
            },
        ]);
        let favorites = create_favorites(vec!["zed/gemini"]);

        let entries = info_list_to_picker_entries(models, &favorites);

        assert!(matches!(
            entries.first(),
            Some(ModelPickerEntry::Separator(s)) if s == "收藏"
        ));

        assert!(entries.iter().any(|e| matches!(
            e,
            ModelPickerEntry::Separator(s) if s == "其他"
        )));
    }

    #[gpui::test]
    fn test_favorites_count_returns_correct_count(_cx: &mut TestAppContext) {
        let empty_favorites: HashSet<AgentModelId> = HashSet::default();
        assert_eq!(empty_favorites.len(), 0);

        let one_favorite = create_favorites(vec!["model-a"]);
        assert_eq!(one_favorite.len(), 1);

        let multiple_favorites = create_favorites(vec!["model-a", "model-b", "model-c"]);
        assert_eq!(multiple_favorites.len(), 3);

        let with_duplicates = create_favorites(vec!["model-a", "model-a", "model-b"]);
        assert_eq!(with_duplicates.len(), 2);
    }

    #[gpui::test]
    fn test_is_favorite_flag_set_correctly_in_entries(_cx: &mut TestAppContext) {
        let models = AgentModelList::Flat(vec![
            acp_thread::AgentModelInfo {
                id: AgentModelId::new("favorite-model"),
                name: "收藏".into(),
                description: None,
                icon: None,
                is_latest: false,
                disabled: None,
                cost: None,
            },
            acp_thread::AgentModelInfo {
                id: AgentModelId::new("regular-model"),
                name: "普通".into(),
                description: None,
                icon: None,
                is_latest: false,
                disabled: None,
                cost: None,
            },
        ]);
        let favorites = create_favorites(vec!["favorite-model"]);

        let entries = info_list_to_picker_entries(models, &favorites);

        for entry in &entries {
            if let ModelPickerEntry::Model(info, is_favorite) = entry {
                if info.id.as_ref() == "favorite-model" {
                    assert!(*is_favorite, "favorite-model should have is_favorite=true");
                } else if info.id.as_ref() == "regular-model" {
                    assert!(!*is_favorite, "regular-model should have is_favorite=false");
                }
            }
        }
    }

    #[gpui::test]
    fn test_groups_models_by_family_with_threshold_and_antigravity(_cx: &mut TestAppContext) {
        let models = create_model_list(vec![
            (
                "custom-provider",
                vec![
                    "kimi-k3.2-flash",
                    "deepseek-flash",
                    "muse-ember-1.1-free",
                    "deepseek-v4.1-flash-free",
                    "gpt-6.1-terra",
                    "gpt-6.1-sol",
                    "gpt-6.3-astra",
                    "gpt-5.6-luna",
                    "gpt-6.3-astra-2",
                ],
            ),
            (
                agent_servers::ANTIGRAVITY_NAME,
                vec!["gemini-4-neon", "gemini-helium"],
            ),
        ]);

        let entries = info_list_to_picker_entries(models, &HashSet::default());

        assert_eq!(
            get_entry_labels(&entries),
            vec![
                "GPT",
                "gpt-6.1-terra",
                "gpt-6.1-sol",
                "gpt-6.3-astra",
                "gpt-5.6-luna",
                "gpt-6.3-astra-2",
                "其他",
                "kimi-k3.2-flash",
                "deepseek-flash",
                "deepseek-v4.1-flash-free",
                "muse-ember-1.1-free",
                agent_servers::ANTIGRAVITY_NAME,
                "gemini-4-neon",
                "gemini-helium",
            ]
        );
    }

    #[gpui::test]
    fn test_other_section_shown_when_only_small_groups_exist(_cx: &mut TestAppContext) {
        let models = create_model_list(vec![(
            "custom-provider",
            vec!["kimi-k3.2-flash", "deepseek-flash"],
        )]);

        let entries = info_list_to_picker_entries(models, &HashSet::default());

        assert_eq!(
            get_entry_labels(&entries),
            vec!["其他", "kimi-k3.2-flash", "deepseek-flash"]
        );
    }

    #[gpui::test]
    fn test_model_family_group_normalization_and_fallback(_cx: &mut TestAppContext) {
        let models = create_model_list(vec![(
            "aggregator",
            vec![
                "openai/gpt-5",
                "GPT-5.6 Sol",
                "gpt4o",
                "muse-ember-1.1-free",
                "muse-pro",
                "muse-mini",
                "deepseek/deepseek-r1",
                "DeepSeek-V3",
            ],
        )]);

        let entries = info_list_to_picker_entries(models, &HashSet::default());

        assert_eq!(
            get_entry_labels(&entries),
            vec![
                "GPT",
                "openai/gpt-5",
                "GPT-5.6 Sol",
                "gpt4o",
                "Muse",
                "muse-ember-1.1-free",
                "muse-pro",
                "muse-mini",
                "其他",
                "deepseek/deepseek-r1",
                "DeepSeek-V3",
            ]
        );
    }
}
