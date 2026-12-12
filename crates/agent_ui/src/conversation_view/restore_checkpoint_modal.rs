use futures::channel::oneshot;
use gpui::{DismissEvent, EventEmitter, FocusHandle, Focusable};
use std::path::PathBuf;
use ui::{AlertModal, prelude::*};
use workspace::ModalView;

/// Asks before resending an edited message restores the files changed since it was sent.
/// Answers `true` to restore; dismissing the modal drops the sender, which reads as cancel.
pub(crate) struct RestoreCheckpointModal {
    paths: Vec<PathBuf>,
    answer: Option<oneshot::Sender<bool>>,
    focus_handle: FocusHandle,
}

impl RestoreCheckpointModal {
    pub(crate) fn new(
        paths: Vec<PathBuf>,
        answer: oneshot::Sender<bool>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            paths,
            answer: Some(answer),
            focus_handle: cx.focus_handle(),
        }
    }

    fn respond(&mut self, restore: bool, cx: &mut Context<Self>) {
        if let Some(answer) = self.answer.take() {
            answer.send(restore).ok();
        }
        cx.emit(DismissEvent);
    }
}

impl EventEmitter<DismissEvent> for RestoreCheckpointModal {}

impl Focusable for RestoreCheckpointModal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ModalView for RestoreCheckpointModal {}

impl Render for RestoreCheckpointModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        AlertModal::new("restore-checkpoint-modal")
            .key_context("RestoreCheckpointModal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &menu::Confirm, _, cx| this.respond(true, cx)))
            .on_action(cx.listener(|this, _: &menu::Cancel, _, cx| this.respond(false, cx)))
            .title("还原文件并重新发送？")
            .child(Label::new(
                "以下文件将还原到这条消息发送前的内容，之后的修改会丢失。",
            ))
            .child(
                v_flex()
                    .id("restore-checkpoint-paths")
                    .max_h_48()
                    .overflow_y_scroll()
                    .children(self.paths.iter().map(|path| {
                        Label::new(path.display().to_string())
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                    })),
            )
            .footer(
                h_flex()
                    .p_3()
                    .justify_end()
                    .gap_1()
                    .child(
                        Button::new("cancel-restore", "取消")
                            .color(Color::Muted)
                            .on_click(cx.listener(|this, _, _, cx| this.respond(false, cx))),
                    )
                    .child(
                        Button::new("confirm-restore", "还原并发送")
                            .style(ButtonStyle::Filled)
                            .on_click(cx.listener(|this, _, _, cx| this.respond(true, cx))),
                    ),
            )
    }
}
