use collections::HashMap;
use copilot::CopilotEditPredictionDelegate;
use edit_prediction::{EditPredictionStore, OpenAiCompatibleEditPredictionDelegate};
use editor::{EditPredictionRequestTrigger, Editor};
use gpui::{AnyWindowHandle, App, AppContext as _, Context, WeakEntity};
use language::language_settings::{EditPredictionProvider, all_language_settings};
use language_model::LanguageModelRegistry;
use language_models::{
    AllLanguageModelSettings, provider::open_ai_compatible::OpenAiCompatibleSettings,
};
use settings::{EditPredictionModel, Settings as _, SettingsStore};
use std::{cell::RefCell, rc::Rc};
use ui::Window;

pub fn init(cx: &mut App) {
    EditPredictionStore::global(cx);
    let editors: Rc<RefCell<HashMap<WeakEntity<Editor>, AnyWindowHandle>>> = Rc::default();

    cx.observe_new({
        let editors = editors.clone();
        move |editor: &mut Editor, window, cx: &mut Context<Editor>| {
            if !editor.mode().is_full() {
                return;
            }
            let Some(window) = window else {
                return;
            };
            let handle = cx.entity().downgrade();
            cx.on_release({
                let editors = editors.clone();
                let handle = handle.clone();
                move |_, _| {
                    editors.borrow_mut().remove(&handle);
                }
            })
            .detach();
            editors.borrow_mut().insert(handle, window.window_handle());
            assign_edit_prediction_provider(
                editor,
                config(cx).provider,
                EditPredictionRequestTrigger::EditorCreated,
                window,
                cx,
            );
        }
    })
    .detach();

    cx.observe_global::<SettingsStore>({
        let editors = editors.clone();
        let mut previous = config(cx);
        move |cx| {
            let next = config(cx);
            if next != previous {
                previous = next.clone();
                if let Some(store) = EditPredictionStore::try_global(cx) {
                    store.update(cx, |store, cx| store.set_open_ai_compatible_error(None, cx));
                }
                assign_providers(
                    &editors,
                    next.provider,
                    EditPredictionRequestTrigger::ProviderChanged,
                    cx,
                );
            }
        }
    })
    .detach();

    cx.subscribe(&LanguageModelRegistry::global(cx), move |_, event, cx| {
        if let language_model::Event::AddedProvider(provider_id)
        | language_model::Event::RemovedProvider(provider_id) = event
        {
            let config = config(cx);
            if config.provider == EditPredictionProvider::OpenAiCompatibleApi
                && config
                    .model
                    .as_ref()
                    .is_some_and(|model| model.provider == provider_id.0.as_ref())
            {
                assign_providers(
                    &editors,
                    config.provider,
                    EditPredictionRequestTrigger::ProviderChanged,
                    cx,
                );
            }
        }
    })
    .detach();
}

#[derive(Clone, PartialEq)]
struct PredictionConfig {
    provider: EditPredictionProvider,
    model: Option<EditPredictionModel>,
    provider_settings: Option<OpenAiCompatibleSettings>,
}

fn config(cx: &App) -> PredictionConfig {
    let settings = &all_language_settings(None, cx).edit_predictions;
    let model = settings.open_ai_compatible_api.model.clone();
    let provider_settings = model.as_ref().and_then(|selection| {
        AllLanguageModelSettings::get_global(cx)
            .openai_compatible
            .get(selection.provider.as_str())
            .cloned()
    });
    PredictionConfig {
        provider: settings.provider,
        model,
        provider_settings,
    }
}

fn assign_providers(
    editors: &Rc<RefCell<HashMap<WeakEntity<Editor>, AnyWindowHandle>>>,
    provider: EditPredictionProvider,
    trigger: EditPredictionRequestTrigger,
    cx: &mut App,
) {
    for (editor, handle) in editors.borrow().iter() {
        _ = handle.update(cx, |_window, window, cx| {
            _ = editor.update(cx, |editor, cx| {
                assign_edit_prediction_provider(editor, provider, trigger, window, cx)
            });
        });
    }
}

fn assign_edit_prediction_provider(
    editor: &mut Editor,
    provider: EditPredictionProvider,
    trigger: EditPredictionRequestTrigger,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    let buffer = editor.buffer().read(cx).as_singleton();
    match provider {
        EditPredictionProvider::None => editor
            .set_edit_prediction_provider::<CopilotEditPredictionDelegate>(
                None, trigger, window, cx,
            ),
        EditPredictionProvider::OpenAiCompatibleApi => {
            let store = EditPredictionStore::global(cx);
            editor.set_edit_prediction_provider(
                Some(cx.new(|_| OpenAiCompatibleEditPredictionDelegate::new(store))),
                trigger,
                window,
                cx,
            );
        }
        EditPredictionProvider::Copilot => {
            let Some(project) = editor.project().cloned() else {
                return;
            };
            let Some(store) = EditPredictionStore::try_global(cx) else {
                return;
            };
            let copilot = store.update(cx, |store, cx| {
                store.start_copilot_for_project(&project, cx)
            });
            if let Some(copilot) = copilot {
                if let Some(buffer) = buffer.as_ref() {
                    copilot.update(cx, |copilot, cx| copilot.register_buffer(buffer, cx));
                }
                editor.set_edit_prediction_provider(
                    Some(cx.new(|_| CopilotEditPredictionDelegate::new(copilot))),
                    trigger,
                    window,
                    cx,
                );
            }
        }
    }
}
