use acp_thread::RewindMode;
use futures::channel::oneshot;
use gpui::{DismissEvent, EventEmitter, FocusHandle, Focusable};
use std::path::PathBuf;
use ui::{AlertModal, prelude::*};
use workspace::ModalView;

/// Dismissing without a choice drops the sender and cancels the resend.
pub(crate) struct RestoreCheckpointModal {
    paths: Vec<PathBuf>,
    answer: Option<oneshot::Sender<RewindMode>>,
    focus_handle: FocusHandle,
}

impl RestoreCheckpointModal {
    pub(crate) fn new(
        paths: Vec<PathBuf>,
        answer: oneshot::Sender<RewindMode>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            paths,
            answer: Some(answer),
            focus_handle: cx.focus_handle(),
        }
    }

    fn respond(&mut self, mode: RewindMode, cx: &mut Context<Self>) {
        if let Some(answer) = self.answer.take() {
            answer.send(mode).ok();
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
            .on_action(cx.listener(|this, _: &menu::Confirm, _, cx| {
                this.respond(RewindMode::RestoreFiles, cx)
            }))
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .title("重新发送时是否还原文件？")
            .child(Label::new(
                "若选择还原，以下文件在这条消息发送后的修改会丢失。",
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
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        Button::new("send-without-restore", "不还原并发送")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.respond(RewindMode::KeepFiles, cx)
                            })),
                    )
                    .child(
                        Button::new("confirm-restore", "还原并发送")
                            .style(ButtonStyle::Filled)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.respond(RewindMode::RestoreFiles, cx)
                            })),
                    ),
            )
    }
}
