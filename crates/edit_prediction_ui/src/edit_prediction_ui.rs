mod edit_prediction_button;

use edit_prediction::EditPredictionStore;
use gpui::App;
use workspace::Workspace;

pub use edit_prediction_button::{EditPredictionButton, ToggleMenu, set_completion_provider};

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &copilot::Reinstall, window, cx| {
            if let Some(copilot) = EditPredictionStore::try_global(cx).and_then(|store| {
                store.update(cx, |store, cx| {
                    store.start_copilot_for_project(workspace.project(), cx)
                })
            }) {
                copilot_ui::reinstall_and_sign_in(copilot, window, cx);
            }
        });
    })
    .detach();
}
