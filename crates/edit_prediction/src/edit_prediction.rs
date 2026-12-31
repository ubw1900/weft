mod open_ai_compatible;

pub use open_ai_compatible::{OpenAiCompatibleEditPredictionDelegate, open_ai_compatible_model};

use copilot::Copilot;
use gpui::{App, AppContext as _, Context, Entity, EntityId, Global, SharedString, Subscription};
use language_model::LanguageModelRegistry;
use project::{DisableAiSettings, Project};
use settings::Settings as _;
use std::collections::HashMap;

#[derive(Clone)]
struct EditPredictionStoreGlobal(Entity<EditPredictionStore>);

impl Global for EditPredictionStoreGlobal {}

struct ProjectState {
    copilot: Option<Entity<Copilot>>,
    _subscription: Subscription,
}

pub struct EditPredictionStore {
    projects: HashMap<EntityId, ProjectState>,
    open_ai_compatible_error: Option<SharedString>,
}

impl EditPredictionStore {
    pub fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<EditPredictionStoreGlobal>()
            .map(|global| global.0.clone())
    }

    pub fn global(cx: &mut App) -> Entity<Self> {
        Self::try_global(cx).unwrap_or_else(|| {
            let store = cx.new(|cx| {
                cx.subscribe(&LanguageModelRegistry::global(cx), |_, _, _, cx| {
                    cx.notify()
                })
                .detach();
                Self {
                    projects: HashMap::default(),
                    open_ai_compatible_error: None,
                }
            });
            cx.set_global(EditPredictionStoreGlobal(store.clone()));
            store
        })
    }

    pub fn open_ai_compatible_error(&self) -> Option<&SharedString> {
        self.open_ai_compatible_error.as_ref()
    }

    pub fn set_open_ai_compatible_error(
        &mut self,
        error: Option<SharedString>,
        cx: &mut Context<Self>,
    ) {
        if self.open_ai_compatible_error != error {
            self.open_ai_compatible_error = error;
            cx.notify();
        }
    }

    pub fn copilot_for_project(&self, project: &Entity<Project>) -> Option<Entity<Copilot>> {
        self.projects
            .get(&project.entity_id())
            .and_then(|project| project.copilot.clone())
    }

    pub fn start_copilot_for_project(
        &mut self,
        project: &Entity<Project>,
        cx: &mut gpui::Context<Self>,
    ) -> Option<Entity<Copilot>> {
        if DisableAiSettings::get(None, cx).disable_ai {
            return None;
        }

        let entity_id = project.entity_id();
        let state = self.projects.entry(entity_id).or_insert_with(|| {
            let subscription = cx.observe_release(project, move |store, _, cx| {
                store.projects.remove(&entity_id);
                cx.notify();
            });
            ProjectState {
                copilot: None,
                _subscription: subscription,
            }
        });
        if let Some(copilot) = &state.copilot {
            return Some(copilot.clone());
        }

        let project = project.read(cx);
        let node = project.managed_resources().cloned()?;
        let next_id = project.languages().next_language_server_id();
        let fs = project.fs().clone();
        let copilot = cx.new(|cx| Copilot::new(next_id, fs, node, cx));
        state.copilot = Some(copilot.clone());
        Some(copilot)
    }
}
