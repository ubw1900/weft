use std::rc::Rc;

use gpui::{ClickEvent, prelude::*};
use language_model::{DisabledReason, LanguageModelEffortLevel};
use ui::{
    Chip, KeyBinding, ListItem, ListItemSpacing, PopoverMouseDownTrigger, Tooltip, prelude::*,
};
use zed_actions::agent::{CycleFavoriteModels, ToggleModelSelector};

#[derive(IntoElement)]
pub struct ModelSelectorHeader {
    title: SharedString,
    has_border: bool,
    label_size: LabelSize,
}

impl ModelSelectorHeader {
    pub fn new(title: impl Into<SharedString>, has_border: bool) -> Self {
        Self {
            title: title.into(),
            has_border,
            label_size: LabelSize::XSmall,
        }
    }

    pub fn label_size(mut self, label_size: LabelSize) -> Self {
        self.label_size = label_size;
        self
    }
}

impl RenderOnce for ModelSelectorHeader {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        div()
            .px_2p5()
            .py_1()
            .when(self.has_border, |this| {
                this.mt_1()
                    .pt_2()
                    .border_t_1()
                    .border_color(cx.theme().colors().border.opacity(0.5))
            })
            .child(
                Label::new(self.title)
                    .size(self.label_size)
                    .color(Color::Muted),
            )
    }
}

#[derive(IntoElement)]
pub struct ModelSelectorListItem {
    index: usize,
    title: SharedString,
    is_selected: bool,
    is_focused: bool,
    disabled: Option<DisabledReason>,
    on_edit: Option<Rc<dyn Fn(&(), &mut Window, &mut App) + 'static>>,
    is_editing: bool,
    spacious: bool,
    cost_info: Option<SharedString>,
    detail: Option<SharedString>,
}

impl ModelSelectorListItem {
    pub fn new(index: usize, title: impl Into<SharedString>) -> Self {
        Self {
            index,
            title: title.into(),
            is_selected: false,
            is_focused: false,
            disabled: None,
            on_edit: None,
            is_editing: false,
            spacious: false,
            cost_info: None,
            detail: None,
        }
    }

    pub fn is_selected(mut self, is_selected: bool) -> Self {
        self.is_selected = is_selected;
        self
    }

    pub fn disabled(mut self, disabled: Option<DisabledReason>) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn is_focused(mut self, is_focused: bool) -> Self {
        self.is_focused = is_focused;
        self
    }

    pub fn on_edit(
        mut self,
        is_editing: bool,
        handler: impl Fn(&(), &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_edit = Some(Rc::new(handler));
        self.is_editing = is_editing;
        self
    }

    pub fn spacious(mut self) -> Self {
        self.spacious = true;
        self
    }

    pub fn cost_info(mut self, cost_info: Option<SharedString>) -> Self {
        self.cost_info = cost_info;
        self
    }

    /// Muted text shown right after the title, e.g. `352K High`.
    pub fn detail(mut self, detail: Option<SharedString>) -> Self {
        self.detail = detail;
        self
    }
}

impl RenderOnce for ModelSelectorListItem {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let is_disabled = self.disabled.is_some();
        let edit_label = format!("编辑模型: {}", self.title);
        let label_size = if self.spacious {
            LabelSize::Custom(rems_from_px(15.4))
        } else {
            LabelSize::Small
        };

        let row = ListItem::new(self.index)
            .selectable(false)
            .spacing(ListItemSpacing::Dense)
            .height(rems_from_px(if self.spacious { 32. } else { 28. }))
            .toggle_state(self.is_focused)
            .when_some(self.disabled, |this, disabled_reason| {
                this.disabled(true)
                    .tooltip(Tooltip::text(disabled_reason.0))
            })
            .child(
                h_flex()
                    .w_full()
                    .gap_1p5()
                    .min_w_0()
                    // With a suffix, the name keeps its width and only the suffix truncates.
                    .child(
                        div()
                            .when(self.detail.is_some(), |this| this.flex_none())
                            .when(self.detail.is_none(), |this| this.min_w_0())
                            .child(
                                Label::new(self.title)
                                    .size(label_size)
                                    .color(if is_disabled {
                                        Color::Disabled
                                    } else {
                                        Color::Default
                                    })
                                    .truncate(),
                            ),
                    )
                    .when_some(self.detail, |this, detail| {
                        this.child(
                            div().min_w_0().flex_1().child(
                                Label::new(detail)
                                    .size(label_size)
                                    .color(Color::Default)
                                    .alpha(0.7)
                                    .truncate(),
                            ),
                        )
                    })

                    .when_some(self.cost_info, |this, cost_info| {
                        let tooltip_text = if cost_info.ends_with('×') {
                            format!("成本倍率: {}", cost_info)
                        } else if cost_info.contains('$') {
                            format!("每百万 Token 成本: {}", cost_info)
                        } else {
                            format!("成本: {}", cost_info)
                        };

                        this.child(Chip::new(cost_info).tooltip(Tooltip::text(tooltip_text)))
                    }),
            )
            .end_slot(
                h_flex()
                    .pr_1()
                    .gap_1p5()
                    .when(self.is_selected, |this| {
                        this.child(
                            Icon::new(IconName::Check)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        )
                    })
                    .when(is_disabled, |this| {
                        this.child(Icon::new(IconName::Info).color(Color::Muted))
                    }),
            )
            .when(!is_disabled, |this| {
                let actions = h_flex()
                    .pr_1()
                    .gap_0p5()
                    .when_some(self.on_edit, |this, handle_click| {
                        let on_mouse_down = handle_click.clone();
                        this.child(
                            Button::new(("edit-model", self.index), "Edit")
                                .aria_label(edit_label)
                                .style(ButtonStyle::Transparent)
                                .label_size(LabelSize::Small)
                                .color(Color::Muted)
                                .on_popover_mouse_down(move |_, window, cx| {
                                    cx.stop_propagation();
                                    on_mouse_down(&(), window, cx);
                                })
                                .on_click(move |event, window, cx| {
                                    cx.stop_propagation();
                                    if !matches!(event, ClickEvent::Mouse(_)) {
                                        handle_click(&(), window, cx);
                                    }
                                }),
                        )
                    });
                if self.is_editing {
                    this.end_slot(actions)
                } else {
                    this.end_slot_on_hover(actions)
                }
            });

        div()
            .mx_1()
            .rounded(rems_from_px(4.))
            .overflow_hidden()
            .when(!is_disabled, |this| {
                this.hover(|style| {
                    let background = cx.theme().colors().ghost_element_hover;
                    style.bg(if self.spacious {
                        background.opacity(0.65)
                    } else {
                        background
                    })
                })
            })
            .when((self.is_focused || self.is_editing) && !is_disabled, |this| {
                let background = cx.theme().colors().ghost_element_hover;
                this.bg(if self.spacious {
                    background.opacity(0.65)
                } else {
                    background
                })
            })
            .child(row)
    }
}

/// Background of the agent panel's model picker, shared by pickers that match its look.
pub fn model_picker_surface_bg(cx: &App) -> gpui::Hsla {
    let colors = cx.theme().colors();
    if cx.theme().appearance().is_light() {
        colors.elevated_surface_background
    } else {
        colors.editor_background.blend(gpui::black().opacity(0.3))
    }
}

const CONTEXT_WINDOW_TIERS: [u64; 5] = [200_000, 356_000, 500_000, 800_000, 1_000_000];

/// Context window choices for a model, by size: every tier, even above the
/// model's own window, plus the model's own window as `None`.
pub fn context_window_options(max_tokens: u64) -> Vec<(Option<u64>, SharedString)> {
    let mut options = CONTEXT_WINDOW_TIERS
        .into_iter()
        .filter(|tier| *tier != max_tokens)
        .map(|tier| (Some(tier), SharedString::from(format_context_tokens(tier))))
        .chain([(None, SharedString::from(format_context_tokens(max_tokens)))])
        .collect::<Vec<_>>();
    options.sort_by_key(|(window, _)| window.unwrap_or(max_tokens));
    options
}

/// Formats a token count like `200K` or `1M`.
pub fn format_context_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 && tokens % 100_000 == 0 {
        format!("{}M", tokens as f64 / 1_000_000.0)
    } else {
        format!("{}K", (tokens + 500) / 1000)
    }
}

/// Level name on the left, and a pill track on the right with
/// one dot per level, filled with the accent color up to the selected level,
/// which carries a round knob.
pub fn effort_slider(
    levels: Vec<LanguageModelEffortLevel>,
    selected_ix: Option<usize>,
    label_size: LabelSize,
    on_select: impl Fn(&SharedString, &mut Window, &mut App) + 'static,
    cx: &App,
) -> impl IntoElement {
    const STEP: f32 = 22.;
    const PADDING: f32 = 2.;

    let colors = cx.theme().colors();
    let accent = cx.theme().status().info;
    let border_focused = colors.border_focused;
    let on_select = Rc::new(on_select);
    let selected_name = selected_ix.map(|ix| levels[ix].name.clone());

    let steps = levels.into_iter().enumerate().map(|(ix, level)| {
        let is_selected = Some(ix) == selected_ix;
        let is_filled = selected_ix.is_some_and(|selected| ix < selected);
        let group = SharedString::from(format!("model-effort-step-{ix}"));
        let mark = if is_selected {
            div()
                .size(px(10.))
                .rounded_full()
                .bg(gpui::white())
                .shadow_sm()
        } else {
            div()
                .size(px(3.))
                .rounded_full()
                .bg(if is_filled {
                    gpui::white().opacity(0.55)
                } else {
                    colors.text_muted.opacity(0.7)
                })
                .group_hover(group.clone(), |style| style.size(px(5.)))
        };
        let value = level.value.clone();
        let on_mouse_select = on_select.clone();
        let on_key_select = on_select.clone();
        div()
            .id(("model-effort", ix))
            .group(group)
            .role(gpui::Role::RadioButton)
            .aria_label(level.name.clone())
            .aria_toggled(if is_selected {
                gpui::Toggled::True
            } else {
                gpui::Toggled::False
            })
            .tab_index(ix as isize)
            .w(px(STEP))
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .border_1()
            .border_color(colors.border_transparent)
            .cursor_pointer()
            .focus_visible(move |style| style.border_color(border_focused))
            .tooltip(Tooltip::text(level.name))
            .on_mouse_down(gpui::MouseButton::Left, {
                let value = value.clone();
                move |_, window, cx| {
                    cx.stop_propagation();
                    // Keep focus in the picker's search field.
                    window.prevent_default();
                    on_mouse_select(&value, window, cx);
                }
            })
            .on_click(move |event, window, cx| {
                if !matches!(event, gpui::ClickEvent::Mouse(_)) {
                    on_key_select(&value, window, cx);
                }
            })
            .child(mark)
    });

    h_flex()
        .w_full()
        .gap_2()
        .justify_between()
        .px_2p5()
        .py_1p5()
        .border_t_1()
        .border_color(colors.border_variant)
        .child(
            h_flex().min_w_0().when_some(selected_name, |this, name| {
                this.child(
                    Label::new(name)
                        .size(label_size)
                        .color(Color::Muted)
                        .truncate(),
                )
            }),
        )
        .child(
            h_flex()
                .flex_none()
                .relative()
                .h(px(10. + PADDING * 2.))
                .p(px(PADDING))
                .rounded_full()
                .bg(colors.text.opacity(0.08))
                .when_some(selected_ix, |this, ix| {
                    this.child(
                        div()
                            .absolute()
                            .left_0()
                            .top_0()
                            .h_full()
                            .w(px(PADDING * 2. + STEP * (ix + 1) as f32))
                            .rounded_full()
                            .bg(accent),
                    )
                })
                .children(steps),
        )
}


#[derive(IntoElement)]
pub struct ModelSelectorTooltip {
    show_cycle_row: bool,
}

impl ModelSelectorTooltip {
    pub fn new() -> Self {
        Self {
            show_cycle_row: true,
        }
    }

    pub fn show_cycle_row(mut self, show: bool) -> Self {
        self.show_cycle_row = show;
        self
    }
}

impl RenderOnce for ModelSelectorTooltip {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .justify_between()
                    .child(Label::new("更改模型"))
                    .child(KeyBinding::for_action(&ToggleModelSelector, cx)),
            )
            .when(self.show_cycle_row, |this| {
                this.child(
                    h_flex()
                        .pt_1()
                        .gap_2()
                        .border_t_1()
                        .border_color(cx.theme().colors().border_variant)
                        .justify_between()
                        .child(Label::new("循环切换收藏模型"))
                        .child(KeyBinding::for_action(&CycleFavoriteModels, cx)),
                )
            })
    }
}
