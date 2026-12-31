use std::rc::Rc;

use acp_thread::{AgentModelId, AgentModelInfo, AgentModelSelector};
use gpui::{Entity, FocusHandle};
use picker::popover_menu::PickerPopoverMenu;
use ui::{ButtonLike, PopoverMenuHandle, Tooltip, prelude::*};

use crate::ui::ModelSelectorTooltip;
use crate::{
    ModelSelector,
    model_draft::ModelDraft,
    model_selector::{ModelOptions, acp_model_selector},
};

pub struct ModelSelectorPopover {
    selector: Entity<ModelSelector>,
    menu_handle: PopoverMenuHandle<ModelSelector>,
    label_color: Color,
    draft: Option<Entity<ModelDraft>>,
    hovered: bool,
    right_aligned: bool,
}

impl ModelSelectorPopover {
    pub(crate) fn new(
        selector: Rc<dyn AgentModelSelector>,
        menu_handle: PopoverMenuHandle<ModelSelector>,
        focus_handle: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.dismiss(window, cx);
            }
        })
        .detach();

        Self {
            selector: cx
                .new(move |cx| acp_model_selector(selector, focus_handle.clone(), window, cx)),
            menu_handle,
            label_color: Color::Default,
            draft: None,
            hovered: false,
            right_aligned: false,
        }
    }

    /// Anchors the picker to the trigger's right edge, for triggers whose right
    /// edge stays put as the label changes width.
    pub(crate) fn right_aligned(mut self) -> Self {
        self.right_aligned = true;
        self
    }

    /// Shows the model as secondary text, for headers where it is not the focus.
    pub(crate) fn muted(mut self) -> Self {
        self.label_color = Color::Muted;
        self
    }

    /// Redraws with the choice held in `draft`, which the selector writes to.
    pub(crate) fn with_draft(mut self, draft: Entity<ModelDraft>, cx: &mut Context<Self>) -> Self {
        cx.observe(&draft, |this, draft, cx| {
            let model_id = draft
                .read(cx)
                .choice()
                .map(|choice| choice.model_id.clone());
            this.selector.update(cx, |selector, cx| {
                if let Some(model_id) = model_id {
                    selector.delegate.show_selected_model(&model_id);
                }
                cx.notify();
            });
            cx.notify();
        })
        .detach();
        self.draft = Some(draft);
        self
    }

    /// Shows a model selected outside the list, keeping its options panel open.
    pub(crate) fn show_selected_model(&self, model_id: &AgentModelId, cx: &mut Context<Self>) {
        self.selector.update(cx, |selector, cx| {
            selector.delegate.show_selected_model(model_id);
            cx.notify();
        });
        cx.notify();
    }

    pub(crate) fn draft(&self) -> Option<Entity<ModelDraft>> {
        self.draft.clone()
    }

    pub(crate) fn set_model_options(&mut self, options: ModelOptions, cx: &mut Context<Self>) {
        self.selector.update(cx, |selector, cx| {
            selector.delegate.model_options = Some(options);
            cx.notify();
        });
        cx.notify();
    }

    pub fn toggle(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu_handle.toggle(window, cx);
    }

    pub(crate) fn is_open(&self) -> bool {
        self.menu_handle.is_deployed()
    }

    pub(crate) fn dismiss(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu_handle.is_deployed() {
            self.selector.update(cx, |selector, cx| {
                selector.cancel(&menu::Cancel, window, cx);
            });
        }
    }

    pub fn active_model<'a>(&self, cx: &'a App) -> Option<&'a AgentModelInfo> {
        self.selector.read(cx).delegate.active_model()
    }

    pub fn refresh_selected_model(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.selector.update(cx, |selector, cx| {
            selector.delegate.refresh_selected_model(window, cx);
        });
    }

    pub fn cycle_favorite_models(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.selector.update(cx, |selector, cx| {
            selector.delegate.cycle_favorite_models(window, cx);
        });
    }
}

pub(crate) fn model_trigger(
    id: impl Into<ElementId>,
    model_name: SharedString,
    summary: Option<SharedString>,
    is_open: bool,
    color: Color,
    content: impl Styled + ParentElement + IntoElement,
) -> ButtonLike {
    let icon = if is_open {
        IconName::ChevronUp
    } else {
        IconName::ChevronDown
    };
    ButtonLike::new(id)
        .aria_label(format!("选择模型: {model_name}"))
        .aria_expanded(is_open)
        .size(ButtonSize::None)
        .auto_height()
        .style(ButtonStyle::Transparent)
        .selected_style(ButtonStyle::Transparent)
        .cursor_style(gpui::CursorStyle::Arrow)
        .child(
            content
                .h(rems_from_px(24.))
                .gap_1()
                .px_2()
                .child(
                    div().min_w_0().max_w(rems(18.)).overflow_hidden().child(
                        Label::new(model_name)
                            .size(LabelSize::Custom(rems_from_px(15.4)))
                            .color(color)
                            .truncate(),
                    ),
                )
                .children(summary.map(|label| {
                    Label::new(label)
                        .size(LabelSize::Custom(rems_from_px(15.4)))
                        .color(color)
                        .alpha(0.75)
                }))
                .child(Icon::new(icon).color(Color::Muted).size(IconSize::XSmall)),
        )
}

impl Render for ModelSelectorPopover {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let selector = self.selector.read(cx);
        let model = selector.delegate.active_model();
        let model_name = model
            .as_ref()
            .map(|model| model.name.clone())
            .unwrap_or_else(|| SharedString::from("选择模型"));
        let effort_label = model.zip(selector.delegate.model_options.as_ref()).and_then(
            |(model, options)| (options.label)(&model.id, cx),
        );
        let opens_down = selector
            .delegate
            .model_options
            .as_ref()
            .is_some_and(|options| (options.opens_down)(cx));
        let is_open = self.menu_handle.is_deployed();
        let color = if self.hovered {
            Color::Default
        } else {
            self.label_color
        };
        let tooltip = Tooltip::element(move |_, _cx| {
            ModelSelectorTooltip::new()
                .show_cycle_row(false)
                .into_any_element()
        });

        PickerPopoverMenu::new(
            self.selector.clone(),
            model_trigger(
                "active-model",
                model_name,
                effort_label,
                is_open,
                color,
                h_flex()
                    .id("active-model-content")
                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                        this.hovered = *hovered;
                        cx.notify();
                    })),
            ),
            tooltip,
            // Anchored to the trigger edge that stays put as its label changes width: the
            // right one in the plan tab's right-aligned header and the inline assistant's
            // buttons, the left one in the composer.
            if self.draft.is_some() || self.right_aligned {
                gpui::Anchor::TopRight
            } else if opens_down {
                gpui::Anchor::TopLeft
            } else {
                gpui::Anchor::BottomLeft
            },
            cx,
        )
        // PopoverMenu applies this offset twice, so this is a 4px vertical gap.
        .offset(gpui::point(px(0.), px(if opens_down { 2. } else { -2. })))
        .with_handle(self.menu_handle.clone())
        .animated()
        .render_on_mouse_down()
    }
}
