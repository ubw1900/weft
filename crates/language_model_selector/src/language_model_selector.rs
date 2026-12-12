use std::sync::Arc;

use agent_settings::AgentSettings;
use collections::{HashMap, HashSet};
use gpui::{Anchor, AnyElement, App, DismissEvent, Entity, Point, Subscription, Task};
use language_model::{
    IconOrSvg, LanguageModel, LanguageModelId, LanguageModelProvider, LanguageModelProviderId,
    LanguageModelRegistry,
};
use picker::popover_menu::PickerPopoverMenu;
use picker::{Picker, PickerDelegate};
use settings::Settings;
use ui::{PopoverMenuHandle, Tooltip, prelude::*};

mod model_selector_components;

pub use model_selector_components::{
    ModelSelectorHeader, ModelSelectorListItem, ModelSelectorTooltip, context_window_options,
    effort_slider, format_context_tokens, model_picker_surface_bg,
};

type OnModelChanged = Arc<dyn Fn(LanguageModel, &mut App) + 'static>;
type GetActiveModel = Arc<dyn Fn(&App) -> Option<LanguageModel> + 'static>;

pub type LanguageModelPicker = Picker<LanguageModelPickerDelegate>;

/// A plain list of model names, styled like the agent panel's model picker:
/// no search, provider icons, favorites, or footer.
pub fn simple_language_model_picker(
    get_active_model: impl Fn(&App) -> Option<LanguageModel> + 'static,
    on_model_changed: impl Fn(LanguageModel, &mut App) + 'static,
    window: &mut Window,
    cx: &mut Context<LanguageModelPicker>,
) -> LanguageModelPicker {
    let delegate = LanguageModelPickerDelegate::new(get_active_model, on_model_changed, window, cx);

    Picker::nonsearchable_list(delegate, window, cx)
        .show_scrollbar(true)
        .initial_width(rems(13.))
        .popover()
}

fn all_models(cx: &App) -> GroupedModels {
    let lm_registry = LanguageModelRegistry::global(cx).read(cx);
    let providers = lm_registry.visible_providers();

    let mut favorites_index = FavoritesIndex::default();

    for sel in &AgentSettings::get_global(cx).favorite_models {
        favorites_index
            .entry(sel.provider.0.clone().into())
            .or_default()
            .insert(sel.model.clone().into());
    }

    let all = providers
        .iter()
        .flat_map(|provider| {
            provider
                .provided_models(cx)
                .into_iter()
                .map(|model| ModelInfo::new(&**provider, model, &favorites_index))
        })
        .collect();

    GroupedModels::new(all)
}

type FavoritesIndex = HashMap<LanguageModelProviderId, HashSet<LanguageModelId>>;

#[derive(Clone)]
struct ModelInfo {
    model: LanguageModel,
    is_favorite: bool,
}

impl ModelInfo {
    fn new(
        provider: &dyn LanguageModelProvider,
        model: LanguageModel,
        favorites_index: &FavoritesIndex,
    ) -> Self {
        let is_favorite = favorites_index
            .get(&provider.id())
            .map_or(false, |set| set.contains(&model.id()));

        Self { model, is_favorite }
    }
}

pub struct LanguageModelPickerDelegate {
    on_model_changed: OnModelChanged,
    get_active_model: GetActiveModel,
    all_models: Arc<GroupedModels>,
    filtered_models: Vec<ModelInfo>,
    selected_index: usize,
    _subscriptions: Vec<Subscription>,
    keyboard_selection: bool,
}

impl LanguageModelPickerDelegate {
    fn new(
        get_active_model: impl Fn(&App) -> Option<LanguageModel> + 'static,
        on_model_changed: impl Fn(LanguageModel, &mut App) + 'static,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Self {
        let on_model_changed = Arc::new(on_model_changed);
        let models = all_models(cx);
        let filtered_models = models.all.clone();

        Self {
            on_model_changed,
            all_models: Arc::new(models),
            selected_index: Self::get_active_model_index(&filtered_models, get_active_model(cx)),
            filtered_models,
            get_active_model: Arc::new(get_active_model),
            _subscriptions: vec![cx.subscribe_in(
                &LanguageModelRegistry::global(cx),
                window,
                |picker, _, event, window, cx| {
                    match event {
                        language_model::Event::ProviderStateChanged(_)
                        | language_model::Event::AddedProvider(_)
                        | language_model::Event::RemovedProvider(_) => {
                            let query = picker.query(cx);
                            picker.delegate.all_models = Arc::new(all_models(cx));
                            // Update matches will automatically drop the previous task
                            // if we get a provider event again
                            picker.update_matches(query, window, cx)
                        }
                        _ => {}
                    }
                },
            )],
            keyboard_selection: false,
        }
    }

    fn get_active_model_index(models: &[ModelInfo], active_model: Option<LanguageModel>) -> usize {
        models
            .iter()
            .position(|model| {
                active_model
                    .as_ref()
                    .map(|active_model| active_model.is_same_as(&model.model))
                    .unwrap_or_default()
            })
            .unwrap_or(0)
    }

    pub fn active_model(&self, cx: &App) -> Option<LanguageModel> {
        (self.get_active_model)(cx)
    }

    pub fn favorites_count(&self) -> usize {
        self.all_models.favorites.len()
    }

    pub fn cycle_favorite_models(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if self.all_models.favorites.is_empty() {
            return;
        }

        let active_model = (self.get_active_model)(cx);
        let active_provider_id = active_model.as_ref().map(|m| m.provider_id());
        let active_model_id = active_model.as_ref().map(|m| m.id());

        let current_index = self
            .all_models
            .favorites
            .iter()
            .position(|info| {
                Some(info.model.provider_id()) == active_provider_id
                    && Some(info.model.id()) == active_model_id
            })
            .unwrap_or(usize::MAX);

        let next_index = if current_index == usize::MAX {
            0
        } else {
            (current_index + 1) % self.all_models.favorites.len()
        };

        let next_model = self.all_models.favorites[next_index].model.clone();

        (self.on_model_changed)(next_model, cx);

        // Align the picker selection with the newly-active model
        let new_index =
            Self::get_active_model_index(&self.filtered_models, (self.get_active_model)(cx));
        self.set_selected_index(new_index, window, cx);
    }
}

struct GroupedModels {
    favorites: Vec<ModelInfo>,
    all: Vec<ModelInfo>,
}

impl GroupedModels {
    pub fn new(all: Vec<ModelInfo>) -> Self {
        let favorites = all
            .iter()
            .filter(|info| info.is_favorite)
            .cloned()
            .collect();

        Self { favorites, all }
    }
}

impl PickerDelegate for LanguageModelPickerDelegate {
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
        "语言模型选择器"
    }

    fn match_count(&self) -> usize {
        self.filtered_models.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, ix: usize, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.selected_index = ix.min(self.filtered_models.len().saturating_sub(1));
        self.keyboard_selection = true;
        cx.notify();
    }

    fn set_hovered_index(&mut self, ix: usize, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.selected_index = ix.min(self.filtered_models.len().saturating_sub(1));
        self.keyboard_selection = false;
        cx.notify();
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
        let active_model = (self.get_active_model)(cx);

        let configured_provider_ids = LanguageModelRegistry::global(cx)
            .read(cx)
            .visible_providers()
            .into_iter()
            .filter(|provider| provider.is_authenticated(cx))
            .map(|provider| provider.id())
            .collect::<Vec<_>>();

        let filtered_models = self
            .all_models
            .all
            .iter()
            .filter(|m| configured_provider_ids.contains(&m.model.provider_id()))
            .cloned()
            .collect::<Vec<_>>();

        cx.spawn_in(window, async move |this, cx| {
            this.update_in(cx, |this, window, cx| {
                this.delegate.filtered_models = filtered_models;
                // Finds the currently selected model in the list
                let new_index =
                    Self::get_active_model_index(&this.delegate.filtered_models, active_model);
                this.set_selected_index(new_index, Some(picker::Direction::Down), true, window, cx);
                this.delegate.keyboard_selection = false;
                cx.notify();
            })
            .ok();
        })
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if let Some(model_info) = self.filtered_models.get(self.selected_index) {
            let model = model_info.model.clone();
            (self.on_model_changed)(model, cx);

            let current_index = self.selected_index;
            self.set_selected_index(current_index, window, cx);

            cx.emit(DismissEvent);
        }
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.keyboard_selection = false;
        cx.emit(DismissEvent);
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let model_info = self.filtered_models.get(ix)?;
        let active_model = (self.get_active_model)(cx);
        let active_provider_id = active_model.as_ref().map(|m| m.provider_id());
        let active_model_id = active_model.map(|m| m.id());

        let is_selected = Some(model_info.model.provider_id()) == active_provider_id
            && Some(model_info.model.id()) == active_model_id;

        Some(
            ModelSelectorListItem::new(ix, model_info.model.name().0)
                .is_selected(is_selected)
                .is_focused(selected && self.keyboard_selection)
                .into_any_element(),
        )
    }
}

pub struct LanguageModelSelector {
    picker: Entity<LanguageModelPicker>,
    menu_handle: PopoverMenuHandle<LanguageModelPicker>,
    cycle_favorite_models_enabled: bool,
}

impl LanguageModelSelector {
    pub fn new(picker: Entity<LanguageModelPicker>) -> Self {
        let menu_handle = PopoverMenuHandle::default();

        Self {
            picker,
            menu_handle,
            cycle_favorite_models_enabled: true,
        }
    }

    pub fn toggle(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu_handle.toggle(window, cx);
    }

    pub fn active_model(&self, cx: &App) -> Option<LanguageModel> {
        self.picker.read(cx).delegate.active_model(cx)
    }

    pub fn cycle_favorite_models(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.cycle_favorite_models_enabled {
            self.picker.update(cx, |selector, cx| {
                selector.delegate.cycle_favorite_models(window, cx);
            });
        }
    }

    pub fn cycle_favorite_models_enabled(mut self, enabled: bool) -> Self {
        self.cycle_favorite_models_enabled = enabled;
        self
    }
}

impl Render for LanguageModelSelector {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = self.picker.read(cx).delegate.active_model(cx);
        let model_name = model
            .as_ref()
            .map(|model| model.name().0)
            .unwrap_or_else(|| SharedString::from("Select a Model"));

        let provider_icon = model.as_ref().and_then(|model| {
            LanguageModelRegistry::read_global(cx)
                .provider(&model.provider_id())
                .map(|provider| provider.icon())
        });

        let color = if self.menu_handle.is_deployed() {
            Color::Accent
        } else {
            Color::Muted
        };

        let show_cycle_row = self.cycle_favorite_models_enabled
            && self.picker.read(cx).delegate.favorites_count() > 1;
        let tooltip = Tooltip::element({
            move |_window, _cx| {
                ModelSelectorTooltip::new()
                    .show_cycle_row(show_cycle_row)
                    .into_any_element()
            }
        });

        PickerPopoverMenu::new(
            self.picker.clone(),
            Button::new("active-model", model_name)
                .label_size(LabelSize::Small)
                .color(color)
                .when_some(provider_icon, |button, icon| {
                    let icon = match icon {
                        IconOrSvg::Svg(path) => Icon::from_external_svg(path),
                        IconOrSvg::Icon(name) => Icon::new(name),
                    }
                    .color(color)
                    .size(IconSize::XSmall);

                    button.start_icon(icon)
                })
                .end_icon(
                    Icon::new(IconName::ChevronDown)
                        .color(color)
                        .size(IconSize::XSmall),
                ),
            tooltip,
            Anchor::TopRight,
            cx,
        )
        .with_handle(self.menu_handle.clone())
        .offset(Point {
            x: px(0.0),
            y: px(2.0),
        })
        .render_on_mouse_down()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use language_model::{LanguageModelName, LanguageModelProviderName};

    fn test_language_model(name: &str, provider: &str) -> LanguageModel {
        LanguageModel::new(
            LanguageModelId::from(name.to_string()),
            LanguageModelName::from(name.to_string()),
            LanguageModelProviderId::from(provider.to_string()),
            LanguageModelProviderName::from(provider.to_string()),
            1000,
        )
    }

    fn create_models_with_favorites(
        model_specs: Vec<(&str, &str)>,
        favorites: Vec<(&str, &str)>,
    ) -> Vec<ModelInfo> {
        model_specs
            .into_iter()
            .map(|(provider, name)| {
                let is_favorite = favorites
                    .iter()
                    .any(|(fav_provider, fav_name)| *fav_provider == provider && *fav_name == name);
                ModelInfo {
                    model: test_language_model(name, provider),
                    is_favorite,
                }
            })
            .collect()
    }

    fn model_key(model: &LanguageModel) -> String {
        format!("{}/{}", model.provider_id().0, model.id().0)
    }

    fn assert_models_eq(result: Vec<ModelInfo>, expected: Vec<&str>) {
        assert_eq!(
            result.len(),
            expected.len(),
            "模型数量不匹配"
        );

        for (i, expected_name) in expected.iter().enumerate() {
            assert_eq!(
                model_key(&result[i].model),
                *expected_name,
                "位置 {} 的模型与预期模型不匹配",
                i
            );
        }
    }

    #[gpui::test]
    fn test_favorites_also_appear_in_all_models(_cx: &mut TestAppContext) {
        let all_models = create_models_with_favorites(
            vec![
                ("zed", "claude"),
                ("zed", "gemini"),
                ("openai", "gpt-4"),
                ("openai", "gpt-3.5"),
            ],
            vec![("zed", "gemini"), ("openai", "gpt-4")],
        );

        let grouped_models = GroupedModels::new(all_models);

        assert_models_eq(grouped_models.favorites, vec!["zed/gemini", "openai/gpt-4"]);
        assert_models_eq(
            grouped_models.all,
            vec!["zed/claude", "zed/gemini", "openai/gpt-4", "openai/gpt-3.5"],
        );
    }
}
