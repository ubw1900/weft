//! A model choice made in the plan tab, held apart from the thread until Build.

use std::rc::Rc;

use acp_thread::{AgentModelId, AgentModelInfo, AgentModelList, AgentModelSelector};
use anyhow::{Context as _, Result};
use collections::HashSet;
use gpui::{App, Context, Entity, Task, WeakEntity};
use language_model::Speed;

use crate::conversation_view::ThreadView;

#[derive(Clone)]
pub(crate) struct ModelChoice {
    pub model_id: AgentModelId,
    pub effort: Option<String>,
    pub speed: Option<Speed>,
    pub context_window: Option<u64>,
}

/// Follows the thread's model while `choice` is `None`.
#[derive(Default)]
pub(crate) struct ModelDraft {
    choice: Option<ModelChoice>,
}

impl ModelDraft {
    pub fn choice(&self) -> Option<&ModelChoice> {
        self.choice.as_ref()
    }

    pub fn set_choice(&mut self, choice: Option<ModelChoice>, cx: &mut Context<Self>) {
        self.choice = choice;
        cx.notify();
    }
}

/// Lists the thread's models but selects into `draft` instead of the thread.
pub(crate) struct DraftModelSelector {
    pub inner: Rc<dyn AgentModelSelector>,
    pub draft: Entity<ModelDraft>,
    pub thread_view: WeakEntity<ThreadView>,
}

impl AgentModelSelector for DraftModelSelector {
    fn list_models(&self, cx: &mut App) -> Task<Result<AgentModelList>> {
        self.inner.list_models(cx)
    }

    fn select_model(&self, model_id: AgentModelId, cx: &mut App) -> Task<Result<()>> {
        let choice = self
            .thread_view
            .read_with(cx, |view, cx| view.model_choice(model_id, &self.draft, cx))
            .and_then(|choice| choice.context("Model not found"));
        Task::ready(choice.map(|choice| {
            self.draft
                .update(cx, |draft, cx| draft.set_choice(Some(choice), cx))
        }))
    }

    fn mark_thread_only(&self, cx: &mut App) {
        self.inner.mark_thread_only(cx);
    }

    fn selected_model(&self, cx: &mut App) -> Task<Result<AgentModelInfo>> {
        let thread_model = self.inner.selected_model(cx);
        let Some(model_id) = self
            .draft
            .read(cx)
            .choice()
            .map(|choice| choice.model_id.clone())
        else {
            return thread_model;
        };
        let models = self.inner.list_models(cx);
        cx.spawn(async move |_| {
            let chosen = match models.await? {
                AgentModelList::Flat(models) => {
                    models.into_iter().find(|model| model.id == model_id)
                }
                AgentModelList::Grouped(groups) => groups
                    .into_values()
                    .flatten()
                    .find(|model| model.id == model_id),
            };
            // Build likewise uses the thread's model when the chosen one is gone.
            match chosen {
                Some(model) => Ok(model),
                None => thread_model.await,
            }
        })
    }

    fn favorite_model_ids(&self, cx: &mut App) -> HashSet<AgentModelId> {
        self.inner.favorite_model_ids(cx)
    }

    fn toggle_favorite_model(&self, model_id: AgentModelId, should_be_favorite: bool, cx: &App) {
        self.inner
            .toggle_favorite_model(model_id, should_be_favorite, cx)
    }

    fn watch(&self, cx: &mut App) -> Option<watch::Receiver<()>> {
        self.inner.watch(cx)
    }

    fn should_render_footer(&self) -> bool {
        self.inner.should_render_footer()
    }
}
