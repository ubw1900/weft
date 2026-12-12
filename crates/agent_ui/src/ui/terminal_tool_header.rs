use std::{ops::Range, time::Duration};

use gpui::{AnyElement, ClickEvent, CursorStyle, HighlightStyle, Window};
use settings::Settings;
use theme::SyntaxTheme;
use theme_settings::ThemeSettings;
use ui::{CommonAnimationExt, Disclosure, Divider, DividerColor, Tooltip, prelude::*};
use util::time::duration_alt_display;

const ELAPSED_DISPLAY_THRESHOLD: Duration = Duration::from_secs(10);

const SHELL_OPERATORS: [&str; 7] = ["&&", "||", ">>", "|", ";", ">", "<"];

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShellToken {
    Command,
    Flag,
    String,
    Operator,
    Variable,
    Text,
}

impl ShellToken {
    fn capture_name(self) -> &'static str {
        match self {
            Self::Command => "function",
            Self::Flag => "keyword",
            Self::String => "string",
            Self::Operator => "punctuation",
            Self::Variable => "variable",
            Self::Text => "property",
        }
    }
}

fn quoted_len(text: &str) -> Option<usize> {
    let quote = text.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let mut escaped = false;
    for (ix, character) in text.char_indices().skip(1) {
        match character {
            '\\' if quote == '"' && !escaped => escaped = true,
            character if character == quote && !escaped => return Some(ix + character.len_utf8()),
            _ => escaped = false,
        }
    }
    None
}

/// Splits a shell command the way a reader scans it, without parsing the shell's grammar.
fn shell_tokens(command: &str) -> Vec<(Range<usize>, ShellToken)> {
    let mut tokens = Vec::new();
    let mut at_command = true;
    let mut start = 0;
    while let Some(whitespace_len) = command[start..].find(|c: char| !c.is_whitespace()) {
        start += whitespace_len;
        let rest = &command[start..];
        let (len, token) = if let Some(operator) = SHELL_OPERATORS
            .iter()
            .find(|operator| rest.starts_with(**operator))
        {
            at_command |= !operator.starts_with(['>', '<']);
            (operator.len(), ShellToken::Operator)
        } else if let Some(len) = quoted_len(rest) {
            (len, ShellToken::String)
        } else {
            let len = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let mut characters = rest.chars();
            let token = match (characters.next(), characters.next()) {
                (Some('$'), _) => ShellToken::Variable,
                (Some('-'), Some(next)) if next == '-' || next.is_alphanumeric() => {
                    ShellToken::Flag
                }
                _ if at_command => {
                    at_command = false;
                    ShellToken::Command
                }
                _ => ShellToken::Text,
            };
            (len, token)
        };
        tokens.push((start..start + len, token));
        start += len;
    }
    tokens
}

pub fn shell_command_highlights(
    command: &str,
    syntax: &SyntaxTheme,
) -> Vec<(Range<usize>, HighlightStyle)> {
    shell_tokens(command)
        .into_iter()
        .filter_map(|(range, token)| Some((range, syntax.style_for_name(token.capture_name())?)))
        .collect()
}

pub fn shell_command_name(command: &str) -> Option<SharedString> {
    shell_tokens(command)
        .into_iter()
        .find(|(_, token)| *token == ShellToken::Command)
        .map(|(range, _)| command[range].to_string().into())
}

#[derive(IntoElement, RegisterComponent)]
pub struct TerminalToolHeader {
    id: SharedString,
    hover_group: SharedString,
    working_dir: Option<SharedString>,
    command_name: Option<SharedString>,
    is_expanded: bool,
    elapsed: Option<Duration>,
    running: bool,
    truncated_tooltip: Option<SharedString>,
    failed: bool,
    exit_code: Option<i64>,
    on_toggle_expand: Option<ClickHandler>,
    on_stop: Option<ClickHandler>,
    stop_description: SharedString,
    command_slot: Option<AnyElement>,
}

impl TerminalToolHeader {
    pub fn new(
        id: impl Into<SharedString>,
        hover_group: impl Into<SharedString>,
        is_expanded: bool,
    ) -> Self {
        Self {
            id: id.into(),
            hover_group: hover_group.into(),
            working_dir: None,
            command_name: None,
            is_expanded,
            elapsed: None,
            running: false,
            truncated_tooltip: None,
            failed: false,
            exit_code: None,
            on_toggle_expand: None,
            on_stop: None,
            stop_description: "Also possible by placing your cursor inside the terminal and using regular terminal bindings.".into(),
            command_slot: None,
        }
    }

    pub fn working_dir(mut self, working_dir: Option<SharedString>) -> Self {
        self.working_dir = working_dir;
        self
    }

    pub fn command_name(mut self, command_name: Option<SharedString>) -> Self {
        self.command_name = command_name;
        self
    }

    pub fn elapsed(mut self, elapsed: Duration) -> Self {
        self.elapsed = Some(elapsed);
        self
    }

    pub fn running(mut self, running: bool) -> Self {
        self.running = running;
        self
    }

    pub fn truncated(mut self, tooltip: impl Into<SharedString>) -> Self {
        self.truncated_tooltip = Some(tooltip.into());
        self
    }

    pub fn failed(mut self, exit_code: Option<i64>) -> Self {
        self.failed = true;
        self.exit_code = exit_code;
        self
    }

    pub fn on_toggle_expand(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_toggle_expand = Some(Box::new(handler));
        self
    }

    pub fn on_stop(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_stop = Some(Box::new(handler));
        self
    }

    pub fn stop_description(mut self, description: impl Into<SharedString>) -> Self {
        self.stop_description = description.into();
        self
    }

    pub fn command_slot(mut self, element: impl IntoElement) -> Self {
        self.command_slot = Some(element.into_any_element());
        self
    }
}

impl RenderOnce for TerminalToolHeader {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let font_size = LabelSize::Custom(rems(
            ThemeSettings::get_global(cx).agent_ui_font_size(cx) / window.rem_size(),
        ));
        let show_elapsed = self
            .elapsed
            .is_some_and(|elapsed| elapsed > ELAPSED_DISPLAY_THRESHOLD);

        let Self {
            id,
            hover_group,
            working_dir,
            command_name,
            is_expanded,
            elapsed,
            running,
            truncated_tooltip,
            failed,
            exit_code,
            on_toggle_expand,
            on_stop,
            stop_description,
            command_slot,
        } = self;

        let child_id = |name: &str| format!("terminal-tool-{name}-{id}");

        let title = if running {
            "正在运行命令"
        } else {
            "运行命令"
        };

        let header_row = h_flex()
            .id(child_id("header"))
            .min_h(rems_from_px(28_f32))
            .py_1()
            .px_1()
            .flex_none()
            .items_center()
            .gap_1()
            .justify_between()
            .border_b_1()
            .border_color(cx.theme().colors().editor_foreground.opacity(0.12))
            .child(
                h_flex()
                    .relative()
                    .flex_none()
                    .size_5()
                    .justify_center()
                    .child(
                        div()
                            .when(on_toggle_expand.is_some(), |this| {
                                this.group_hover(&hover_group, |style| style.invisible())
                            })
                            .child(
                                Icon::new(IconName::ToolTerminal)
                                    .size(IconSize::Small)
                                    .color(Color::Muted),
                            ),
                    )
                    .when_some(on_toggle_expand, |this, handler| {
                        this.child(
                            h_flex().absolute().inset_0().justify_center().child(
                                Disclosure::new(child_id("disclosure"), is_expanded)
                                    .visible_on_hover(&hover_group)
                                    .on_click(handler),
                            ),
                        )
                    }),
            )
            .child(
                h_flex()
                    .id(child_id("title"))
                    .flex_1()
                    .min_w_0()
                    .gap_1p5()
                    .overflow_hidden()
                    .child(
                        Label::new(title)
                            .size(font_size)
                            .color(Color::Muted)
                            .truncate(),
                    )
                    .when_some(command_name, |this, command_name| {
                        this.child(
                            Label::new(command_name)
                                .size(font_size)
                                .color(Color::Placeholder)
                                .truncate(),
                        )
                    })
                    .when_some(working_dir, |this, working_dir| {
                        this.tooltip(Tooltip::text(working_dir))
                    }),
            )
            .when(show_elapsed, |header| {
                let elapsed = elapsed.unwrap_or_default();
                header.child(
                    Label::new(format!("({})", duration_alt_display(elapsed)))
                        .buffer_font(cx)
                        .color(Color::Muted)
                        .size(font_size)
                        .mr_0p5()
                        .when(truncated_tooltip.is_some(), |s| s.mr_0()),
                )
            })
            .when(running, |header| {
                header
                    .gap_1p5()
                    .child(
                        Icon::new(IconName::LoadCircle)
                            .size(IconSize::Small)
                            .color(Color::Muted)
                            .with_rotate_animation(2),
                    )
                    .when_some(on_stop, |header, handler| {
                        header
                            .child(Divider::vertical().color(DividerColor::Border).ml_1())
                            .child(
                                IconButton::new(child_id("stop"), IconName::Stop)
                                    .icon_size(IconSize::Small)
                                    .icon_color(Color::Error)
                                    .tooltip(move |_window, cx| {
                                        Tooltip::with_meta(
                                            "停止此命令",
                                            None,
                                            stop_description.clone(),
                                            cx,
                                        )
                                    })
                                    .on_click(handler),
                            )
                    })
            })
            .when_some(truncated_tooltip, |header, tooltip| {
                header.child(
                    IconButton::new(child_id("truncated"), IconName::Info)
                        .cursor_style(CursorStyle::Arrow)
                        .style(ButtonStyle::Transparent)
                        .icon_size(IconSize::Small)
                        .icon_color(Color::Muted)
                        .tooltip(Tooltip::text(tooltip)),
                )
            })
            .when(failed, |header| {
                header
                    .debug_selector(|| format!("terminal-tool-failed-{exit_code:?}"))
                    .child(
                        IconButton::new(child_id("failed"), IconName::Close)
                            .cursor_style(CursorStyle::Arrow)
                            .style(ButtonStyle::Transparent)
                            .icon_size(IconSize::Small)
                            .icon_color(Color::Error)
                            .when_some(exit_code, |this, code| {
                                this.tooltip(Tooltip::text(format!("退出代码为 {code}")))
                            }),
                    )
            });

        v_flex()
            .group(hover_group)
            .text_xs()
            .child(header_row)
            .children(command_slot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn running_header_only_offers_stop_when_control_is_available(cx: &mut gpui::TestAppContext) {
        struct Header {
            stoppable: bool,
            stops: usize,
        }
        impl Render for Header {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div().w(px(400.)).child(
                    TerminalToolHeader::new("test", "test", true)
                        .running(true)
                        .when(self.stoppable, |header| {
                            header.on_stop(cx.listener(|this, _, _, _| this.stops += 1))
                        }),
                )
            }
        }

        crate::test_support::init_test(cx);
        let (header, cx) = cx.add_window_view(|_, _| Header {
            stoppable: false,
            stops: 0,
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("ICON-Stop").is_none());

        header.update(cx, |header, cx| {
            header.stoppable = true;
            cx.notify();
        });
        let stop = cx
            .debug_bounds("ICON-Stop")
            .expect("owned process Stop control");
        cx.simulate_click(stop.center(), gpui::Modifiers::default());
        assert_eq!(header.read_with(cx, |header, _| header.stops), 1);
    }
}

impl Component for TerminalToolHeader {
    fn scope() -> ComponentScope {
        ComponentScope::Agent
    }

    fn name() -> &'static str {
        "终端工具头部"
    }

    fn description() -> &'static str {
        "代理面板中终端工具调用卡片的顶部。"
    }

    fn preview(_window: &mut Window, cx: &mut App) -> AnyElement {
        let card = |_id: &'static str, header: TerminalToolHeader| {
            v_flex()
                .w_full()
                .border_1()
                .border_color(cx.theme().colors().editor_foreground.opacity(0.12))
                .rounded_md()
                .overflow_hidden()
                .child(
                    header.command_name(Some("cargo".into())).command_slot(
                        div().px_1p5().pb_1().child(
                            Label::new("cargo build --release")
                                .buffer_font(cx)
                                .size(LabelSize::XSmall),
                        ),
                    ),
                )
                .into_any_element()
        };

        v_flex()
            .gap_4()
            .child(example_group(vec![
                single_example(
                    "运行中",
                    card(
                        "running",
                        TerminalToolHeader::new(
                            "running",
                            "preview-terminal-header-group-running",
                            false,
                        )
                        .running(true),
                    ),
                ),
                single_example(
                    "已完成(长时间运行)",
                    card(
                        "elapsed",
                        TerminalToolHeader::new(
                            "elapsed",
                            "preview-terminal-header-group-elapsed",
                            false,
                        )
                        .elapsed(Duration::from_secs(83)),
                    ),
                ),
                single_example(
                    "输出已截断",
                    card(
                        "truncated",
                        TerminalToolHeader::new(
                            "truncated",
                            "preview-terminal-header-group-truncated",
                            true,
                        )
                        .truncated(
                            "Output is 2.5 MB long, and to avoid unexpected token \
                                     usage, only 16 KB was sent back to the agent.",
                        ),
                    ),
                ),
                single_example(
                    "失败,退出代码",
                    card(
                        "failed",
                        TerminalToolHeader::new(
                            "failed",
                            "preview-terminal-header-group-failed",
                            false,
                        )
                        .failed(Some(101)),
                    ),
                ),
                single_example(
                    "同时显示所有状态",
                    card(
                        "kitchen-sink",
                        TerminalToolHeader::new(
                            "kitchen-sink",
                            "preview-terminal-header-group-kitchen-sink",
                            true,
                        ),
                    ),
                ),
            ]))
            .into_any_element()
    }
}
