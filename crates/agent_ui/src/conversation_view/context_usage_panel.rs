use agent::{ContextBreakdown, ContextCategoryKind};
use gpui::{ClickEvent, Hsla, hsla, relative};
use ui::{Divider, Tooltip, prelude::*};

use crate::humanize_token_count;

type CloseHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

fn category_color(kind: ContextCategoryKind) -> Hsla {
    match kind {
        ContextCategoryKind::SystemPrompt => hsla(220. / 360., 0.06, 0.55, 1.),
        ContextCategoryKind::Tools => hsla(275. / 360., 0.45, 0.72, 1.),
        ContextCategoryKind::Rules => hsla(215. / 360., 0.70, 0.62, 1.),
        ContextCategoryKind::Skills => hsla(145. / 360., 0.45, 0.52, 1.),
        ContextCategoryKind::Mcp => hsla(290. / 360., 0.55, 0.62, 1.),
        ContextCategoryKind::Conversation => hsla(28. / 360., 0.70, 0.55, 1.),
    }
}

fn cache_color() -> Hsla {
    hsla(185. / 360., 0.55, 0.52, 1.)
}

fn swatch(color: Hsla) -> Div {
    div().flex_none().size(px(8.)).rounded_full().bg(color)
}

#[derive(IntoElement)]
pub(super) struct ContextUsagePanel {
    breakdown: ContextBreakdown,
    cost_usd: Option<f64>,
    on_close: CloseHandler,
}

impl ContextUsagePanel {
    pub fn new(
        breakdown: ContextBreakdown,
        cost_usd: Option<f64>,
        on_close: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            breakdown,
            cost_usd,
            on_close: Box::new(on_close),
        }
    }
}

impl RenderOnce for ContextUsagePanel {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let breakdown = self.breakdown;
        let max_tokens = breakdown.max_tokens.max(1) as f32;
        let percentage = (breakdown.used_tokens as f32 / max_tokens * 100.).round() as u32;
        let categories = breakdown
            .categories
            .iter()
            .filter(|category| category.tokens > 0)
            .collect::<Vec<_>>();

        let colors = cx.theme().colors();

        let header = h_flex()
            .gap_1()
            .child(Label::new("上下文用量").size(LabelSize::Custom(rems(1.))))
            .child(
                Label::new(format!("{percentage}%"))
                    .size(LabelSize::Custom(rems(1.)))
                    .color(Color::Accent),
            )
            .child(div().flex_1())
            .child(
                Label::new(format!(
                    "{} / {}",
                    humanize_token_count(breakdown.used_tokens),
                    humanize_token_count(breakdown.max_tokens),
                ))
                .size(LabelSize::Custom(rems(1.)))
                .color(Color::Muted),
            )
            .child(
                IconButton::new("close-context-usage", IconName::Close)
                    .icon_size(IconSize::XSmall)
                    .icon_color(Color::Muted)
                    .on_click(self.on_close),
            );

        let bar = h_flex()
            .w_full()
            .h(px(4.))
            .gap(px(1.))
            .rounded_full()
            .overflow_hidden()
            .bg(colors.element_background)
            .children(categories.iter().map(|category| {
                div()
                    .h_full()
                    .flex_none()
                    .min_w(px(2.))
                    .w(relative(category.tokens as f32 / max_tokens))
                    .bg(category_color(category.kind))
            }));

        let row = |color: Hsla, label: SharedString, value: String, value_color: Color| {
            h_flex()
                .gap_1p5()
                .child(swatch(color))
                .child(Label::new(label).size(LabelSize::Custom(rems(1.))))
                .child(div().flex_1())
                .child(Label::new(value).size(LabelSize::Custom(rems(1.))).color(value_color))
        };

        let legend = v_flex()
            .gap_0p5()
            .children(categories.iter().map(|category| {
                row(
                    category_color(category.kind),
                    category.kind.label().into(),
                    humanize_token_count(category.tokens),
                    Color::Muted,
                )
            }));

        let cache = &breakdown.cache;
        let hit_rate = cache
            .basis_points
            .map(|bp| format!("{}.{:02}%", bp / 100, bp % 100))
            .unwrap_or_else(|| "—".to_string());
        let cache_row = row(cache_color(), "缓存命中率".into(), hit_rate, Color::Default)
            .id("context-usage-cache-hit-rate")
            .tooltip(Tooltip::text(format!(
                "读取 / (读取 + 写入 + 非缓存)\n读取 {} · 写入 {} · 非缓存 {}",
                humanize_token_count(cache.read),
                humanize_token_count(cache.write),
                humanize_token_count(cache.uncached),
            )));

        let cost = self
            .cost_usd
            .filter(|amount| amount.is_finite() && *amount >= 0.)
            .map(|amount| format!("${amount:.2}"))
            .unwrap_or_else(|| "—".to_string());
        let cost_row = row(
            hsla(45. / 360., 0.75, 0.60, 1.),
            "对话费用".into(),
            cost,
            Color::Default,
        )
        .id("context-usage-conversation-cost")
        .tooltip(Tooltip::text(
            "按模型参考价估算或由服务商提供，实际费用以账单为准。缺少美元价格时显示 —。",
        ));

        v_flex()
            .id("context-usage-panel")
            .occlude()
            .elevation_2(cx)
            .border_color(colors.border)
            .px_2p5()
            .pt_3()
            .pb_2()
            .gap_1p5()
            .child(header)
            .child(bar)
            .child(legend)
            .child(Divider::horizontal())
            .child(cache_row)
            .child(cost_row)
    }
}
