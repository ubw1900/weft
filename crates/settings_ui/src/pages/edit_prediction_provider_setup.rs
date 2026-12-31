use edit_prediction_ui::set_completion_provider;
use gpui::{App, ScrollHandle, prelude::*};
use language::language_settings::AllLanguageSettings;
use language_model::{LanguageModelProviderId, LanguageModelRegistry};
use language_models::AllLanguageModelSettings;
use settings::{EditPredictionProvider, Settings as _};
use ui::{ContextMenu, DropdownMenu, DropdownStyle, IconName, IconPosition, prelude::*};
use workspace::AppState;

use crate::{
    SettingField, SettingItem, SettingsPageItem, SettingsWindow, USER,
    components::SettingsSectionHeader,
};

pub(crate) fn render_edit_prediction_setup_page(
    settings_window: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let providers = [
        Some(render_provider_dropdown(window, cx)),
        render_github_copilot_provider(settings_window, window, cx)
            .map(IntoElement::into_any_element),
        Some(render_open_ai_compatible_provider(
            settings_window,
            window,
            cx,
        )),
    ];

    div()
        .size_full()
        .child(
            v_flex()
                .id("ep-setup-page")
                .min_w_0()
                .size_full()
                .px_8()
                .pb_16()
                .overflow_y_scroll()
                .track_scroll(scroll_handle)
                .children(providers.into_iter().flatten()),
        )
        .into_any_element()
}

fn render_provider_dropdown(window: &mut Window, cx: &mut App) -> AnyElement {
    let current_provider = AllLanguageSettings::get_global(cx)
        .edit_predictions
        .provider;
    let current_provider_name = current_provider.display_name().unwrap_or("未设置提供商");
    let fs = <dyn fs::Fs>::global(cx);

    let menu = ContextMenu::build(window, cx, move |mut menu, _, _| {
        for provider in [
            EditPredictionProvider::Copilot,
            EditPredictionProvider::OpenAiCompatibleApi,
            EditPredictionProvider::None,
        ] {
            let is_current = provider == current_provider;
            let fs = fs.clone();
            menu = menu.toggleable_entry(
                provider.display_name().unwrap_or("None"),
                is_current,
                IconPosition::Start,
                None,
                move |_, cx| set_completion_provider(fs.clone(), cx, provider),
            );
        }
        menu
    });

    v_flex()
        .id("provider-selector")
        .min_w_0()
        .gap_1p5()
        .child(SettingsSectionHeader::new("当前提供商").no_padding(true))
        .child(render_dropdown_row(
            "提供商",
            "选择用于自动补全的提供商。",
            DropdownMenu::new("provider-dropdown", current_provider_name, menu)
                .tab_index(0)
                .style(DropdownStyle::Outlined)
                .attach(gpui::Anchor::BottomRight),
        ))
        .into_any_element()
}

fn render_dropdown_row(
    title: &'static str,
    description: &'static str,
    dropdown: DropdownMenu,
) -> impl IntoElement {
    h_flex()
        .pt_2p5()
        .w_full()
        .min_w_0()
        .gap_4()
        .justify_between()
        .child(
            v_flex()
                .w_full()
                .min_w_0()
                .max_w_1_2()
                .child(Label::new(title))
                .child(
                    Label::new(description)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                ),
        )
        .child(div().flex_none().max_w_1_2().child(dropdown))
}

fn render_open_ai_compatible_provider(
    settings_window: &SettingsWindow,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let selection = AllLanguageSettings::get_global(cx)
        .edit_predictions
        .open_ai_compatible_api
        .model
        .clone();
    let trigger_label = match &selection {
        Some(selection) => h_flex()
            .min_w_0()
            .gap_1p5()
            .child(Label::new(selection.model.clone()).truncate())
            .child(
                Label::new(selection.provider.clone())
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .truncate(),
            )
            .into_any_element(),
        None => Label::new("选择模型")
            .color(Color::Muted)
            .into_any_element(),
    };
    let aria_value: SharedString = selection
        .as_ref()
        .map(|selection| format!("{} / {}", selection.provider, selection.model).into())
        .unwrap_or_else(|| "选择模型".into());
    let fs = <dyn fs::Fs>::global(cx);
    let menu = ContextMenu::build(window, cx, move |mut menu, _, cx| {
        let configured = &AllLanguageModelSettings::get_global(cx).openai_compatible;
        let registry = LanguageModelRegistry::read_global(cx);
        let mut provider_names = configured.keys().collect::<Vec<_>>();
        provider_names.sort();
        let mut has_models = false;
        for provider_name in provider_names {
            let Some(provider) =
                registry.provider(&LanguageModelProviderId(provider_name.clone().into()))
            else {
                continue;
            };
            let models = provider.provided_models(cx);
            if models.is_empty() {
                continue;
            }
            menu = menu.header(provider.name().0);
            for model in models {
                has_models = true;
                let model_selection = settings::EditPredictionModel {
                    provider: model.provider_id.0.to_string(),
                    model: model.id.0.to_string(),
                };
                let is_selected = selection.as_ref() == Some(&model_selection);
                let fs = fs.clone();
                menu = menu.toggleable_entry(
                    model.name.0,
                    is_selected,
                    IconPosition::Start,
                    None,
                    move |_, cx| {
                        let selection = model_selection.clone();
                        settings::update_settings_file(fs.clone(), cx, move |settings, _| {
                            let predictions = settings
                                .project
                                .all_languages
                                .edit_predictions
                                .get_or_insert_default();
                            predictions.provider =
                                Some(EditPredictionProvider::OpenAiCompatibleApi);
                            predictions
                                .open_ai_compatible_api
                                .get_or_insert_default()
                                .model = Some(selection.clone());
                        });
                    },
                );
            }
        }
        if !has_models {
            menu = menu.item(
                ui::ContextMenuEntry::new("请先在模型配置中添加 OpenAI 兼容模型").disabled(true),
            );
        }
        menu
    });
    let additional_fields = settings_window
        .render_sub_page_items_section(
            open_ai_compatible_settings().iter().enumerate(),
            true,
            window,
            cx,
        )
        .into_any_element();

    v_flex()
        .id("open-ai-compatible-predictions")
        .min_w_0()
        .pt_8()
        .gap_1p5()
        .child(
            SettingsSectionHeader::new("OpenAI 兼容")
                .icon(IconName::AiOpenAiCompat)
                .no_padding(true),
        )
        .child(render_dropdown_row(
            "模型",
            "复用模型配置中的服务地址、API 密钥和模型，无需重复配置。",
            DropdownMenu::new_with_element("prediction-model", trigger_label, menu)
                .aria_value(aria_value)
                .tab_index(0)
                .style(DropdownStyle::Outlined)
                .attach(gpui::Anchor::BottomRight),
        ))
        .child(div().px_neg_8().child(additional_fields))
        .into_any_element()
}

fn open_ai_compatible_settings() -> Box<[SettingsPageItem]> {
    Box::new([SettingsPageItem::SettingItem(SettingItem {
        title: "预测防抖",
        description: "停止输入后自动请求模型前的延迟时间(毫秒)。",
        field: Box::new(SettingField {
            pick: |settings| {
                settings
                    .project
                    .all_languages
                    .edit_predictions
                    .as_ref()?
                    .open_ai_compatible_api
                    .as_ref()?
                    .prediction_debounce
                    .as_ref()
            },
            write: |settings, value, _app: &App| {
                settings
                    .project
                    .all_languages
                    .edit_predictions
                    .get_or_insert_default()
                    .open_ai_compatible_api
                    .get_or_insert_default()
                    .prediction_debounce = value;
            },
            json_path: Some("edit_predictions.open_ai_compatible_api.prediction_debounce"),
        }),
        metadata: None,
        files: USER,
    })])
}

fn copilot_settings() -> Box<[SettingsPageItem]> {
    Box::new([SettingsPageItem::SettingItem(SettingItem {
        title: "预测防抖",
        description: "停止输入后自动请求预测前的延迟时间(毫秒)。设置为 0 可立即请求预测。",
        field: Box::new(SettingField {
            pick: |settings| {
                settings
                    .project
                    .all_languages
                    .edit_predictions
                    .as_ref()?
                    .copilot
                    .as_ref()?
                    .prediction_debounce
                    .as_ref()
            },
            write: |settings, value, _app: &App| {
                settings
                    .project
                    .all_languages
                    .edit_predictions
                    .get_or_insert_default()
                    .copilot
                    .get_or_insert_default()
                    .prediction_debounce = value;
            },
            json_path: Some("edit_predictions.copilot.prediction_debounce"),
        }),
        metadata: None,
        files: USER,
    })])
}

fn render_github_copilot_provider(
    settings_window: &SettingsWindow,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> Option<impl IntoElement> {
    let configuration_view = window.use_state(cx, |_, cx| {
        copilot_ui::ConfigurationView::new(
            move |cx| {
                let app_state = AppState::global(cx);
                copilot::GlobalCopilotAuth::try_get_or_init(app_state, cx)
                    .is_some_and(|copilot| copilot.0.read(cx).is_authenticated())
            },
            cx,
        )
    });

    let additional_fields = settings_window
        .render_sub_page_items_section(copilot_settings().iter().enumerate(), true, window, cx)
        .into_any_element();

    Some(
        v_flex()
            .id("github-copilot")
            .min_w_0()
            .pt_8()
            .gap_1p5()
            .child(
                SettingsSectionHeader::new("GitHub Copilot")
                    .icon(IconName::Copilot)
                    .no_padding(true),
            )
            .child(configuration_view)
            .child(div().px_neg_8().child(additional_fields)),
    )
}
