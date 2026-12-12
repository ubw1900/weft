use agent_settings::AgentSettings;
use gpui::{IntoElement, ParentElement, RenderOnce};
use settings::Settings as _;
use ui::{TintColor, prelude::*};

use crate::conversation_view::ThreadView;

#[derive(IntoElement)]
pub struct ApiKeysWithoutProviders;

impl ApiKeysWithoutProviders {
    pub fn new() -> Self {
        Self
    }
}

impl RenderOnce for ApiKeysWithoutProviders {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let max_content_width = AgentSettings::get_global(cx).max_content_width;

        let card = h_flex()
            .w_full()
            .px_3()
            .py_2p5()
            .gap_3()
            .rounded(px(14.))
            .border_1()
            .border_color(cx.theme().colors().border_variant)
            .bg(ThreadView::chat_surface_bg(cx))
            .child(
                h_flex()
                    .flex_none()
                    .size_8()
                    .justify_center()
                    .rounded_lg()
                    .bg(cx.theme().status().info_background)
                    .child(
                        Icon::new(IconName::Sparkle)
                            .size(IconSize::Small)
                            .color(Color::Accent),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(Label::new("连接模型提供商以开始使用"))
                    .child(
                        Label::new("添加 API Key、接入 Ollama / llama.cpp 等本地模型，或登录 ChatGPT 订阅")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .child(
                Button::new("configure-providers", "配置提供商")
                    .style(ButtonStyle::Tinted(TintColor::Accent))
                    .end_icon(Icon::new(IconName::ArrowRight).size(IconSize::XSmall))
                    .on_click(|_, window, cx| {
                        window.dispatch_action(
                            Box::new(zed_actions::OpenSettingsAt {
                                path: "llm_providers".to_string(),
                                target: None,
                            }),
                            cx,
                        );
                    }),
            );

        // Same box as the composer below so the card's edges line up with it.
        h_flex().px_4().pt_2().justify_center().child(
            div()
                .when_some(max_content_width, |this, max_w| this.flex_basis(max_w))
                .when(max_content_width.is_none(), |this| this.w_full())
                .flex_shrink_1()
                .flex_grow_0()
                .min_w_0()
                .child(card),
        )
    }
}
