//! Frames that redraw only a retained list while the rest of the window stays as it was, as
//! the agent panel draws them while something in one of its rows animates: a hover spring, a
//! step fold, a spinner. A `GPUI_LIST_RETENTION_STATS` log of such a session showed 83 of 84
//! rows replayed and about 1.5 ms spent in the list, while the frame overlay showed draws of
//! over 5 ms: work that scales with the whole window, rather than with what changed, decides
//! these frames.
//!
//! The window is shaped like a workspace with the agent panel docked: a title bar, a project
//! panel, an editor and a status bar, each a cached view, beside a panel whose retained
//! `list` holds 84 rows of messages, tool calls, code blocks and folded steps. Glyphs are
//! painted as one quad each, so the workload paints a realistic number of primitives on
//! platforms whose headless text system shapes no text.
//!
//! - `replay`: every row replays; each frame only asks the list to redraw.
//! - `animated-row`: one visible row runs an animation, so it is built again every frame
//!   while the others replay, as with the hover springs that dominated the log.
//! - `scroll`: the list scrolls a wheel step every frame, back and forth, so its rows replay
//!   moved, as while scrolling the agent panel.
//! - `refresh`: frames alternate between a window refresh, which paints every view anew, and a
//!   list redraw that replays everything that refresh painted.

use std::{fmt, time::Duration};

use gpui::prelude::*;
use gpui::{
    Animation, AnimationExt as _, AnyElement, BenchAppContext, Bounds, Context, Entity, Hsla,
    ListAlignment, ListState, Pixels, StyleRefinement, Window, canvas, div, fill, hsla, point, px,
    size,
};

const ROWS: usize = 84;
const ANIMATED_ROW: usize = 1;
const SCROLL_STEP: f32 = 24.;
/// Frames scrolled in one direction before turning back.
const SCROLL_FRAMES: usize = 60;
const LINE_HEIGHT: f32 = 20.;
const GLYPH_ADVANCE: f32 = 7.;

fn text_color() -> Hsla {
    hsla(0., 0., 0.82, 1.)
}

fn muted_color() -> Hsla {
    hsla(0., 0., 0.55, 1.)
}

/// One text element's glyphs: `lines` lines filled to between half and nine tenths of the
/// width, with a space every few glyphs.
fn text_block(lines: usize, seed: usize, color: Hsla) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| paint_lines(bounds, lines, seed, color, window),
    )
    .w_full()
    .h(px(lines as f32 * LINE_HEIGHT))
}

fn paint_lines(
    bounds: Bounds<Pixels>,
    lines: usize,
    seed: usize,
    color: Hsla,
    window: &mut Window,
) {
    let capacity = ((bounds.size.width.as_f32() / GLYPH_ADVANCE) as usize).max(1);
    for line in 0..lines {
        let glyphs = (capacity * (5 + (seed + line * 7) % 5) / 10).max(1);
        let top = bounds.origin.y + px(line as f32 * LINE_HEIGHT + 4.);
        for glyph in 0..glyphs {
            if (glyph + seed + line) % 6 == 5 {
                continue;
            }
            let left = bounds.origin.x + px(glyph as f32 * GLYPH_ADVANCE);
            window.paint_quad(fill(
                Bounds::new(point(left, top), size(px(GLYPH_ADVANCE - 1.), px(12.))),
                color,
            ));
        }
    }
}

#[derive(Clone, Copy)]
enum Panel {
    TitleBar,
    ProjectPanel,
    Editor,
    StatusBar,
}

/// Workspace chrome that never changes while the panel animates, drawn from the view cache in
/// every measured frame.
struct StaticPanel {
    panel: Panel,
}

impl Render for StaticPanel {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let container = div().size_full().flex().overflow_hidden();
        match self.panel {
            Panel::TitleBar => container
                .bg(hsla(0., 0., 0.14, 1.))
                .gap(px(2.))
                .children((0..10).map(|tab| {
                    div()
                        .id(("tab", tab))
                        .w(px(140.))
                        .h_full()
                        .px(px(8.))
                        .pt(px(8.))
                        .bg(hsla(0., 0., 0.18, 1.))
                        .on_hover(|_, _, _| {})
                        .child(text_block(1, tab, muted_color()))
                }))
                .into_any_element(),
            Panel::ProjectPanel => container
                .flex_col()
                .bg(hsla(0., 0., 0.13, 1.))
                .children((0..40).map(|entry| {
                    div()
                        .id(("entry", entry))
                        .h(px(22.))
                        .flex_none()
                        .flex()
                        .gap(px(4.))
                        .px(px(8.))
                        .on_hover(|_, _, _| {})
                        .child(
                            div()
                                .size(px(14.))
                                .flex_none()
                                .mt(px(4.))
                                .bg(hsla(0.6, 0.5, 0.5, 1.)),
                        )
                        .child(div().w(px(180.)).child(text_block(1, entry, text_color())))
                }))
                .into_any_element(),
            Panel::Editor => container
                .bg(hsla(0., 0., 0.12, 1.))
                .child(
                    div()
                        .w(px(48.))
                        .flex_none()
                        .child(text_block(50, 3, muted_color())),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(text_block(50, 0, text_color())),
                )
                .into_any_element(),
            Panel::StatusBar => container
                .bg(hsla(0., 0., 0.15, 1.))
                .gap(px(12.))
                .px(px(8.))
                .children((0..8).map(|item| {
                    div()
                        .id(("status", item))
                        .w(px(90.))
                        .on_hover(|_, _, _| {})
                        .child(text_block(1, item, muted_color()))
                }))
                .into_any_element(),
        }
    }
}

/// An agent-panel-like transcript: messages, tool calls, code blocks and folded steps, the
/// last of which take no height.
struct AgentPane {
    list_state: ListState,
    animated_row: Option<usize>,
}

impl AgentPane {
    fn redraw_list(&mut self, cx: &mut Context<Self>) {
        self.list_state.request_redraw(cx.entity_id(), cx);
    }

    fn row(index: usize, animated: bool) -> AnyElement {
        let row = div().id(("row", index)).w_full().px(px(16.)).py(px(4.));
        let row = match index {
            5 | 40 => row.child(div().p(px(8.)).bg(hsla(0., 0., 0.16, 1.)).child(text_block(
                30,
                index,
                text_color(),
            ))),
            _ => match index % 12 {
                0 => row.child(
                    div()
                        .id(("message", index))
                        .p(px(8.))
                        .border_1()
                        .border_color(hsla(0., 0., 0.3, 1.))
                        .bg(hsla(0., 0., 0.17, 1.))
                        .on_hover(|_, _, _| {})
                        .child(text_block(3, index, text_color())),
                ),
                1 | 9 | 10 => row.child(text_block(
                    if index % 12 == 1 { 6 } else { 3 },
                    index,
                    text_color(),
                )),
                2..=6 => div().id(("folded", index)).w_full().h(px(0.)),
                7 | 8 => row.child(
                    div()
                        .id(("tool", index))
                        .h(px(28.))
                        .flex()
                        .gap(px(6.))
                        .on_hover(|_, _, _| {})
                        .child(
                            div()
                                .size(px(14.))
                                .flex_none()
                                .mt(px(4.))
                                .bg(hsla(0.3, 0.5, 0.5, 1.)),
                        )
                        .child(div().flex_1().child(text_block(1, index, muted_color()))),
                ),
                _ => row.child(div().p(px(8.)).bg(hsla(0., 0., 0.16, 1.)).child(text_block(
                    8,
                    index,
                    text_color(),
                ))),
            },
        };
        if animated {
            row.child(
                div()
                    .size(px(12.))
                    .bg(hsla(0.55, 0.6, 0.6, 1.))
                    .with_animation(
                        ("pulse", index),
                        Animation::new(Duration::from_millis(1200)).repeat(),
                        |indicator, delta| indicator.opacity(0.4 + 0.6 * delta),
                    ),
            )
            .into_any_element()
        } else {
            row.into_any_element()
        }
    }
}

impl Render for AgentPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let animated_row = self.animated_row;
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(hsla(0., 0., 0.11, 1.))
            .child(
                div()
                    .h(px(36.))
                    .flex_none()
                    .px(px(12.))
                    .pt(px(8.))
                    .child(text_block(1, 7, text_color())),
            )
            .child(
                gpui::list(
                    self.list_state.clone(),
                    cx.processor(move |_, index: usize, _, _| {
                        Self::row(index, animated_row == Some(index))
                    }),
                )
                .retain_rows()
                .flex_1(),
            )
            .child(
                div()
                    .h(px(160.))
                    .flex_none()
                    .p(px(8.))
                    .bg(hsla(0., 0., 0.15, 1.))
                    .child(text_block(5, 1, text_color())),
            )
    }
}

struct Workspace {
    title_bar: Entity<StaticPanel>,
    project_panel: Entity<StaticPanel>,
    editor: Entity<StaticPanel>,
    status_bar: Entity<StaticPanel>,
    agent: Entity<AgentPane>,
}

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let full = || StyleRefinement::default().size_full();
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(40.))
                    .flex_none()
                    .child(self.title_bar.clone().cached(full())),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .w(px(260.))
                            .flex_none()
                            .h_full()
                            .child(self.project_panel.clone().cached(full())),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(self.editor.clone().cached(full())),
                    )
                    .child(
                        div()
                            .w(px(812.))
                            .flex_none()
                            .h_full()
                            // Docks cache their panel views, as the agent panel's dock does.
                            .child(self.agent.clone().cached(full())),
                    ),
            )
            .child(
                div()
                    .h(px(28.))
                    .flex_none()
                    .child(self.status_bar.clone().cached(full())),
            )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Workload {
    Replay,
    AnimatedRow,
    Scroll,
    Refresh,
}

impl fmt::Display for Workload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Replay => "replay",
            Self::AnimatedRow => "animated-row",
            Self::Scroll => "scroll",
            Self::Refresh => "refresh",
        })
    }
}

#[gpui::bench(
    inputs = [Workload::Replay, Workload::AnimatedRow, Workload::Scroll, Workload::Refresh],
    input_name = "workload",
    group = "ListRedraw/agent panel",
    fps = 120
)]
fn agent_panel(workload: &Workload, cx: &mut BenchAppContext) {
    let mut window = cx.add_empty_window();
    let agent = window.update(|window, cx| {
        let agent = cx.new(|_| AgentPane {
            list_state: ListState::new(ROWS, ListAlignment::Top, px(4000.)),
            animated_row: (*workload == Workload::AnimatedRow).then_some(ANIMATED_ROW),
        });
        window.replace_root(cx, |_, cx| {
            let panel = |panel, cx: &mut Context<Workspace>| cx.new(|_| StaticPanel { panel });
            Workspace {
                title_bar: panel(Panel::TitleBar, cx),
                project_panel: panel(Panel::ProjectPanel, cx),
                editor: panel(Panel::Editor, cx),
                status_bar: panel(Panel::StatusBar, cx),
                agent: agent.clone(),
            }
        });
        agent
    });
    cx.run_until_idle();
    // Warm both frame buffers, then record every row, so measured frames replay them.
    window.update(|window, _| window.refresh());
    cx.run_until_idle();
    for _ in 0..8 {
        window.update(|_, cx| agent.update(cx, |agent, cx| agent.redraw_list(cx)));
        cx.run_until_idle();
    }
    window.update(|window, _| {
        if std::env::var("GPUI_BENCH_SCENE_STATS").as_deref() == Ok("1") {
            let scene = window.rendered_scene();
            eprintln!(
                "scene stats ListRedraw/agent panel/{workload}: quads={}, batches={}",
                scene.quads.len(),
                scene.batches().count(),
            );
        }
    });
    let workload = *workload;
    let mut frame = 0;
    cx.bench_renderer(agent, move |agent, window, cx| {
        frame += 1;
        match workload {
            Workload::Replay | Workload::AnimatedRow => agent.redraw_list(cx),
            Workload::Scroll => {
                let step = if frame / SCROLL_FRAMES % 2 == 0 {
                    SCROLL_STEP
                } else {
                    -SCROLL_STEP
                };
                agent.list_state.scroll_by(px(step));
                agent.list_state.notify_scroll(cx.entity_id(), cx);
            }
            Workload::Refresh if frame % 2 == 0 => window.refresh(),
            Workload::Refresh => agent.redraw_list(cx),
        }
    });
    window.update(|window, _| window.remove_window());
}

// Frames take a few milliseconds, so a 1 s measurement is already hundreds of frames.
gpui::bench_group!(
    name = benches;
    config = criterion::Criterion::default()
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(2))
        .sample_size(20);
    targets = agent_panel
);
gpui::bench_main!(benches);
