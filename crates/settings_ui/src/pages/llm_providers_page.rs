use std::{
    collections::HashSet,
    sync::Arc,
    time::{Duration, Instant},
};

use agent_servers::{
    ANTIGRAVITY_ID, ANTIGRAVITY_NAME, AntigravityModelCatalog, antigravity_model_cost_info,
    antigravity_model_id,
};
use agent_settings::AgentSettings;
use agent_ui::{AgentPanel, QuotaSource};
use anyhow::Context as _;
use collections::HashMap;
use convert_case::{Case, Casing};
use editor::Editor;
use futures::{AsyncReadExt as _, FutureExt as _, StreamExt as _};
use gpui::{
    AnyView, AsyncApp, Div, Entity, Focusable as _, PromptLevel, ReadGlobal as _, ScrollHandle,
    Task, prelude::*,
};
use http_client::{AsyncBody, HttpClient, Method, Request};
use language_model::quota::QuotaRefresh;
use language_model::{
    ApiKeyConfiguration, CreateProviderSettingsView, IconOrSvg, LanguageModel,
    LanguageModelCompletionEvent, LanguageModelId, LanguageModelProvider, LanguageModelProviderId,
    LanguageModelRegistry, LanguageModelRequest, LanguageModelRequestMessage, OPEN_AI_PROVIDER_ID,
    ProviderSettingsView, Role,
};
use language_models::provider::{
    anthropic_compatible::AnthropicCompatibleSettings,
    api_compatible::ApiCompatibleProviderSettings,
    gemini_compatible::{self, GeminiCompatibleSettings},
    open_ai_compatible::OpenAiCompatibleSettings,
    openai_subscribed::PROVIDER_ID as CHATGPT_PROVIDER_ID,
};

use serde::Deserialize;
use settings::{
    AnthropicCompatibleAvailableModel, AnthropicCompatibleModelCapabilities,
    AnthropicCompatibleSettingsContent, GeminiCompatibleAvailableModel,
    GeminiCompatibleSettingsContent, ModelMode, OpenAiCompatibleAvailableModel,
    OpenAiCompatibleModelCapabilities, OpenAiCompatibleSettingsContent, OpenAiReasoningEffort,
    Settings as _, SettingsStore,
};
use ui::{
    ButtonLink, Chip, ConfiguredApiCard, ContextMenu, ContextMenuEntry, Divider, DropdownMenu,
    DropdownStyle, IconPosition, Indicator, PopoverMenu, PopoverMenuHandle, Switch, ToggleState,
    Tooltip, prelude::*,
};
use ui_input::InputField;
use util::ResultExt as _;

use crate::SettingsWindow;

pub(super) fn configured_model_providers(cx: &App) -> Vec<Arc<dyn LanguageModelProvider>> {
    LanguageModelRegistry::read_global(cx)
        .visible_providers()
        .into_iter()
        .filter(|provider| provider.is_added(cx))
        .collect()
}

pub(crate) fn render_llm_providers_page(
    settings_window: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let antigravity = render_antigravity_model_group(settings_window, cx);
    let providers = configured_model_providers(cx);

    let content = if providers.is_empty() && antigravity.is_none() {
        render_empty_state(cx)
    } else {
        let groups: Vec<_> = providers
            .iter()
            .map(|provider| render_provider_group(settings_window, provider, window, cx))
            .collect();
        v_flex()
            .w_full()
            .gap_3()
            .children(groups)
            .children(antigravity)
            .into_any_element()
    };

    v_flex()
        .id("llm-providers-page")
        .size_full()
        .pt_4()
        .px_8()
        .pb_16()
        .track_scroll(scroll_handle)
        .overflow_y_scroll()
        .child(content)
        .into_any_element()
}

enum AntigravityAction {
    Refresh,
    RefreshQuota,
    SignIn,
    SignOut,
}

fn update_antigravity(
    settings: &SettingsWindow,
    action: AntigravityAction,
    cx: &mut App,
) -> Task<anyhow::Result<()>> {
    let project = settings.active_project(cx).filter(|project| project.read(cx).is_local());
    let connection = settings.original_window.and_then(|window| {
        let workspace = window.read(cx).ok()?.workspace();
        let panel = workspace.read(cx).panel::<AgentPanel>(cx)?;
        panel.read(cx).connection_store().read(cx).active_acp_connections(cx)
            .into_iter().find(|active| active.agent_id.as_ref() == ANTIGRAVITY_ID)
            .map(|active| active.connection)
    });
    AntigravityModelCatalog::global(cx).update(cx, |catalog, cx| {
        match action {
            AntigravityAction::SignOut => return catalog.sign_out(project, connection, cx),
            AntigravityAction::Refresh => {
                if let Some(project) = project {
                    catalog.refresh(project, connection, cx);
                }
            }
            AntigravityAction::RefreshQuota => {
                if let Some(project) = project {
                    catalog.refresh_quota(
                        project,
                        connection,
                        agent_servers::AntigravityQuotaRefresh::Manual,
                        cx,
                    );
                }
            }
            AntigravityAction::SignIn => {
                if catalog.is_signing_in() {
                    catalog.open_login_url(cx);
                } else if let Some(project) = project {
                    catalog.begin_sign_in(project, connection, catalog.is_authenticated(), cx);
                }
            }
        }
        Task::ready(Ok(()))
    })
}

fn open_antigravity_configuration(
    settings: &mut SettingsWindow,
    adding: bool,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) {
    settings.adding_provider = adding.then(|| LanguageModelProviderId(ANTIGRAVITY_ID.into()));
    settings.push_dynamic_sub_page(
        ANTIGRAVITY_NAME, "模型配置", Some("llm_providers"), true,
        render_antigravity_configuration, window, cx,
    );
}

fn render_antigravity_configuration(
    settings: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let catalog = AntigravityModelCatalog::global(cx);
    let local = settings.active_project(cx).is_some_and(|project| project.read(cx).is_local());
    let state = catalog.read(cx);
    let authenticated = state.is_authenticated();
    let signing_in = state.is_signing_in();
    let has_url = state.has_login_url(cx);
    let probing = state.is_probing();
    let error = state.error().cloned();
    if authenticated && !probing && error.is_none()
        && settings.adding_provider.as_ref().is_some_and(|id| id.0.as_ref() == ANTIGRAVITY_ID)
    {
        cx.defer_in(window, |this, window, cx| {
            if this.adding_provider.as_ref().is_some_and(|id| id.0.as_ref() == ANTIGRAVITY_ID) {
                this.adding_provider = None;
                this.pop_sub_page(window, cx);
            }
        });
    }
    let label = if has_url { "在浏览器继续" } else if signing_in { "正在登录…" }
        else if authenticated { "重新登录" } else { "登录" };
    v_flex().id("antigravity-configuration").size_full().pt_2p5().px_8().pb_16().gap_3()
        .track_scroll(scroll_handle).overflow_y_scroll()
        .when(authenticated && !signing_in, |this| this.child(
            ConfiguredApiCard::new("antigravity-logout", "已登录 Google Antigravity")
                .button_label("退出登录")
                .on_click(cx.listener(|this, _, _, cx| {
                    update_antigravity(this, AntigravityAction::SignOut, cx).detach_and_log_err(cx);
                })),
        ))
        .child(Label::new(if !local {
            "请先打开一个本地项目后再登录 Google Antigravity (acp)。"
        } else if signing_in {
            "请在浏览器中完成 Google 登录，成功后会自动加载模型。"
        } else {
            "使用 Google 账号登录 Antigravity，在 Weft Pi Agent 中选择模型。"
        }).color(Color::Muted))
        .child(h_flex().gap_2()
            .child(Button::new("antigravity-login", label)
                .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                .disabled(!local || (probing && !has_url))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.adding_provider = Some(LanguageModelProviderId(ANTIGRAVITY_ID.into()));
                    update_antigravity(this, AntigravityAction::SignIn, cx).detach_and_log_err(cx);
                })))
            .when(signing_in, |this| this.child(Button::new("antigravity-cancel", "取消")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.adding_provider = None;
                    catalog.update(cx, |catalog, cx| catalog.stop_waiting_for_login(cx));
                })))))
        .when_some(error, |this, error| this.child(Label::new(error).color(Color::Error)))
        .into_any_element()
}

fn configure_antigravity(adding: bool, window: &mut Window, cx: &mut Context<SettingsWindow>) {
    let answer = (!adding).then(|| window.prompt(
        PromptLevel::Warning, "移除 Google Antigravity (acp)？",
        Some("将退出登录并移除提供商和模型，不会删除已有聊天记录。"), &["移除", "取消"], cx,
    ));
    let fs = <dyn fs::Fs>::global(cx);
    cx.spawn_in(window, async move |this, cx| {
        if let Some(answer) = answer {
            if answer.await != Ok(0) { return anyhow::Ok(()) }
            this.update(cx, |this, cx| update_antigravity(this, AntigravityAction::SignOut, cx))?.await?;
        }
        let write = this.update(cx, |_, cx| settings::update_settings_file_with_completion(fs, cx, move |settings, _| {
            let servers = settings.agent_servers.get_or_insert_default();
            if adding {
                servers.entry(ANTIGRAVITY_ID.to_owned()).or_insert_with(agent_servers::default_settings_for_agent);
            } else {
                servers.remove(ANTIGRAVITY_ID);
            }
        }))?;
        if let Err(error) = write.await.unwrap_or_else(|error| Err(error.into())) {
            cx.prompt(PromptLevel::Warning, "无法保存 Antigravity 配置", Some(&error.to_string()), &["确定"]).await?;
        } else if adding {
            this.update_in(cx, |this, window, cx| open_antigravity_configuration(this, true, window, cx))?;
        }
        Ok(())
    }).detach_and_log_err(cx);
}

fn render_antigravity_model_group(
    settings_window: &SettingsWindow,
    cx: &mut Context<SettingsWindow>,
) -> Option<Div> {
    let catalog = AntigravityModelCatalog::global(cx);
    let state = catalog.read(cx);
    if !state.is_added(cx) { return None; }
    let project = settings_window.active_project(cx);
    let local = project.as_ref().is_some_and(|project| project.read(cx).is_local());
    let icon = project.and_then(|project| project.read(cx).agent_server_store().read(cx)
        .agent_icon(&project::AgentId::new(ANTIGRAVITY_ID)))
        .map(Icon::from_external_svg).unwrap_or_else(|| Icon::new(IconName::Sparkle));
    let probing = state.is_probing();
    let authenticated = state.is_authenticated();
    let models = state.models();
    let error = state.error().cloned().or_else(|| state.pricing_error(cx));
    let weak_window = cx.weak_entity();
    let quota_menu = QuotaSource::Antigravity(None).settings_menu(local, cx, {
        let settings_window = weak_window.clone();
        move |cx| {
            settings_window
                .update(cx, |settings, cx| {
                    update_antigravity(settings, AntigravityAction::RefreshQuota, cx)
                        .detach_and_log_err(cx);
                })
                .log_err();
        }
    });
    let header = h_flex()
        .w_full()
        .flex_wrap()
        .px_3()
        .py_2()
        .gap_2()
        .child(
            h_flex().min_w_0().gap_1p5()
                .child(icon.size(IconSize::Small).color(Color::Muted))
                .child(Label::new(ANTIGRAVITY_NAME).truncate())
                .child(Label::new("内置").size(LabelSize::Small).color(Color::Muted))
                .child(Indicator::dot().color(if authenticated { Color::Success } else { Color::Warning })),
        )
        .child(
            h_flex().ml_auto().gap_1()
            .children(quota_menu)
            .child(
                Button::new(
                    "refresh-antigravity-models",
                    if probing { "正在刷新…" } else { "刷新模型" },
                )
                .style(ButtonStyle::Subtle)
                .label_size(LabelSize::Small)
                .tab_index(0isize)
                .disabled(probing || !local || !authenticated)
                .on_click(cx.listener(|this, _, _, cx| {
                    update_antigravity(this, AntigravityAction::Refresh, cx).detach_and_log_err(cx);
                })),
            )
            .child(IconButton::new("configure-antigravity", IconName::Settings)
                .icon_size(IconSize::Small).icon_color(Color::Muted).tooltip(Tooltip::text("连接设置"))
                .on_click(cx.listener(|this, _, window, cx| open_antigravity_configuration(this, false, window, cx))))
            .child(PopoverMenu::new("antigravity-menu")
                .trigger(IconButton::new("antigravity-menu-trigger", IconName::Ellipsis)
                    .icon_size(IconSize::Small).icon_color(Color::Muted).tooltip(Tooltip::text("更多操作")))
                .anchor(gpui::Anchor::TopRight).attach(gpui::Anchor::BottomRight)
                .menu(move |window, cx| {
                    let settings_window = weak_window.clone();
                    Some(ContextMenu::build(window, cx, move |menu, _, _| {
                        menu.item(ContextMenuEntry::new("移除提供商").icon(IconName::Trash).icon_color(Color::Error)
                            .handler(move |window, cx| {
                                settings_window.update(cx, |_, cx| configure_antigravity(false, window, cx)).log_err();
                            }))
                    }))
                })),
        );
    Some(
        provider_group_card(header, cx)
            .when(!authenticated, |this| this.child(div().px_3().py_2().child(
                Button::new("open-antigravity-login", "登录 Google Antigravity")
                    .on_click(cx.listener(|this, _, window, cx| open_antigravity_configuration(this, true, window, cx))),
            )))
            .when_some(error, |this, error| {
                this.child(
                    div().px_3().py_2().child(
                        Label::new(error).size(LabelSize::Small).color(Color::Error),
                    ),
                )
            })
            .children(models.into_iter().filter(|_| authenticated).map(|model| {
                let id = antigravity_model_id(&model.value.0);
                let name = SharedString::from(model.value.0.to_string());
                let cost = antigravity_model_cost_info(&model.value.0, cx).map(|cost| cost.to_shared_string());
                let (status, test_button) = render_model_test_controls(
                    settings_window,
                    SpeedTestTarget::Antigravity(LanguageModelId(name.clone())),
                    cx,
                );
                model_row_with_name(name.clone(), name, cost)
                    .child(status)
                    .child(
                        h_flex().flex_none().gap_0p5()
                            .child(render_model_visibility_switch(id.clone(), &model.value.0, false, &id, cx))
                            .child(test_button),
                    )
            })),
    )
}

fn provider_group_card(header: impl IntoElement, cx: &App) -> Div {
    v_flex()
        .w_full()
        .min_w_0()
        .rounded_lg()
        .border_1()
        .border_color(cx.theme().colors().border_variant)
        .bg(cx.theme().colors().element_background)
        .child(header)
        .child(Divider::horizontal())
}

fn render_empty_state(cx: &App) -> AnyElement {
    h_flex()
        .p_4()
        .justify_center()
        .border_1()
        .border_dashed()
        .border_color(cx.theme().colors().border.opacity(0.6))
        .rounded_sm()
        .child(
            Label::new("尚未配置模型，点击右上角“添加提供商”开始。")
                .color(Color::Muted)
                .size(LabelSize::Small),
        )
        .into_any_element()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompatibleProviderKind {
    OpenAi,
    Anthropic,
    Gemini,
}

impl CompatibleProviderKind {
    fn label(self) -> &'static str {
        match self {
            Self::OpenAi => "OpenAI",
            Self::Anthropic => "Anthropic",
            Self::Gemini => "Gemini",
        }
    }

    fn api_url_placeholder(self) -> &'static str {
        match self {
            Self::OpenAi => "https://api.openai.com/v1",
            Self::Anthropic => "https://api.anthropic.com",
            Self::Gemini => "https://gateway.example.com/proxy/v1beta",
        }
    }

    fn credential_key(self, provider_id: &LanguageModelProviderId, api_url: &str) -> SharedString {
        match self {
            Self::OpenAi => OpenAiCompatibleSettings::credential_key(&provider_id.0, api_url),
            Self::Anthropic => AnthropicCompatibleSettings::credential_key(&provider_id.0, api_url),
            Self::Gemini => GeminiCompatibleSettings::credential_key(&provider_id.0, api_url),
        }
    }

    fn icon(self) -> IconName {
        match self {
            Self::OpenAi => IconName::AiOpenAiCompat,
            Self::Anthropic => IconName::AiAnthropicCompat,
            Self::Gemini => IconName::AiGemini,
        }
    }
}

pub(crate) fn render_add_llm_provider_popover(
    settings_window: &SettingsWindow,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let focus_handle = settings_window
        .llm_provider_add_focus_handle
        .clone()
        .tab_index(0)
        .tab_stop(true);

    let settings_window = cx.entity().downgrade();

    PopoverMenu::new("add-llm-provider-popover")
        .trigger(
            Button::new("add-llm-provider", "添加提供商")
                .style(ButtonStyle::Outlined)
                .track_focus(&focus_handle)
                .label_size(LabelSize::Small)
                .start_icon(
                    Icon::new(IconName::Plus)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                ),
        )
        .anchor(gpui::Anchor::TopRight)
        .offset(gpui::Point {
            x: px(0.0),
            y: px(2.0),
        })
        .menu(move |window, cx| {
            let settings_window = settings_window.clone();

            let add_antigravity = !AntigravityModelCatalog::global(cx).read(cx).is_added(cx);
            let antigravity_icon = project::AgentRegistryStore::try_global(cx).and_then(|registry| {
                registry.read(cx).agent(&project::AgentId::new(ANTIGRAVITY_ID))?.icon_path().cloned()
            });
            let builtin_providers: Vec<_> = LanguageModelRegistry::read_global(cx)
                .visible_providers()
                .into_iter()
                .filter(|provider| !provider.is_added(cx))
                .collect();
            Some(ContextMenu::build(
                window,
                cx,
                move |mut menu, _window, _cx| {
                    menu = menu.header("兼容 API");
                    for kind in [
                        CompatibleProviderKind::OpenAi,
                        CompatibleProviderKind::Anthropic,
                        CompatibleProviderKind::Gemini,
                    ] {
                        let settings_window = settings_window.clone();
                        let label = format!("{} 兼容 API", kind.label());
                        menu = menu.item(ContextMenuEntry::new(label).icon(kind.icon()).handler(
                            move |window, cx| {
                                settings_window
                                    .update(cx, |this, cx| {
                                        open_llm_provider_form(this, kind, window, cx);
                                    })
                                    .log_err();
                            },
                        ));
                    }
                    if add_antigravity || !builtin_providers.is_empty() {
                        menu = menu.separator().header("内置提供商");
                    }
                    if add_antigravity {
                        let settings_window = settings_window.clone();
                        let entry = ContextMenuEntry::new(ANTIGRAVITY_NAME);
                        let entry = match antigravity_icon {
                            Some(icon) => entry.custom_icon_svg(icon),
                            None => entry.icon(IconName::Sparkle),
                        };
                        menu = menu.item(entry.handler(move |window, cx| {
                                settings_window.update(cx, |_, cx| configure_antigravity(true, window, cx)).log_err();
                            }));
                    }
                    for provider in builtin_providers {
                        let settings_window = settings_window.clone();
                        let provider_id = provider.id();
                        let mut entry = ContextMenuEntry::new(provider.name().0);
                        if let IconOrSvg::Icon(icon) = provider.icon() {
                            entry = entry.icon(icon);
                        }
                        menu = menu.item(entry.handler(move |window, cx| {
                            settings_window
                                .update(cx, |this, cx| {
                                    open_provider_configuration(
                                        this,
                                        provider_id.clone(),
                                        true,
                                        window,
                                        cx,
                                    );
                                })
                                .log_err();
                        }));
                    }
                    menu
                },
            ))
        })
}

/// One bordered group per provider: a header with connection-level actions,
/// followed by one row per model.
fn render_provider_group(
    settings_window: &SettingsWindow,
    provider: &Arc<dyn LanguageModelProvider>,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let provider_id = provider.id();
    let quota = provider.quota(cx);
    if let Some(quota) = &quota {
        window.use_keyed_state(("provider-quota", quota.entity_id()), cx, |window, cx| {
            let subscription = cx.observe(quota, |_, _, cx| cx.notify());
            let quota = quota.clone();
            cx.defer_in(window, move |_, _, cx| {
                quota.update(cx, |quota, cx| quota.refresh(QuotaRefresh::Visible, cx));
            });
            subscription
        });
    }
    let suffix = provider_id.0.to_string();
    let existing = existing_compatible_provider(&provider_id, cx);
    let is_compatible = existing.is_some();
    let models = provider.provided_models(cx);
    let has_models = !models.is_empty();
    let model_refresh = match provider.settings_view(cx) {
        Some(ProviderSettingsView::SubPage(settings)) => settings.model_refresh,
        _ => None,
    };
    let refresh_error = model_refresh
        .as_ref()
        .and_then(|refresh| refresh.error.clone())
        .or_else(|| language_models::model_pricing::load_error(&models, cx));

    let icon = match provider.icon() {
        IconOrSvg::Svg(path) => Icon::from_external_svg(path),
        IconOrSvg::Icon(name) => Icon::new(name),
    }
    .size(IconSize::Small)
    .color(Color::Muted);
    let kind_label: SharedString = match &existing {
        Some(existing) => format!("{} 兼容", existing.kind().label()).into(),
        None => "内置".into(),
    };
    let api_url = existing
        .as_ref()
        .map(|existing| SharedString::from(existing.api_url().to_string()));
    let (status_color, status_tooltip) = if provider.is_authenticated(cx) {
        (Color::Success, "已连接")
    } else {
        (Color::Warning, "未认证")
    };

    let header = h_flex()
        .w_full()
        .min_w_0()
        .px_3()
        .py_2()
        .gap_2()
        .justify_between()
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .gap_1p5()
                .child(icon)
                .child(Label::new(provider.name().0).flex_shrink_0())
                .child(
                    Label::new(kind_label)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .flex_shrink_0(),
                )
                .when_some(api_url, |this, api_url| {
                    this.child(
                        div().min_w_0().child(
                            Label::new(api_url)
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                    )
                })
                .child(
                    div()
                        .id(ElementId::Name(format!("provider-status-{suffix}").into()))
                        .flex_none()
                        .tooltip(Tooltip::text(status_tooltip))
                        .child(Indicator::dot().color(status_color)),
                ),
        )
        .child(
            h_flex()
                .flex_none()
                .gap_0p5()
                .when_some(quota, |this, quota| {
                    let source = QuotaSource::ChatGpt(quota.clone());
                    this.children(source.settings_menu(true, cx, move |cx| {
                        quota.update(cx, |quota, cx| quota.refresh(QuotaRefresh::Manual, cx));
                    }))
                })
                .when_some(model_refresh, |this, model_refresh| {
                    let label = if model_refresh.is_refreshing {
                        "正在刷新…"
                    } else {
                        "刷新模型"
                    };
                    this.child(
                        Button::new(format!("refresh-provider-models-{suffix}"), label)
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::Small)
                            .tab_index(0isize)
                            .disabled(model_refresh.is_refreshing)
                            .on_click(move |_, _, cx| (model_refresh.refresh)(cx)),
                    )
                })
                .child(
                    IconButton::new(format!("test-provider-{suffix}"), IconName::PlayOutlined)
                        .icon_size(IconSize::Small)
                        .icon_color(Color::Muted)
                        .tab_index(0isize)
                        .tooltip(Tooltip::text("测试全部模型"))
                        .disabled(!has_models)
                        .on_click({
                            let provider = provider.clone();
                            cx.listener(move |this, _, _window, cx| {
                                run_provider_speed_tests(this, &provider, cx);
                            })
                        }),
                )
                .child(
                    IconButton::new(format!("configure-provider-{suffix}"), IconName::Settings)
                        .icon_size(IconSize::Small)
                        .icon_color(Color::Muted)
                        .tab_index(0isize)
                        .tooltip(Tooltip::text("连接设置"))
                        .on_click({
                            let provider_id = provider_id.clone();
                            cx.listener(move |this, _, window, cx| {
                                open_provider_configuration(
                                    this,
                                    provider_id.clone(),
                                    false,
                                    window,
                                    cx,
                                );
                            })
                        }),
                )
                .child(render_provider_menu(provider, is_compatible, &suffix, cx)),
        );

    let mut group = provider_group_card(header, cx).when_some(refresh_error, |this, error| {
        this.child(
            div()
                .id(ElementId::Name(format!("provider-refresh-error-{suffix}").into()))
                .min_w_0()
                .px_3()
                .py_2()
                .tooltip(Tooltip::text(error.clone()))
                .child(Label::new(error).size(LabelSize::Small).color(Color::Error).truncate()),
        )
    });
    if !has_models {
        group = group.child(
            div().px_3().py_2().child(
                Label::new("暂无可用模型，点击“连接设置”检查连接配置")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            ),
        );
    }
    for model in models {
        group = group.child(render_model_row(
            settings_window,
            provider,
            model,
            is_compatible,
            cx,
        ));
    }
    if is_compatible {
        group = group.child(
            div().px_2().pb_2().child(
                Button::new(format!("add-model-{suffix}"), "添加模型")
                    .style(ButtonStyle::Subtle)
                    .label_size(LabelSize::Small)
                    .tab_index(0isize)
                    .start_icon(
                        Icon::new(IconName::Plus)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(existing) = existing_compatible_provider(&provider_id, cx) {
                            open_compatible_provider_form(
                                this,
                                provider_id.clone(),
                                existing,
                                ModelFocus::New,
                                window,
                                cx,
                            );
                        }
                    })),
            ),
        );
    }
    group.into_any_element()
}

fn render_model_test_controls(
    settings_window: &SettingsWindow,
    target: SpeedTestTarget,
    cx: &Context<SettingsWindow>,
) -> (Div, IconButton) {
    let key = target.key();
    let (provider_id, model_id) = &key;
    let suffix = format!("{}-{}", provider_id.0, model_id.0);
    let state = settings_window.model_speed_tests.get(&key);
    let testing = matches!(state, Some(ModelSpeedTest::Testing { .. }));
    let status = match state {
        None => Label::new("未测试")
            .size(LabelSize::Small)
            .color(Color::Muted)
            .into_any_element(),
        Some(ModelSpeedTest::Testing { .. }) => Label::new("测试中…")
            .size(LabelSize::Small)
            .color(Color::Accent)
            .into_any_element(),
        Some(ModelSpeedTest::Done(result)) => render_speed_result(result),
        Some(ModelSpeedTest::Failed(error)) => div()
            .id(ElementId::Name(format!("model-test-error-{suffix}").into()))
            .min_w_0()
            .tooltip(Tooltip::text(error.clone()))
            .child(
                Label::new(format!("错误：{error}"))
                    .size(LabelSize::Small)
                    .color(Color::Error)
                    .truncate(),
            )
            .into_any_element(),
    };

    let (test_icon, test_tooltip) = if testing {
        (IconName::Stop, "取消测试")
    } else {
        (IconName::PlayOutlined, "测试速度")
    };
    let button = IconButton::new(format!("test-model-{suffix}"), test_icon)
        .icon_size(IconSize::Small)
        .icon_color(Color::Muted)
        .tab_index(0isize)
        .tooltip(Tooltip::text(test_tooltip))
        .on_click(cx.listener(move |this, _, _, cx| {
            if testing {
                // 丢弃 Testing 状态即取消正在进行的请求任务。
                this.model_speed_tests.remove(&key);
                cx.notify();
            } else {
                run_model_speed_test(this, target.clone(), cx);
            }
        }));
    let status = div().min_w_0().max_w(rems(20.)).overflow_hidden().child(status);
    (status, button)
}

fn render_model_row(
    settings_window: &SettingsWindow,
    provider: &Arc<dyn LanguageModelProvider>,
    model: LanguageModel,
    is_compatible: bool,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let provider_id = provider.id();
    let model_id = model.id.clone();
    let suffix = format!("{}-{}", provider_id.0, model_id.0);
    let model = Arc::new(model);
    let (status, test_button) = render_model_test_controls(
        settings_window,
        SpeedTestTarget::Provider(model.clone()),
        cx,
    );
    let actions = h_flex()
        .flex_none()
        .gap_0p5()
        .when(
            !is_compatible
                && (provider_id == CHATGPT_PROVIDER_ID || provider_id == OPEN_AI_PROVIDER_ID),
            |this| this.child(render_model_picker_visibility_switch(&model, &suffix, cx)),
        )
        .child(test_button)
        .when(is_compatible, |this| {
            this.child(
                IconButton::new(format!("edit-model-{suffix}"), IconName::Pencil)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Muted)
                    .tab_index(0isize)
                    .tooltip(Tooltip::text("编辑模型"))
                    .on_click({
                        let provider_id = provider_id.clone();
                        let model_id = model_id.clone();
                        cx.listener(move |this, _, window, cx| {
                            if let Some(existing) = existing_compatible_provider(&provider_id, cx)
                            {
                                open_compatible_provider_form(
                                    this,
                                    provider_id.clone(),
                                    existing,
                                    ModelFocus::Existing(model_id.clone()),
                                    window,
                                    cx,
                                );
                            }
                        })
                    }),
            )
            .child(
                IconButton::new(format!("delete-model-{suffix}"), IconName::Trash)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Muted)
                    .tab_index(0isize)
                    .tooltip(Tooltip::text("删除模型"))
                    .on_click({
                        let provider = provider.clone();
                        let model_id = model_id.clone();
                        cx.listener(move |_this, _, window, cx| {
                            confirm_delete(provider.clone(), Some(model_id.clone()), window, cx);
                        })
                    }),
            )
        });

    model_row_with_name(
        model.name.0.clone(),
        model_id.0.clone(),
        model.model_cost_info().map(|cost| cost.to_shared_string()),
    )
        .child(
            div().flex_none().child(
                Label::new(format!(
                    "上下文 {}",
                    format_context_window(model.max_token_count)
                ))
                .size(LabelSize::Small)
                .color(Color::Muted)
                .single_line(),
            ),
        )
        .child(status)
        .child(actions)
        .into_any_element()
}

fn model_row_with_name(name: SharedString, id: SharedString, cost: Option<SharedString>) -> Div {
    let show_id = name != id;
    h_flex()
        .w_full()
        .min_w_0()
        .px_3()
        .py_1p5()
        .gap_3()
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .gap_1p5()
                .child(Label::new(name).truncate())
                .when(show_id, |this| {
                    this.child(
                        Label::new(id)
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    )
                })
                .when_some(cost, |this, cost| {
                    let tooltip = if cost.ends_with('×') {
                        format!("成本倍率: {}", cost)
                    } else {
                        format!("每百万 Token 成本: {}", cost)
                    };
                    this.child(
                        div()
                            .flex_none()
                            .relative()
                            .top(px(1.))
                            .child(
                                Chip::new(cost)
                                    .label_size(LabelSize::Small)
                                    .tooltip(Tooltip::text(tooltip)),
                            ),
                    )
                }),
        )
}

fn render_model_picker_visibility_switch(model: &LanguageModel, suffix: &str, cx: &App) -> Switch {
    let model_id = format!("{}/{}", model.provider_id.0, model.id.0);
    render_model_visibility_switch(model_id, &model.name.0, model.provider_id != CHATGPT_PROVIDER_ID, suffix, cx)
}

fn render_model_visibility_switch(model_id: String, name: &str, show_label: bool, suffix: &str, cx: &App) -> Switch {
    let visible = !AgentSettings::get_global(cx)
        .model_picker_hidden_models
        .contains(&model_id);
    Switch::new(format!("model-picker-visibility-{suffix}"), visible.into())
        .when(show_label, |switch| {
            switch.label("在选择器中显示").label_color(Color::Muted)
        })
        .aria_label(format!("在模型选择器中显示 {name}"))
        .tab_index(0isize)
        .on_click(move |state, window, cx| {
            let visible = *state == ToggleState::Selected;
            let model_id = model_id.clone();
            let fs = <dyn fs::Fs>::global(cx);
            let write = settings::update_settings_file_with_completion(fs, cx, move |settings, _| {
                let hidden_models = settings
                    .agent
                    .get_or_insert_default()
                    .model_picker_hidden_models
                    .get_or_insert_default();
                if visible {
                    hidden_models.retain(|id| id != &model_id);
                } else if !hidden_models.contains(&model_id) {
                    hidden_models.push(model_id);
                }
            });
            window
                .spawn(cx, async move |cx| {
                    if let Err(error) = write.await.unwrap_or_else(|error| Err(error.into())) {
                        cx.prompt(
                            PromptLevel::Warning,
                            "无法保存模型显示设置",
                            Some(&error.to_string()),
                            &["确定"],
                        )
                        .await?;
                    }
                    anyhow::Ok(())
                })
                .detach_and_log_err(cx);
        })
}

fn render_provider_menu(
    provider: &Arc<dyn LanguageModelProvider>,
    is_compatible: bool,
    suffix: &str,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let settings_window = cx.weak_entity();
    let provider = provider.clone();
    PopoverMenu::new(format!("provider-menu-{suffix}"))
        .trigger(
            IconButton::new(format!("provider-menu-trigger-{suffix}"), IconName::Ellipsis)
                .icon_size(IconSize::Small)
                .icon_color(Color::Muted)
                .tab_index(0isize)
                .tooltip(Tooltip::text("更多操作")),
        )
        .anchor(gpui::Anchor::TopRight)
        .attach(gpui::Anchor::BottomRight)
        .menu(move |window, cx| {
            let settings_window = settings_window.clone();
            let provider = provider.clone();
            Some(ContextMenu::build(window, cx, move |mut menu, _window, cx| {
                if is_compatible {
                    let settings_window = settings_window.clone();
                    let provider_id = provider.id();
                    menu = menu
                        .item(ContextMenuEntry::new("复制提供商").icon(IconName::Copy).handler(
                            move |window, cx| {
                                settings_window
                                    .update(cx, |this, cx| {
                                        open_duplicate_provider_form(
                                            this,
                                            provider_id.clone(),
                                            None,
                                            window,
                                            cx,
                                        );
                                    })
                                    .log_err();
                            },
                        ))
                        .separator();
                }
                let delete_label = if is_compatible {
                    "删除提供商"
                } else {
                    "移除提供商"
                };
                let uses_env_key = matches!(
                    provider.settings_view(cx),
                    Some(ProviderSettingsView::ApiKey(config)) if config.is_from_env_var
                );
                menu.item(
                    ContextMenuEntry::new(delete_label)
                        .disabled(uses_env_key)
                        .icon(IconName::Trash)
                        .icon_color(Color::Error)
                        .handler(move |window, cx| {
                            settings_window
                                .update(cx, |_this, cx| {
                                    confirm_delete(provider.clone(), None, window, cx);
                                })
                                .log_err();
                        }),
                )
            }))
        })
}

fn run_provider_speed_tests(
    settings_window: &mut SettingsWindow,
    provider: &Arc<dyn LanguageModelProvider>,
    cx: &mut Context<SettingsWindow>,
) {
    for model in provider.provided_models(cx) {
        run_model_speed_test(settings_window, SpeedTestTarget::Provider(Arc::new(model)), cx);
    }
}

fn format_context_window(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        let millions = format!("{:.1}", tokens as f64 / 1_000_000.0);
        format!("{}M", millions.trim_end_matches(".0"))
    } else if tokens >= 1_000 {
        format!("{}K", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}

/// Asks for confirmation, then deletes a compatible provider's model (or the
/// whole provider when it's the last model) or removes a built-in provider.
fn confirm_delete(
    provider: Arc<dyn LanguageModelProvider>,
    model_id: Option<LanguageModelId>,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) {
    let provider_name = provider.name().0;
    let existing = existing_compatible_provider(&provider.id(), cx);
    let (message, detail) = match (&existing, &model_id) {
        (Some(existing), Some(model_id)) if existing.model_count() > 1 => (
            format!("删除模型 {}？", model_id.0),
            format!("该模型将从提供商 {provider_name} 中移除。"),
        ),
        (Some(_), _) => (
            format!("删除提供商 {provider_name}？"),
            "这是该提供商的最后一个模型，提供商及其配置将一并删除。".to_string(),
        ),
        (None, _) => (
            format!("移除 {provider_name}？"),
            format!(
                "{provider_name} 及其全部模型将从列表中移除（登录类提供商会同时退出登录），之后可通过“添加提供商”重新添加。"
            ),
        ),
    };
    let answer = window.prompt(
        PromptLevel::Warning,
        &message,
        Some(&detail),
        &["删除", "取消"],
        cx,
    );
    cx.spawn_in(window, async move |this, cx| {
        if answer.await != Ok(0) {
            return anyhow::Ok(());
        }
        this.update(cx, |this, cx| match existing {
            Some(existing) => delete_compatible_model(this, provider, existing, model_id, cx),
            None => remove_builtin_provider(this, provider, cx),
        })
    })
    .detach_and_log_err(cx);
}

fn delete_compatible_model(
    settings_window: &mut SettingsWindow,
    provider: Arc<dyn LanguageModelProvider>,
    existing: ExistingProvider,
    model_id: Option<LanguageModelId>,
    cx: &mut Context<SettingsWindow>,
) {
    let provider_id = provider.id();
    let removes_provider = model_id.is_none() || existing.model_count() <= 1;
    let kind = existing.kind();
    // Anthropic-compatible providers still share URL-only credentials.
    if removes_provider
        && existing.api_key().is_none()
        && (kind != CompatibleProviderKind::Anthropic
            || !api_url_shared(&provider_id, existing.api_url(), cx))
    {
        provider.set_api_key(None, cx).detach_and_log_err(cx);
    }

    let id = provider_id.0.to_string();
    let removed_model = model_id.clone();
    let fs = <dyn fs::Fs>::global(cx);
    settings::update_settings_file(fs, cx, move |settings, _| {
        let language_models = settings.language_models.get_or_insert_default();
        match kind {
            CompatibleProviderKind::OpenAi => {
                if let Some(providers) = language_models.openai_compatible.as_mut() {
                    if removes_provider {
                        providers.remove(id.as_str());
                    } else if let Some(provider) = providers.get_mut(id.as_str())
                        && let Some(model_id) = &removed_model
                    {
                        provider
                            .available_models
                            .retain(|model| model.name != model_id.0.as_ref());
                    }
                }
            }
            CompatibleProviderKind::Gemini => {
                if let Some(providers) = language_models.gemini_compatible.as_mut() {
                    if removes_provider {
                        providers.remove(id.as_str());
                    } else if let Some(provider) = providers.get_mut(id.as_str())
                        && let Some(model_id) = &removed_model
                    {
                        provider.available_models.retain(|model| {
                            gemini_compatible::model_id(&model.name) != model_id.0.as_ref()
                        });
                    }
                }
            }
            CompatibleProviderKind::Anthropic => {
                if let Some(providers) = language_models.anthropic_compatible.as_mut() {
                    if removes_provider {
                        providers.remove(id.as_str());
                    } else if let Some(provider) = providers.get_mut(id.as_str())
                        && let Some(model_id) = &removed_model
                    {
                        provider
                            .available_models
                            .retain(|model| model.name != model_id.0.as_ref());
                    }
                }
            }
        }
    });

    settings_window.model_speed_tests.retain(|(id, model), _| {
        id != &provider_id || !(removes_provider || model_id.as_ref() == Some(model))
    });
    if removes_provider {
        settings_window
            .provider_configuration_views
            .remove(&provider_id);
    }
    cx.notify();
}

fn remove_builtin_provider(
    settings_window: &mut SettingsWindow,
    provider: Arc<dyn LanguageModelProvider>,
    cx: &mut Context<SettingsWindow>,
) {
    let provider_id = provider.id();
    provider.remove(cx).detach_and_log_err(cx);
    settings_window
        .model_speed_tests
        .retain(|(id, _), _| id != &provider_id);
    settings_window
        .provider_configuration_views
        .remove(&provider_id);
    cx.notify();
}

/// Whether another compatible provider uses `api_url`.
fn api_url_shared(provider_id: &LanguageModelProviderId, api_url: &str, cx: &App) -> bool {
    let Some(settings) = SettingsStore::global(cx)
        .merged_settings()
        .language_models
        .as_ref()
    else {
        return false;
    };
    let other = |id: &Arc<str>| id.as_ref() != provider_id.0.as_ref();
    settings
        .openai_compatible
        .iter()
        .flatten()
        .any(|(id, provider)| other(id) && provider.api_url == api_url)
        || settings
            .anthropic_compatible
            .iter()
            .flatten()
            .any(|(id, provider)| other(id) && provider.api_url == api_url)
}

const MODEL_TEST_TIMEOUT: Duration = Duration::from_secs(45);
const MODEL_TEST_PROMPT: &str = "Output the numbers 1 through 120 separated by a single space. No commas, no newlines, no explanation.";

#[derive(Clone)]
enum SpeedTestTarget {
    Provider(Arc<LanguageModel>),
    Antigravity(LanguageModelId),
}

impl SpeedTestTarget {
    fn key(&self) -> (LanguageModelProviderId, LanguageModelId) {
        match self {
            Self::Provider(model) => (model.provider_id.clone(), model.id.clone()),
            Self::Antigravity(id) => (LanguageModelProviderId(ANTIGRAVITY_ID.into()), id.clone()),
        }
    }
}

pub(crate) enum ModelSpeedTest {
    Testing { _task: Task<()> },
    Done(SpeedResult),
    Failed(SharedString),
}

pub(crate) struct SpeedResult {
    first_token: Duration,
    total: Duration,
    tokens_per_second: f64,
    estimated: bool,
}

fn render_speed_metric(label: &'static str, value: String) -> impl IntoElement {
    h_flex()
        .flex_none()
        .child(
            Label::new(format!("{label}{value}"))
                .size(LabelSize::Small)
                .color(Color::Success)
                .single_line(),
        )
}

fn render_speed_result(result: &SpeedResult) -> AnyElement {
    h_flex()
        .min_w_0()
        .overflow_hidden()
        .gap_2()
        .child(render_speed_metric(
            "速度：",
            format!("{:.1} tokens/s", result.tokens_per_second),
        ))
        .child(render_speed_metric(
            "首字：",
            format!("{:.1}秒", result.first_token.as_secs_f64()),
        ))
        .child(render_speed_metric(
            "总耗时：",
            format!("{:.1}秒", result.total.as_secs_f64()),
        ))
        .when(result.estimated, |this| {
            this.child(
                Label::new("（估算）")
                    .size(LabelSize::Small)
                    .color(Color::Success)
                    .single_line(),
            )
        })
        .into_any_element()
}

fn estimate_output_tokens(output: &str) -> u64 {
    let words = output.split_whitespace().count() as u64;
    if words > 0 {
        words
    } else {
        (output.chars().count() as u64).div_ceil(4)
    }
}

fn run_model_speed_test(
    settings_window: &mut SettingsWindow,
    target: SpeedTestTarget,
    cx: &mut Context<SettingsWindow>,
) {
    let key = target.key();
    if matches!(settings_window.model_speed_tests.get(&key), Some(ModelSpeedTest::Testing { .. })) {
        return;
    }

    let task = cx.spawn({
        let key = key.clone();
        async move |this, cx| {
            let result = measure_model_speed(target, &this, cx).await;
            this.update(cx, |this, cx| {
                let state = match result {
                    Ok(result) => ModelSpeedTest::Done(result),
                    Err(error) => ModelSpeedTest::Failed(error.to_string().into()),
                };
                this.model_speed_tests.insert(key, state);
                cx.notify();
            })
            .ok();
        }
    });
    settings_window
        .model_speed_tests
        .insert(key, ModelSpeedTest::Testing { _task: task });
    cx.notify();
}

async fn measure_model_speed(
    target: SpeedTestTarget,
    settings_window: &gpui::WeakEntity<SettingsWindow>,
    cx: &AsyncApp,
) -> anyhow::Result<SpeedResult> {
    let started = Instant::now();
    let measure = async {
        let model = match target {
            SpeedTestTarget::Antigravity(model) => {
                let project = settings_window.read_with(cx, |settings, cx| {
                    settings.active_project(cx).filter(|project| project.read(cx).is_local())
                })?.context("请先打开一个本地项目后再测试 Antigravity 模型")?;
                let connection = cx.update(|cx| {
                    AntigravityModelCatalog::global(cx).update(cx, |catalog, cx| {
                        catalog.connect(project.clone(), cx)
                    })
                }).await?.downcast::<agent_servers::AcpConnection>()
                    .context("无法连接 Antigravity ACP")?;
                return connection.probe_antigravity_model(project, &model.0, MODEL_TEST_PROMPT, cx).await;
            }
            SpeedTestTarget::Provider(model) => model,
        };
        let provider = cx.update(|cx| LanguageModelRegistry::read_global(cx).provider_for_model(&model))?;
        let request = LanguageModelRequest {
            messages: vec![LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MODEL_TEST_PROMPT.into()],
                cache: false,
                reasoning_details: None,
            }],
            thinking_allowed: true,
            ..Default::default()
        };
        let mut stream = provider.stream_completion(&model, request, cx).await?;
        let mut first_token = None;
        let mut output = String::new();
        let mut output_tokens = 0;
        let mut stopped = false;
        while let Some(event) = stream.next().await {
            match event? {
                LanguageModelCompletionEvent::Text(text) => {
                    first_token.get_or_insert_with(Instant::now);
                    output.push_str(&text);
                }
                LanguageModelCompletionEvent::Thinking { .. }
                | LanguageModelCompletionEvent::ToolUse(_) => {
                    first_token.get_or_insert_with(Instant::now);
                }
                LanguageModelCompletionEvent::UsageUpdate(usage) => {
                    output_tokens = output_tokens.max(usage.output_tokens);
                }
                LanguageModelCompletionEvent::Stop(_) => stopped = true,
                _ => {}
            }
        }
        anyhow::ensure!(stopped, "流在收到结束事件前已中断");
        let first_token = first_token.ok_or_else(|| anyhow::anyhow!("未收到有效响应"))?;
        anyhow::Ok((first_token, output_tokens, output))
    }
    .fuse();
    let timeout = cx.background_executor().timer(MODEL_TEST_TIMEOUT).fuse();
    futures::pin_mut!(measure, timeout);

    let (first_token, output_tokens, output) = futures::select_biased! {
        result = measure => result?,
        _ = timeout => anyhow::bail!("测试超时（{} 秒）", MODEL_TEST_TIMEOUT.as_secs()),
    };
    let total = started.elapsed();
    let estimated = output_tokens == 0;
    let output_tokens = if estimated {
        estimate_output_tokens(output.trim())
    } else {
        output_tokens
    };
    Ok(SpeedResult {
        first_token: first_token.duration_since(started),
        total,
        tokens_per_second: output_tokens as f64 / total.as_secs_f64(),
        estimated,
    })
}

fn existing_compatible_provider(
    provider_id: &LanguageModelProviderId,
    cx: &App,
) -> Option<ExistingProvider> {
    let settings = SettingsStore::global(cx)
        .merged_settings()
        .language_models
        .as_ref()?;
    settings
        .openai_compatible
        .as_ref()
        .and_then(|providers| providers.get(provider_id.0.as_ref()))
        .cloned()
        .map(ExistingProvider::OpenAi)
        .or_else(|| {
            settings
                .anthropic_compatible
                .as_ref()
                .and_then(|providers| providers.get(provider_id.0.as_ref()))
                .cloned()
                .map(ExistingProvider::Anthropic)
        })
        .or_else(|| {
            settings
                .gemini_compatible
                .as_ref()
                .and_then(|providers| providers.get(provider_id.0.as_ref()))
                .cloned()
                .map(ExistingProvider::Gemini)
        })
}

/// Loads `provider_id`'s stored API key into the open form's key editor.
fn load_existing_api_key(
    settings_window: &mut SettingsWindow,
    kind: CompatibleProviderKind,
    provider_id: LanguageModelProviderId,
    api_url: String,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) {
    let task = cx.spawn_in(window, async move |this, cx| {
        let result = existing_api_key(kind, &provider_id, &api_url, cx).await;
        cx.update(|window, cx| {
            this.update(cx, |this, cx| {
                if let Some(form) = this.llm_provider_form.as_mut()
                    && form.key_source.as_ref() == Some(&provider_id)
                {
                    form.key_load_task = None;
                    match result {
                        Ok(Some(key)) if form.api_key.read(cx).text(cx).is_empty() => {
                            // A duplicate is a new provider: its key is not an
                            // existing one that saving could reset.
                            form.had_api_key = form.original_id.is_some();
                            form.api_key.update(cx, |editor, cx| {
                                editor.set_text(key.as_str(), window, cx)
                            });
                        }
                        Err(error) => form.error = Some(error.to_string().into()),
                        _ => {}
                    }
                    cx.notify();
                }
            })
        })
        .ok();
    });
    if let Some(form) = settings_window.llm_provider_form.as_mut() {
        form.key_load_task = Some(task);
    }
}

fn open_duplicate_provider_form(
    settings_window: &mut SettingsWindow,
    provider_id: LanguageModelProviderId,
    model_id: Option<LanguageModelId>,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) {
    let Some(existing) = existing_compatible_provider(&provider_id, cx) else {
        return;
    };
    let kind = existing.kind();
    let load_key = existing.api_key().is_none();
    let api_url = existing.api_url().to_string();
    settings_window.llm_provider_form = Some(LlmProviderForm::duplicate(
        provider_id.clone(),
        existing,
        model_id.as_ref(),
        window,
        cx,
    ));
    if load_key {
        load_existing_api_key(settings_window, kind, provider_id, api_url, window, cx);
    }
    settings_window.push_dynamic_sub_page(
        format!("复制 {}-兼容提供商", kind.label()),
        "模型配置",
        Some("llm_providers"),
        true,
        render_llm_provider_form_page,
        window,
        cx,
    );
}

enum ModelFocus {
    None,
    Existing(LanguageModelId),
    New,
}

/// Opens the form of an existing compatible provider. With a `focus`, the form
/// shows only that model and collapses the connection into a summary.
fn open_compatible_provider_form(
    settings_window: &mut SettingsWindow,
    provider_id: LanguageModelProviderId,
    existing: ExistingProvider,
    focus: ModelFocus,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) {
    let kind = existing.kind();
    let load_key = existing.api_key().is_none();
    let api_url = existing.api_url().to_string();
    let mut form = LlmProviderForm::edit(provider_id.clone(), existing, window, cx);
    let title = match focus {
        ModelFocus::None => format!("编辑 {}-兼容提供商", kind.label()),
        ModelFocus::Existing(model_id) => {
            form.focused_model = form
                .models
                .iter()
                .position(|model| model.name.read(cx).text(cx) == model_id.0.as_ref());
            format!("编辑模型 {}", model_id.0)
        }
        ModelFocus::New => {
            form.models.push(ModelInput::new(window, cx));
            form.focused_model = Some(form.models.len() - 1);
            format!("添加模型到 {}", provider_id.0)
        }
    };
    settings_window.llm_provider_form = Some(form);
    if load_key {
        load_existing_api_key(settings_window, kind, provider_id, api_url, window, cx);
    }
    settings_window.push_dynamic_sub_page(
        title,
        "模型配置",
        Some("llm_providers"),
        true,
        render_llm_provider_form_page,
        window,
        cx,
    );
}

/// Opens a provider's configuration. `adding` marks a built-in provider opened
/// from the "添加提供商" menu, whose page returns to the list once it's ready.
fn open_provider_configuration(
    settings_window: &mut SettingsWindow,
    provider_id: LanguageModelProviderId,
    adding: bool,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) {
    settings_window.adding_provider = adding.then(|| provider_id.clone());
    if let Some(existing) = existing_compatible_provider(&provider_id, cx) {
        open_compatible_provider_form(
            settings_window,
            provider_id,
            existing,
            ModelFocus::None,
            window,
            cx,
        );
        return;
    }

    let title = LanguageModelRegistry::read_global(cx)
        .provider(&provider_id)
        .map(|provider| provider.name().0)
        .unwrap_or_else(|| provider_id.0.clone());

    settings_window.configuring_provider = Some(provider_id);

    settings_window.push_dynamic_sub_page(
        title,
        "模型配置",
        Some("llm_providers"),
        true,
        render_provider_config_sub_page,
        window,
        cx,
    );
}

fn render_provider_config_sub_page(
    settings_window: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let Some(provider_id) = settings_window.configuring_provider.clone() else {
        return div().into_any_element();
    };
    let Some(provider) = LanguageModelRegistry::read_global(cx).provider(&provider_id) else {
        return div().into_any_element();
    };

    if settings_window.adding_provider.as_ref() == Some(&provider_id)
        && provider.is_added(cx)
        && provider.is_authenticated(cx)
    {
        cx.defer_in(window, |this, window, cx| {
            if this.adding_provider.take().is_some() {
                this.pop_sub_page(window, cx);
            }
        });
    }

    let view = match provider.settings_view(cx) {
        Some(ProviderSettingsView::ApiKey(mut config)) => {
            let additional_settings = config.additional_settings.take();
            let key_settings = render_api_key_settings(provider, config, window, cx);
            if let Some(create_view) = additional_settings {
                v_flex()
                    .gap_3()
                    .child(key_settings)
                    .child(get_or_create_configuration_view(
                        settings_window,
                        &provider_id,
                        create_view,
                        window,
                        cx,
                    ))
                    .into_any_element()
            } else {
                key_settings
            }
        }
        Some(ProviderSettingsView::Inline(settings)) => get_or_create_configuration_view(
            settings_window,
            &provider_id,
            settings.create_view,
            window,
            cx,
        )
        .into_any_element(),
        Some(ProviderSettingsView::SubPage(settings)) => get_or_create_configuration_view(
            settings_window,
            &provider_id,
            settings.create_view,
            window,
            cx,
        )
        .into_any_element(),
        None => return div().into_any_element(),
    };

    v_flex()
        .id("provider-config-sub-page")
        .size_full()
        .pt_2p5()
        .px_8()
        .pb_16()
        .track_scroll(scroll_handle)
        .overflow_y_scroll()
        .child(view)
        .into_any_element()
}

fn render_api_key_settings(
    provider: Arc<dyn LanguageModelProvider>,
    config: ApiKeyConfiguration,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let provider_id = provider.id();
    if config.has_key {
        let status = if config.is_from_env_var {
            format!("API 密钥来自 {} 环境变量", config.env_var_name)
        } else {
            "已配置 API 密钥".into()
        };
        return ConfiguredApiCard::new(format!("reset-api-key-{}", provider_id.0), status)
            .button_tab_index(0)
            .disabled(config.is_from_env_var)
            .on_click(move |_, window, cx| {
                update_provider_api_key(&provider, None, window, cx);
            })
            .into_any_element();
    }

    let input = window.use_keyed_state(format!("api-key-{}", provider_id.0), cx, |window, cx| {
        InputField::new(window, cx, "输入 API 密钥")
            .masked(true)
            .tab_index(0)
    });
    let save_key = {
        let input = input.clone();
        move |window: &mut Window, cx: &mut App| {
            let key = input.read(cx).text(cx);
            let key = key.trim();
            if !key.is_empty() {
                update_provider_api_key(&provider, Some(key.to_owned()), window, cx);
            }
        }
    };

    v_flex()
        .gap_3()
        .on_action::<menu::Confirm>({
            let save_key = save_key.clone();
            move |_, window, cx| save_key(window, cx)
        })
        .child(
            ButtonLink::new("前往提供商控制台获取 API 密钥", config.api_key_url)
                .label_size(LabelSize::Small),
        )
        .child(
            Label::new(format!("也可以设置 {} 环境变量并重启 Weft。", config.env_var_name))
                .size(LabelSize::Small)
                .color(Color::Muted),
        )
        .child(input)
        .child(
            Button::new("save-provider-api-key", "保存密钥")
                .style(ButtonStyle::Outlined)
                .tab_index(0isize)
                .on_click(move |_, window, cx| save_key(window, cx)),
        )
        .into_any_element()
}

fn update_provider_api_key(
    provider: &Arc<dyn LanguageModelProvider>,
    key: Option<String>,
    window: &mut Window,
    cx: &mut App,
) {
    let task = provider.set_api_key(key, cx);
    window
        .spawn(cx, async move |cx| {
            if let Err(error) = task.await {
                cx.prompt(
                    PromptLevel::Warning,
                    "无法更新 API 密钥",
                    Some(&error.to_string()),
                    &["确定"],
                )
                .await?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
}

fn get_or_create_configuration_view(
    settings_window: &SettingsWindow,
    provider_id: &LanguageModelProviderId,
    create_view: CreateProviderSettingsView,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyView {
    if let Some(view) = settings_window
        .provider_configuration_views
        .get(provider_id)
    {
        return view.clone();
    }

    let view = create_view(window, cx);

    // Store the view for future renders by deferring a mutation
    let provider_id = provider_id.clone();
    let view_clone = view.clone();
    cx.defer_in(window, move |this, _window, _cx| {
        this.provider_configuration_views
            .insert(provider_id, view_clone);
    });

    view
}

#[derive(Clone)]
enum ExistingProvider {
    OpenAi(OpenAiCompatibleSettingsContent),
    Anthropic(AnthropicCompatibleSettingsContent),
    Gemini(GeminiCompatibleSettingsContent),
}

impl ExistingProvider {
    fn kind(&self) -> CompatibleProviderKind {
        match self {
            Self::OpenAi(_) => CompatibleProviderKind::OpenAi,
            Self::Anthropic(_) => CompatibleProviderKind::Anthropic,
            Self::Gemini(_) => CompatibleProviderKind::Gemini,
        }
    }

    fn api_url(&self) -> &str {
        match self {
            Self::OpenAi(settings) => &settings.api_url,
            Self::Anthropic(settings) => &settings.api_url,
            Self::Gemini(settings) => &settings.api_url,
        }
    }

    fn api_key(&self) -> Option<&str> {
        match self {
            Self::OpenAi(settings) => settings.api_key.as_deref(),
            Self::Anthropic(settings) => settings.api_key.as_deref(),
            Self::Gemini(settings) => settings.api_key.as_deref(),
        }
    }

    fn model_count(&self) -> usize {
        match self {
            Self::OpenAi(settings) => settings.available_models.len(),
            Self::Anthropic(settings) => settings.available_models.len(),
            Self::Gemini(settings) => settings.available_models.len(),
        }
    }
}

pub(crate) struct LlmProviderForm {
    kind: CompatibleProviderKind,
    original_id: Option<LanguageModelProviderId>,
    /// The provider whose stored API key is loaded into this form.
    key_source: Option<LanguageModelProviderId>,
    original_api_url: Option<String>,
    original_api_key: Option<String>,
    had_api_key: bool,
    provider_name: Entity<Editor>,
    api_url: Entity<Editor>,
    api_key: Entity<Editor>,
    api_key_visible: bool,
    custom_headers_enabled: bool,
    headers: Vec<HeaderInput>,
    models: Vec<ModelInput>,
    /// When set, only this model is shown and the connection is collapsed.
    focused_model: Option<usize>,
    fetched_models: Vec<FetchedModel>,
    fetch_task: Option<Task<()>>,
    key_load_task: Option<Task<()>>,
    error: Option<SharedString>,
}

impl LlmProviderForm {
    fn new(
        kind: CompatibleProviderKind,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> Self {
        Self {
            kind,
            original_id: None,
            key_source: None,
            original_api_url: None,
            original_api_key: None,
            had_api_key: false,
            provider_name: new_input(kind.label(), None, false, window, cx),
            api_url: new_input(kind.api_url_placeholder(), None, false, window, cx),
            api_key: new_input(
                "000000000000000000000000000000000000000000000000",
                None,
                true,
                window,
                cx,
            ),
            api_key_visible: false,
            custom_headers_enabled: false,
            headers: Vec::new(),
            models: vec![ModelInput::new(window, cx)],
            focused_model: None,
            fetched_models: Vec::new(),
            fetch_task: None,
            key_load_task: None,
            error: None,
        }
    }

    fn edit(
        id: LanguageModelProviderId,
        existing: ExistingProvider,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> Self {
        let mut form = Self::new(existing.kind(), window, cx);
        form.provider_name.update(cx, |editor, cx| {
            editor.set_text(id.0.as_ref(), window, cx)
        });
        form.api_url.update(cx, |editor, cx| {
            editor.set_text(existing.api_url(), window, cx)
        });
        form.original_api_url = Some(existing.api_url().to_string());
        form.original_api_key = existing.api_key().map(str::to_string);
        if let Some(key) = existing.api_key() {
            form.had_api_key = !key.is_empty();
            form.api_key.update(cx, |editor, cx| editor.set_text(key, window, cx));
        }
        form.key_source = Some(id.clone());
        form.original_id = Some(id);
        let (headers, models) = match existing {
            ExistingProvider::OpenAi(settings) => (
                settings.custom_headers,
                settings
                    .available_models
                    .into_iter()
                    .map(OriginalModel::OpenAi)
                    .collect::<Vec<_>>(),
            ),
            ExistingProvider::Gemini(settings) => (
                settings.custom_headers,
                settings
                    .available_models
                    .into_iter()
                    .map(OriginalModel::Gemini)
                    .collect::<Vec<_>>(),
            ),
            ExistingProvider::Anthropic(settings) => (
                settings.custom_headers,
                settings.available_models.into_iter().map(OriginalModel::Anthropic).collect::<Vec<_>>(),
            ),
        };
        form.custom_headers_enabled = headers.is_some();
        form.headers = headers
            .unwrap_or_default()
            .into_iter()
            .map(|(name, value)| HeaderInput {
                name: new_input("Header 名称", Some(&name), false, window, cx),
                value: new_input("Header 值", Some(&value), false, window, cx),
            })
            .collect();
        form.models = models
            .into_iter()
            .map(|model| ModelInput::from_existing(model, window, cx))
            .collect();
        form
    }

    /// A new provider prefilled from `source_id`, keeping only `model_id` when given.
    fn duplicate(
        source_id: LanguageModelProviderId,
        existing: ExistingProvider,
        model_id: Option<&LanguageModelId>,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> Self {
        let name = format!("{}-副本", source_id.0);
        let mut form = Self::edit(source_id, existing, window, cx);
        form.provider_name
            .update(cx, |editor, cx| editor.set_text(name.as_str(), window, cx));
        form.original_id = None;
        form.original_api_url = None;
        form.original_api_key = None;
        form.had_api_key = false;
        if let Some(model_id) = model_id {
            form.models
                .retain(|model| model.name.read(cx).text(cx) == model_id.0.as_ref());
        }
        form
    }

    fn custom_headers(&self, cx: &App) -> Option<HashMap<String, String>> {
        let headers: HashMap<String, String> = self
            .headers
            .iter()
            .filter_map(|header| {
                let name = header.name.read(cx).text(cx);
                (!name.is_empty()).then(|| (name, header.value.read(cx).text(cx)))
            })
            .collect();
        (self.custom_headers_enabled && !headers.is_empty()).then_some(headers)
    }
}

struct HeaderInput {
    name: Entity<Editor>,
    value: Entity<Editor>,
}

impl HeaderInput {
    fn new(window: &mut Window, cx: &mut Context<SettingsWindow>) -> Self {
        Self {
            name: new_input("Header 名称", None, false, window, cx),
            value: new_input("Header 值", None, false, window, cx),
        }
    }
}

#[derive(Clone)]
enum OriginalModel {
    OpenAi(OpenAiCompatibleAvailableModel),
    Anthropic(AnthropicCompatibleAvailableModel),
    Gemini(GeminiCompatibleAvailableModel),
}

#[derive(Clone)]
struct FetchedModel {
    name: SharedString,
    grouped_info: Option<gemini_compatible::GeminiModelInfo>,
}

const DEFAULT_CONTEXT_WINDOW_TOKENS: &str = "272000";
const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 128_000;

struct ModelInput {
    original: Option<OriginalModel>,
    thinking_group: Option<(String, Vec<OpenAiReasoningEffort>)>,
    name: Entity<Editor>,
    fetched_models_menu: PopoverMenuHandle<ContextMenu>,
    display_name: Entity<Editor>,
    max_output_tokens: Option<u64>,
    max_tokens: Entity<Editor>,
    /// `None` means the model is not sent a reasoning effort: thinking is disabled,
    /// or keeps the fixed budget an Anthropic model was configured with.
    reasoning_effort: Option<OpenAiReasoningEffort>,
    /// `false` means requests go through the Responses API.
    chat_completions: bool,
}

impl ModelInput {
    fn new(window: &mut Window, cx: &mut Context<SettingsWindow>) -> Self {
        Self {
            original: None,
            thinking_group: None,
            name: new_input(
                "例如:gpt-5, claude-opus-4, gemini-2.5-pro",
                None,
                false,
                window,
                cx,
            ),
            fetched_models_menu: PopoverMenuHandle::default(),
            display_name: new_input("默认使用模型名称", None, false, window, cx),
            max_output_tokens: Some(DEFAULT_MAX_OUTPUT_TOKENS),
            max_tokens: new_input(
                "上下文窗口 Token",
                Some(DEFAULT_CONTEXT_WINDOW_TOKENS),
                false,
                window,
                cx,
            ),
            reasoning_effort: Some(OpenAiReasoningEffort::Medium),
            chat_completions: true,
        }
    }
    fn from_existing(
        original: OriginalModel,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> Self {
        let (name, display_name, max_tokens, max_output_tokens, reasoning_effort, chat_completions) =
            match &original {
                OriginalModel::OpenAi(model) => (
                    model.name.as_str(),
                    &model.display_name,
                    model.max_tokens,
                    model.max_output_tokens.or(model.max_completion_tokens),
                    model.reasoning_effort,
                    model.capabilities.chat_completions,
                ),
                OriginalModel::Gemini(model) => (
                    gemini_compatible::model_id(&model.name),
                    &model.display_name,
                    model.max_tokens,
                    model.max_output_tokens,
                    gemini_compatible::default_thinking_level(
                        &model.thinking_levels,
                        model.thinking_level.as_deref(),
                    ),
                    true,
                ),
                OriginalModel::Anthropic(model) => (
                    model.name.as_str(),
                    &model.display_name,
                    model.max_tokens,
                    model.max_output_tokens,
                    // Adaptive models without a configured effort default to high.
                    matches!(model.mode, Some(ModelMode::Adaptive)).then(|| {
                        model
                            .reasoning_effort
                            .unwrap_or(OpenAiReasoningEffort::High)
                    }),
                    true,
                ),
            };
        let thinking_group = match &original {
            OriginalModel::Gemini(model) if !model.thinking_levels.is_empty() => Some((
                gemini_compatible::model_id(&model.name).to_owned(),
                model.thinking_levels.clone(),
            )),
            _ => None,
        };
        Self {
            thinking_group,
            name: new_input("模型名称", Some(name), false, window, cx),
            fetched_models_menu: PopoverMenuHandle::default(),
            display_name: new_input(
                "默认使用模型名称",
                display_name.as_deref(),
                false,
                window,
                cx,
            ),
            max_output_tokens,
            max_tokens: new_input(
                "上下文窗口 Token",
                Some(&max_tokens.to_string()),
                false,
                window,
                cx,
            ),
            reasoning_effort,
            chat_completions,
            original: Some(original),
        }
    }
}

fn new_input(
    placeholder: &str,
    initial: Option<&str>,
    masked: bool,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> Entity<Editor> {
    let placeholder = placeholder.to_string();
    let initial = initial.map(str::to_string);
    cx.new(|cx| {
        let mut editor = Editor::single_line(window, cx);
        editor.set_placeholder_text(placeholder.as_str(), window, cx);
        editor.set_masked(masked, cx);
        if let Some(text) = initial {
            editor.set_text(text, window, cx);
        }
        editor
    })
}

fn open_llm_provider_form(
    settings_window: &mut SettingsWindow,
    kind: CompatibleProviderKind,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) {
    settings_window.llm_provider_form = Some(LlmProviderForm::new(kind, window, cx));
    settings_window.push_dynamic_sub_page(
        format!("添加 {}-兼容提供商", kind.label()),
        "模型配置",
        Some("llm_providers"),
        true,
        render_llm_provider_form_page,
        window,
        cx,
    );
}

fn render_llm_provider_form_page(
    settings_window: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let Some(form) = settings_window.llm_provider_form.as_ref() else {
        return div().into_any_element();
    };

    let connection = if form.focused_model.is_some() {
        render_connection_summary(form, cx).into_any_element()
    } else {
        render_connection_section(form, cx).into_any_element()
    };

    v_flex()
        .size_full()
        .child(
            v_flex()
                .id("llm-provider-form-page")
                .track_scroll(scroll_handle)
                .pt_4()
                .px_8()
                .pb_16()
                .gap_8()
                .overflow_y_scroll()
                .child(connection)
                .child(render_models_section(form, window, cx)),
        )
        .child(
            v_flex()
                .px_8()
                .py_3()
                .gap_2()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .when_some(form.error.clone(), |this, error| {
                    this.child(render_form_error(error))
                })
                .child(render_form_actions(form.key_load_task.is_some(), cx)),
        )
        .into_any_element()
}

fn render_connection_section(
    form: &LlmProviderForm,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    v_flex()
        .gap_3()
        .child(render_section_header(
            "连接",
            "提供商的名称、服务器地址与认证信息。",
        ))
        .child(
            render_form_card(cx)
                .child(render_compact_field(
                    "提供商名称",
                    if form.original_id.is_some() {
                        "更改名称后，使用此提供商的模型可能需要重新选择。"
                    } else {
                        "用于标识此提供商的唯一名称。"
                    },
                    render_input_box(&form.provider_name, cx),
                ))
                .child(
                    render_field_row()
                        .child(render_compact_field(
                            "服务器地址",
                            if form.kind == CompatibleProviderKind::Gemini {
                                "输入完整的 Gemini API 基础 URL，例如 https://gateway.example.com/proxy/v1beta。"
                            } else {
                                "兼容 API 的基础 URL。"
                            },
                            render_input_box(&form.api_url, cx),
                        ))
                        .child(render_compact_field(
                            "API Key",
                            "API Key 保存在系统钥匙串中，点击眼睛图标可查看和修改。",
                            render_api_key_input(form, cx),
                        )),
                )
                .child(Divider::horizontal())
                .child(render_headers_section(form, cx)),
        )
}

/// A one-line stand-in for the connection section while a single model is
/// being edited; the button expands the full provider form.
fn render_connection_summary(
    form: &LlmProviderForm,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let key_status = if form.api_key.read(cx).text(cx).is_empty() {
        "未配置 Key"
    } else {
        "Key 已配置"
    };
    render_form_card(cx).child(
        h_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .justify_between()
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1p5()
                    .child(Label::new(form.provider_name.read(cx).text(cx)).flex_shrink_0())
                    .child(
                        div().min_w_0().child(
                            Label::new(form.api_url.read(cx).text(cx))
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                    )
                    .child(
                        Label::new(key_status)
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .flex_shrink_0(),
                    ),
            )
            .child(
                Button::new("expand-llm-provider-form", "编辑连接与全部模型")
                    .style(ButtonStyle::Outlined)
                    .size(ButtonSize::Medium)
                    .label_size(LabelSize::Small)
                    .tab_index(0isize)
                    .on_click(cx.listener(|this, _, _window, cx| {
                        if let Some(form) = this.llm_provider_form.as_mut() {
                            form.focused_model = None;
                        }
                        cx.notify();
                    })),
            ),
    )
}

fn render_section_header(title: &'static str, description: &'static str) -> Div {
    h_flex().w_full().gap_4().justify_between().child(
        v_flex()
            .min_w_0()
            .gap_0p5()
            .child(Label::new(title).size(LabelSize::Large))
            .child(
                Label::new(description)
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            ),
    )
}

fn render_form_card(cx: &App) -> Div {
    let colors = cx.theme().colors();
    v_flex()
        .w_full()
        .p_4()
        .gap_4()
        .rounded_lg()
        .border_1()
        .border_color(colors.border_variant)
        .bg(colors.element_background)
}

fn render_field_row() -> Div {
    h_flex().w_full().gap_4().items_start()
}

fn render_compact_field(
    label: &'static str,
    tooltip: &'static str,
    body: impl IntoElement,
) -> impl IntoElement {
    v_flex()
        .flex_1()
        .min_w_0()
        .gap_1p5()
        .child(render_field_label(label, tooltip))
        .child(body)
}

fn render_field_label(label: &'static str, tooltip: &'static str) -> impl IntoElement {
    h_flex()
        .gap_0p5()
        .child(Label::new(label).size(LabelSize::Small).color(Color::Muted))
        .child(
            IconButton::new(label, IconName::Info)
                .icon_size(IconSize::XSmall)
                .icon_color(Color::Muted)
                .tooltip(Tooltip::text(tooltip)),
        )
}

fn render_input_box(editor: &Entity<Editor>, cx: &mut Context<SettingsWindow>) -> Div {
    let colors = cx.theme().colors();
    let focus_handle = editor.focus_handle(cx).tab_index(0).tab_stop(true);
    h_flex()
        .w_full()
        .min_w_0()
        .h_8()
        .px_2()
        .gap_1()
        .rounded_md()
        .border_1()
        .border_color(colors.border)
        .bg(colors.editor_background)
        .track_focus(&focus_handle)
        .focus(|style| style.border_color(colors.border_focused))
        .child(div().flex_1().min_w_0().child(editor.clone()))
}

fn render_api_key_input(form: &LlmProviderForm, cx: &mut Context<SettingsWindow>) -> Div {
    let (icon, tooltip) = if form.api_key_visible {
        (IconName::EyeOff, "隐藏 API Key")
    } else {
        (IconName::Eye, "显示 API Key")
    };
    render_input_box(&form.api_key, cx).child(
        IconButton::new("toggle-api-key-visibility", icon)
            .icon_size(IconSize::Small)
            .icon_color(Color::Muted)
            .tooltip(Tooltip::text(tooltip))
            .on_click(cx.listener(|this, _, _window, cx| {
                if let Some(form) = this.llm_provider_form.as_mut() {
                    form.api_key_visible = !form.api_key_visible;
                    let masked = !form.api_key_visible;
                    form.api_key
                        .update(cx, |editor, cx| editor.set_masked(masked, cx));
                }
                cx.notify();
            })),
    )
}

fn render_headers_section(
    form: &LlmProviderForm,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    v_flex()
        .gap_3()
        .child(
            h_flex()
                .gap_4()
                .justify_between()
                .child(
                    v_flex()
                        .min_w_0()
                        .gap_0p5()
                        .child(Label::new("自定义 Headers").size(LabelSize::Small))
                        .child(
                            Label::new("随每个请求发送的额外 HTTP 请求头。")
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        ),
                )
                .child(
                    Switch::new("custom-headers-enabled", form.custom_headers_enabled.into())
                        .aria_label("自定义 Headers")
                        .on_click(cx.listener(|this, state: &ToggleState, window, cx| {
                            if let Some(form) = this.llm_provider_form.as_mut() {
                                form.custom_headers_enabled = state.selected();
                                if form.custom_headers_enabled && form.headers.is_empty() {
                                    form.headers.push(HeaderInput::new(window, cx));
                                }
                            }
                            cx.notify();
                        })),
                ),
        )
        .when(form.custom_headers_enabled, |this| {
            this.children(form.headers.iter().enumerate().map(|(index, header)| {
                render_field_row()
                    .items_center()
                    .child(render_input_box(&header.name, cx).flex_1())
                    .child(render_input_box(&header.value, cx).flex_1())
                    .child(
                        IconButton::new(("remove-header", index), IconName::Trash)
                            .icon_size(IconSize::Small)
                            .icon_color(Color::Muted)
                            .tooltip(Tooltip::text("移除 Header"))
                            .on_click(cx.listener(move |this, _, _window, cx| {
                                if let Some(form) = this.llm_provider_form.as_mut()
                                    && index < form.headers.len()
                                {
                                    form.headers.remove(index);
                                }
                                cx.notify();
                            })),
                    )
            }))
            .child(
                Button::new("add-header", "添加 Header")
                    .start_icon(
                        Icon::new(IconName::Plus)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .style(ButtonStyle::OutlinedGhost)
                    .size(ButtonSize::Medium)
                    .label_size(LabelSize::Small)
                    .on_click(cx.listener(|this, _, window, cx| {
                        if let Some(form) = this.llm_provider_form.as_mut() {
                            form.headers.push(HeaderInput::new(window, cx));
                        }
                        cx.notify();
                    })),
            )
        })
}

fn render_models_section(
    form: &LlmProviderForm,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    v_flex()
        .gap_3()
        .child(
            render_section_header("模型", "通过此提供商注册到模型选择器中的模型。").when(
                form.focused_model.is_none(),
                |this| {
                    this.child(
                        Button::new("add-model", "添加模型")
                            .start_icon(
                                Icon::new(IconName::Plus)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .style(ButtonStyle::Outlined)
                            .size(ButtonSize::Medium)
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if let Some(form) = this.llm_provider_form.as_mut() {
                                    form.models.push(ModelInput::new(window, cx));
                                }
                                cx.notify();
                            })),
                    )
                },
            ),
        )
        .children(
            form.models
                .iter()
                .enumerate()
                .filter(|(index, _)| form.focused_model.is_none_or(|focused| focused == *index))
                .map(|(index, model)| render_model(form, model, index, window, cx)),
        )
}

fn render_model(
    form: &LlmProviderForm,
    model: &ModelInput,
    index: usize,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let model_name = h_flex()
        .w_full()
        .gap_2()
        .child(
            render_input_box(&model.name, cx)
                .flex_1()
                .child(render_fetched_models_menu(model, index, cx)),
        )
        .child(
            Button::new(
                ("fetch-models", index),
                if form.fetch_task.is_some() {
                    "获取中…"
                } else {
                    "获取模型"
                },
            )
            .start_icon(
                Icon::new(IconName::ArrowCircle)
                    .size(IconSize::XSmall)
                    .color(Color::Muted),
            )
            .style(ButtonStyle::Outlined)
            .size(ButtonSize::Large)
            .label_size(LabelSize::Small)
            .disabled(form.fetch_task.is_some() || form.key_load_task.is_some())
            .on_click(cx.listener(move |this, _, window, cx| {
                fetch_models(this, index, window, cx)
            })),
        );

    let display_name = model.display_name.read(cx).text(cx);
    let title = if display_name.is_empty() {
        model.name.read(cx).text(cx)
    } else {
        display_name
    };
    let header = h_flex()
        .w_full()
        .h_6()
        .min_w_0()
        .gap_2()
        .child(
            h_flex()
                .flex_none()
                .size_5()
                .justify_center()
                .rounded_full()
                .bg(cx.theme().colors().element_selected)
                .child(
                    Label::new((index + 1).to_string())
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                ),
        )
        .child(div().flex_1().min_w_0().child(if title.is_empty() {
            Label::new("未命名模型").color(Color::Muted)
        } else {
            Label::new(title).truncate()
        }))
        .when(
            form.models.len() > 1 && form.focused_model.is_none(),
            |this| {
                this.child(
                    IconButton::new(("remove-model", index), IconName::Trash)
                        .icon_size(IconSize::Small)
                        .icon_color(Color::Muted)
                        .tooltip(Tooltip::text("移除模型"))
                        .on_click(cx.listener(move |this, _, _window, cx| {
                            if let Some(form) = this.llm_provider_form.as_mut()
                                && index < form.models.len()
                            {
                                form.models.remove(index);
                            }
                            cx.notify();
                        })),
                )
            },
        );

    render_form_card(cx)
        .id(("llm-model", index))
        .child(header)
        .child(Divider::horizontal())
        .child(
            render_field_row()
                .child(render_compact_field(
                    "模型名称",
                    "模型在提供商 API 中的名称。可点击“获取模型”从服务器拉取列表。",
                    model_name,
                ))
                .child(render_compact_field(
                    "显示名称",
                    "在模型选择器中显示的名称,留空则使用模型名称。",
                    render_input_box(&model.display_name, cx),
                )),
        )
        .child(render_compact_field(
            "上下文窗口 Token",
            "模型上下文窗口大小。",
            render_input_box(&model.max_tokens, cx),
        ))
        .when(form.kind != CompatibleProviderKind::Gemini, |card| card.child(
            render_field_row()
                .child(render_compact_field(
                    "思考强度",
                    match form.kind {
                        CompatibleProviderKind::OpenAi => {
                            "模型默认使用的思考强度,选择“不设置”则关闭思考。"
                        }
                        CompatibleProviderKind::Gemini => unreachable!(),
                        CompatibleProviderKind::Anthropic => {
                            "模型默认使用的思考强度,需要模型支持自适应思考;不支持时请选择“不设置”。"
                        }
                    },
                    render_reasoning_effort_selector(
                        model.reasoning_effort,
                        unset_effort_label(model),
                        None,
                        index,
                        window,
                        cx,
                    ),
                ))
                .when(matches!(form.kind, CompatibleProviderKind::OpenAi), |this| {
                    this.child(render_compact_field(
                        "请求协议",
                        "OpenAI 官方使用 Responses API,大多数第三方兼容服务仅支持 Chat Completions API。",
                        render_request_protocol_selector(model.chat_completions, index, window, cx),
                    ))
                }),
        ))
        .when(form.kind == CompatibleProviderKind::Gemini, |card| {
            let name = model.name.read(cx).text(cx);
            if let Some((_, levels)) = model.thinking_group.as_ref().filter(|(group, levels)| {
                !levels.is_empty() && group == gemini_compatible::model_id(&name)
            }) {
                card.child(render_compact_field(
                    "思考强度",
                    "模型默认使用的思考强度。",
                    render_reasoning_effort_selector(
                        model.reasoning_effort.filter(|effort| levels.contains(effort)),
                        "不设置",
                        Some(levels.clone()),
                        index,
                        window,
                        cx,
                    ),
                ))
            } else {
                card
            }
        })
        .into_any_element()
}

fn unset_effort_label(model: &ModelInput) -> &'static str {
    match &model.original {
        Some(OriginalModel::Anthropic(AnthropicCompatibleAvailableModel {
            mode: Some(ModelMode::Thinking { .. }),
            ..
        })) => "固定思考预算",
        _ => "不设置",
    }
}

fn render_reasoning_effort_selector(
    selected: Option<OpenAiReasoningEffort>,
    unset_label: &'static str,
    levels: Option<Vec<OpenAiReasoningEffort>>,
    index: usize,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let settings_window = cx.weak_entity();
    let menu = ContextMenu::build(window, cx, move |mut menu, _window, _cx| {
        let efforts: Vec<Option<OpenAiReasoningEffort>> = match levels {
            Some(levels) => levels.into_iter().map(Some).collect(),
            None => std::iter::once(None)
                .chain(
                    OpenAiReasoningEffort::OPENAI_COMPATIBLE_SELECTABLE
                        .into_iter()
                        .filter(|effort| *effort != OpenAiReasoningEffort::Minimal)
                        .map(Some),
                )
                .collect(),
        };
        for effort in efforts {
            let settings_window = settings_window.clone();
            menu.push_item(
                ui::ContextMenuEntry::new(effort.map_or(unset_label, reasoning_effort_label))
                    .toggleable(IconPosition::End, effort == selected)
                    .handler(move |_window, cx| {
                        settings_window
                            .update(cx, |this, cx| {
                                if let Some(form) = this.llm_provider_form.as_mut()
                                    && let Some(model) = form.models.get_mut(index)
                                {
                                    model.reasoning_effort = effort;
                                }
                                cx.notify();
                            })
                            .ok();
                    }),
            );
        }
        menu.fixed_width(px(200.).into())
            .spacing(ui::ListItemSpacing::Sparse)
    });

    render_select(
        ElementId::Name(format!("reasoning-effort-selector-{index}").into()),
        selected.map_or(unset_label, reasoning_effort_label),
        "思考强度",
        menu,
        cx,
    )
}

/// Dropdown trigger styled like the surrounding text inputs: left-aligned value, chevron on the right.
fn render_select(
    id: ElementId,
    value: &'static str,
    aria_label: &'static str,
    menu: Entity<ContextMenu>,
    cx: &App,
) -> impl IntoElement {
    let colors = cx.theme().colors();
    h_flex()
        .w_full()
        .h_8()
        .rounded_md()
        .border_1()
        .border_color(colors.border)
        .bg(colors.editor_background)
        .hover(|style| style.bg(colors.element_hover))
        .child(
            DropdownMenu::new_with_element(
                id,
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Label::new(value).truncate())
                    .into_any_element(),
                menu,
            )
            .style(DropdownStyle::Ghost)
            .trigger_size(ButtonSize::Medium)
            .full_width(true)
            .attach(gpui::Anchor::BottomLeft)
            .offset(gpui::Point {
                x: px(0.0),
                y: px(6.0),
            })
            .aria_label(aria_label)
            .aria_value(value),
        )
}

fn render_request_protocol_selector(
    chat_completions: bool,
    index: usize,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let settings_window = cx.weak_entity();
    let menu = ContextMenu::build(window, cx, move |mut menu, _window, _cx| {
        for option in [false, true] {
            let settings_window = settings_window.clone();
            menu.push_item(
                ui::ContextMenuEntry::new(request_protocol_label(option))
                    .toggleable(IconPosition::End, option == chat_completions)
                    .handler(move |_window, cx| {
                        settings_window
                            .update(cx, |this, cx| {
                                if let Some(form) = this.llm_provider_form.as_mut()
                                    && let Some(model) = form.models.get_mut(index)
                                {
                                    model.chat_completions = option;
                                }
                                cx.notify();
                            })
                            .ok();
                    }),
            );
        }
        menu.fixed_width(px(200.).into())
            .spacing(ui::ListItemSpacing::Sparse)
    });

    render_select(
        ElementId::Name(format!("request-protocol-selector-{index}").into()),
        request_protocol_label(chat_completions),
        "请求协议",
        menu,
        cx,
    )
}

fn request_protocol_label(chat_completions: bool) -> &'static str {
    if chat_completions {
        "Chat Completions API"
    } else {
        "Responses API"
    }
}

fn reasoning_effort_label(effort: OpenAiReasoningEffort) -> &'static str {
    match effort {
        OpenAiReasoningEffort::None => "无",
        OpenAiReasoningEffort::Minimal => "最低",
        OpenAiReasoningEffort::Low => "Low",
        OpenAiReasoningEffort::Medium => "Medium",
        OpenAiReasoningEffort::High => "High",
        OpenAiReasoningEffort::XHigh => "Extra High",
        OpenAiReasoningEffort::Max => "Max",
    }
}

fn render_fetched_models_menu(
    model: &ModelInput,
    index: usize,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let settings_window = cx.weak_entity();
    let name_editor = model.name.clone();
    let is_open = model.fetched_models_menu.is_deployed();

    PopoverMenu::new(("fetched-models-menu", index))
        .with_handle(model.fetched_models_menu.clone())
        .trigger(
            IconButton::new(
                ("fetched-models-trigger", index),
                if is_open {
                    IconName::ChevronUp
                } else {
                    IconName::ChevronDown
                },
            )
            .icon_size(IconSize::Small)
            .icon_color(Color::Muted)
            .tooltip(Tooltip::text("选择模型")),
        )
        .anchor(gpui::Anchor::TopRight)
        .attach(gpui::Anchor::BottomRight)
        .offset(gpui::Point {
            x: px(8.0),
            y: px(8.0),
        })
        .menu(move |window, cx| {
            let current_name = name_editor.read(cx).text(cx);
            let fetched_models = settings_window
                .upgrade()?
                .read(cx)
                .llm_provider_form
                .as_ref()?
                .fetched_models
                .clone();
            let settings_window = settings_window.clone();
            Some(ContextMenu::build(window, cx, move |mut menu, _window, _cx| {
                if fetched_models.is_empty() {
                    menu.push_item(ui::ContextMenuEntry::new("暂无模型").disabled(true));
                }
                for model in fetched_models {
                    let settings_window = settings_window.clone();
                    let is_current = model.name == current_name;
                    menu.push_item(
                        ui::ContextMenuEntry::new(model.name.clone())
                            .toggleable(IconPosition::End, is_current)
                            .handler(move |window, cx| {
                                settings_window
                                    .update(cx, |this, cx| {
                                        select_fetched_model(this, index, &model, window, cx)
                                    })
                                    .log_err();
                            }),
                    );
                }
                menu.spacing(ui::ListItemSpacing::Sparse)
            }))
        })
}

fn select_fetched_model(
    settings_window: &mut SettingsWindow,
    index: usize,
    fetched: &FetchedModel,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) {
    let model_name = fetched.name.as_ref();
    let Some(model) = settings_window
        .llm_provider_form
        .as_ref()
        .and_then(|form| form.models.get(index))
    else {
        return;
    };
    let previous_name = model.name.read(cx).text(cx);
    let display_name = model.display_name.read(cx).text(cx);
    let previous_variant = gemini_compatible::split_thinking_variant(
        gemini_compatible::model_id(&previous_name),
    );
    let old_variant_display = previous_variant
        .filter(|(base, _)| *base == model_name && fetched.grouped_info.is_some())
        .and_then(|(_, effort)| {
            let suffix = format!(" ({})", reasoning_effort_label(effort));
            display_name.strip_suffix(&suffix).map(str::to_owned)
        });
    // Keep the display name in sync unless the user customized it.
    if let Some(display) = old_variant_display {
        model.display_name.update(cx, |editor, cx| editor.set_text(display, window, cx));
    } else if display_name.is_empty() || display_name == previous_name {
        model
            .display_name
            .update(cx, |editor, cx| editor.set_text(model_name, window, cx));
    }
    model
        .name
        .update(cx, |editor, cx| editor.set_text(model_name, window, cx));
    if let Some(form) = settings_window.llm_provider_form.as_mut()
        && form.kind == CompatibleProviderKind::Gemini
    {
        let model = &mut form.models[index];
        if let Some(info) = &fetched.grouped_info {
            let prior_effort = previous_variant
                .filter(|(base, _)| *base == model_name)
                .map(|(_, effort)| effort)
                .or_else(|| model.thinking_group.as_ref()
                    .filter(|(name, _)| name == model_name)
                    .and(model.reasoning_effort));
            model.reasoning_effort = prior_effort
                .filter(|effort| info.thinking_levels.contains(effort))
                .or_else(|| gemini_compatible::default_thinking_level(&info.thinking_levels, None));
            model.thinking_group = Some((model_name.to_owned(), info.thinking_levels.clone()));
            let display = model.display_name.read(cx).text(cx);
            if (display.is_empty() || display == model_name)
                && let Some(name) = &info.display_name
            {
                model.display_name.update(cx, |editor, cx| editor.set_text(name.clone(), window, cx));
            }
            if let Some(limit) = info.input_token_limit {
                model.max_tokens.update(cx, |editor, cx| editor.set_text(limit.to_string(), window, cx));
            }
            if let Some(limit) = info.output_token_limit {
                model.max_output_tokens = Some(limit);
            }
            cx.notify();
            return;
        }
        model.thinking_group = None;
        let api_url = form.api_url.read(cx).text(cx);
        let api_key = form.api_key.read(cx).text(cx);
        let original_id = form.original_id.clone();
        let headers = form.custom_headers(cx).unwrap_or_default();
        let model_name = model_name.to_string();
        let http_client = cx.http_client();
        form.fetch_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let key = if api_key.is_empty() {
                    let id = original_id
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("请先输入 API 密钥"))?;
                    existing_api_key(CompatibleProviderKind::Gemini, id, &api_url, cx)
                        .await?
                        .ok_or_else(|| anyhow::anyhow!("请先输入 API 密钥"))?
                } else {
                    api_key
                };
                let headers = gemini_headers(headers)?;
                gemini_compatible::get_model(
                    http_client.as_ref(),
                    &api_url,
                    &key,
                    &headers,
                    &model_name,
                )
                .await
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                if let Some(form) = this.llm_provider_form.as_mut() {
                    form.fetch_task = None;
                    match result {
                        Ok(info) if info.supports_streaming_generation() => {
                            if let Some(model) = form.models.get_mut(index)
                                && model.name.read(cx).text(cx) == model_name
                            {
                                let display = model.display_name.read(cx).text(cx);
                                if (display.is_empty() || display == model_name)
                                    && let Some(name) = info.display_name
                                {
                                    model
                                        .display_name
                                        .update(cx, |editor, cx| editor.set_text(name, window, cx));
                                }
                                if let Some(limit) = info.input_token_limit {
                                    model.max_tokens.update(cx, |editor, cx| {
                                        editor.set_text(limit.to_string(), window, cx)
                                    });
                                }
                                if let Some(limit) = info.output_token_limit {
                                    model.max_output_tokens = Some(limit);
                                }
                            }
                        }
                        Ok(_) => form.error = Some("该模型不支持流式生成".into()),
                        Err(error) => form.error = Some(error.to_string().into()),
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }
    cx.notify();
}

fn fetch_models(
    settings_window: &mut SettingsWindow,
    index: usize,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) {
    let Some(form) = settings_window.llm_provider_form.as_mut() else {
        return;
    };
    let menu_handle = form.models[index].fetched_models_menu.clone();
    menu_handle.hide(cx);
    let kind = form.kind;
    let api_url = form.api_url.read(cx).text(cx);
    let api_key = form.api_key.read(cx).text(cx);
    let original_id = form.original_id.clone();
    let original_api_url = form.original_api_url.clone();
    let allow_stored_key = form.original_api_key.is_none() && !form.had_api_key;
    let headers = form.custom_headers(cx).unwrap_or_default();
    let http_client = cx.http_client();

    form.error = None;
    form.fetched_models.clear();
    form.fetch_task = Some(cx.spawn_in(window, async move |this, cx| {
        let result = async {
            let api_key = if api_key.is_empty() {
                anyhow::ensure!(allow_stored_key, "请先输入 API 密钥");
                let id = original_id.as_ref().ok_or_else(|| anyhow::anyhow!("API 密钥不能为空"))?;
                anyhow::ensure!(original_api_url.as_deref() == Some(api_url.as_str()), "服务器地址已更改，请输入 API 密钥后获取模型");
                existing_api_key(kind, id, &api_url, cx).await?
                    .ok_or_else(|| anyhow::anyhow!("请先输入 API 密钥"))?
            } else {
                api_key
            };
            request_model_ids(http_client.as_ref(), kind, &api_url, &api_key, headers).await
        }.await;
        this.update_in(cx, |this, window, cx| {
            if let Some(form) = this.llm_provider_form.as_mut() {
                form.fetch_task = None;
                match result {
                    Ok(models) => form.fetched_models = models,
                    Err(error) => form.error = Some(error.to_string().into()),
                }
                window.on_next_frame(move |window, cx| menu_handle.show(window, cx));
            }
            cx.notify();
        })
        .ok();
    }));
    cx.notify();
}

fn provider_env_key(id: &LanguageModelProviderId) -> Option<String> {
    let name = format!("{}_API_KEY", id.0).to_case(Case::UpperSnake);
    language_model::EnvVar::new(name.into()).value
}

async fn existing_api_key(
    kind: CompatibleProviderKind,
    id: &LanguageModelProviderId,
    api_url: &str,
    cx: &gpui::AsyncApp,
) -> anyhow::Result<Option<String>> {
    if let Some(key) = provider_env_key(id) {
        return Ok(Some(key));
    }
    let credentials = cx.update(|cx| client::Client::global(cx).credentials_provider());
    let credential_key = kind.credential_key(id, api_url);
    language_model::read_credentials(credentials.as_ref(), &credential_key, cx)
        .await?
        .map(|(_, key)| String::from_utf8(key).map_err(Into::into))
        .transpose()
}

#[derive(Deserialize)]
struct ListModelsResponse {
    data: Vec<ListModelEntry>,
}

#[derive(Deserialize)]
struct ListModelEntry {
    id: String,
}

fn gemini_headers(headers: HashMap<String, String>) -> anyhow::Result<http_client::CustomHeaders> {
    let entries = headers
        .into_iter()
        .map(|(name, value)| Ok((name.parse()?, value.parse()?)))
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(http_client::CustomHeaders::new(entries))
}

async fn request_model_ids(
    client: &dyn HttpClient,
    kind: CompatibleProviderKind,
    api_url: &str,
    api_key: &str,
    headers: HashMap<String, String>,
) -> anyhow::Result<Vec<FetchedModel>> {
    if kind == CompatibleProviderKind::Gemini {
        let headers = gemini_headers(headers)?;
        let models = gemini_compatible::list_models(client, api_url, api_key, &headers).await?;
        let mut models: Vec<FetchedModel> = gemini_compatible::group_models(models)
            .into_iter()
            .map(|model| FetchedModel {
                name: model.id.clone().into(),
                grouped_info: (!model.thinking_levels.is_empty()).then_some(model),
            })
            .collect();
        models.sort_by(|a, b| a.name.cmp(&b.name));
        return Ok(models);
    }
    let api_url = api_url.trim_end_matches('/');
    let mut request = Request::builder()
        .method(Method::GET)
        .header("Accept", "application/json");
    request = match kind {
        CompatibleProviderKind::OpenAi => request
            .uri(format!("{api_url}/models"))
            .header("Authorization", format!("Bearer {}", api_key.trim())),
        CompatibleProviderKind::Gemini => unreachable!(),
        CompatibleProviderKind::Anthropic => request
            .uri(format!("{api_url}/v1/models?limit=1000"))
            .header("Anthropic-Version", "2023-06-01")
            .header("X-Api-Key", api_key.trim()),
    };
    for (name, value) in headers {
        request = request.header(name, value);
    }

    let mut response = client.send(request.body(AsyncBody::default())?).await?;
    let mut body = String::new();
    response.body_mut().read_to_string(&mut body).await?;
    anyhow::ensure!(
        response.status().is_success(),
        "获取模型失败: {} {}",
        response.status(),
        body
    );

    let response: ListModelsResponse = serde_json::from_str(&body)?;
    let mut models: Vec<FetchedModel> = response
        .data
        .into_iter()
        .map(|model| FetchedModel { name: model.id.into(), grouped_info: None })
        .collect();
    models.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(models)
}

fn render_form_error(error: SharedString) -> impl IntoElement {
    h_flex()
        .w_full()
        .gap_2()
        .child(
            Icon::new(IconName::XCircle)
                .size(IconSize::Small)
                .color(Color::Error),
        )
        .child(Label::new(error).size(LabelSize::Small).color(Color::Error))
}

fn render_form_actions(loading_key: bool, cx: &mut Context<SettingsWindow>) -> impl IntoElement {
    h_flex()
        .w_full()
        .gap_2()
        .justify_end()
        .child(
            Button::new("llm-provider-form-cancel", "取消")
                .style(ButtonStyle::Outlined)
                .size(ButtonSize::Medium)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.llm_provider_form = None;
                    this.pop_sub_page(window, cx);
                })),
        )
        .child(
            Button::new("llm-provider-form-save", "保存提供商")
                .start_icon(Icon::new(IconName::Check).size(IconSize::XSmall))
                .disabled(loading_key)
                .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                .size(ButtonSize::Medium)
                .on_click(cx.listener(|this, _, window, cx| {
                    save_llm_provider_form(this, window, cx);
                })),
        )
}

struct LlmProviderFormValues {
    kind: CompatibleProviderKind,
    original_id: Option<LanguageModelProviderId>,
    original_api_key: Option<String>,
    had_api_key: bool,
    provider_name: String,
    api_url: String,
    api_key: String,
    models: Vec<ModelValues>,
}

struct ModelValues {
    original: Option<OriginalModel>,
    name: String,
    display_name: String,
    max_output_tokens: Option<u64>,
    max_tokens: String,
    reasoning_effort: Option<OpenAiReasoningEffort>,
    supports_chat_completions: bool,
    thinking_levels: Vec<OpenAiReasoningEffort>,
}

enum ParsedModels {
    OpenAi(Vec<OpenAiCompatibleAvailableModel>),
    Anthropic(Vec<AnthropicCompatibleAvailableModel>),
    Gemini(Vec<GeminiCompatibleAvailableModel>),
}fn save_llm_provider_form(
    settings_window: &mut SettingsWindow,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) {
    let (values, custom_headers) = {
        let Some(form) = settings_window.llm_provider_form.as_ref() else {
            return;
        };
        let values = LlmProviderFormValues {
            kind: form.kind,
            original_id: form.original_id.clone(),
            original_api_key: form.original_api_key.clone(),
            had_api_key: form.had_api_key,
            provider_name: form.provider_name.read(cx).text(cx),
            api_url: form.api_url.read(cx).text(cx),
            api_key: form.api_key.read(cx).text(cx),
            models: form
                .models
                .iter()
                .map(|model| ModelValues {
                    original: model.original.clone(),
                    name: model.name.read(cx).text(cx),
                    display_name: model.display_name.read(cx).text(cx),
                    max_output_tokens: model.max_output_tokens,
                    max_tokens: model.max_tokens.read(cx).text(cx),
                    reasoning_effort: model.reasoning_effort,
                    supports_chat_completions: model.chat_completions,
                    thinking_levels: model.thinking_group.as_ref()
                        .filter(|(name, _)| name == gemini_compatible::model_id(&model.name.read(cx).text(cx)))
                        .map(|(_, levels)| levels.clone())
                        .unwrap_or_default(),
                })
                .collect(),
        };
        (values, form.custom_headers(cx))
    };

    let (provider_name, api_url, api_key, models) = match validate_llm_provider_form(&values, cx) {
        Ok(value) => value,
        Err(error) => {
            if let Some(form) = settings_window.llm_provider_form.as_mut() {
                form.error = Some(error);
            }
            cx.notify();
            return;
        }
    };

    let fs = <dyn fs::Fs>::global(cx);
    let original_id = values.original_id.clone();
    let has_stored_key = values.original_api_key.is_some();
    let api_key_reset = values.had_api_key && api_key.is_empty();
    cx.spawn_in(window, async move |this, cx| {
        let result = async {
            let provider_id = LanguageModelProviderId(provider_name.clone().into());
            let key_to_store = if let Some(env_key) = provider_env_key(&provider_id) {
                anyhow::ensure!(
                    !has_stored_key && !api_key_reset && api_key == env_key,
                    "API 密钥由环境变量提供，请修改环境变量后重启应用"
                );
                None
            } else if api_key_reset || (has_stored_key && api_key.is_empty()) {
                Some(None)
            } else if !api_key.is_empty() {
                Some(Some(api_key))
            } else {
                None
            };
            if let Some(Some(key)) = &key_to_store {
                let credentials = cx.update(|_, cx| client::Client::global(cx).credentials_provider())?;
                let credential_key = values.kind.credential_key(&provider_id, &api_url);
                credentials
                    .write_credentials(&credential_key, "Bearer", key.as_bytes(), cx)
                    .await?;
            }
            let old_id = original_id.clone();
            let settings_update = cx.update(|_window, cx| {
                settings::update_settings_file_with_completion(fs, cx, move |settings, _cx| {
                    let language_models = settings.language_models.get_or_insert_default();
                    match models {
                        ParsedModels::OpenAi(available_models) => {
                            let providers = language_models.openai_compatible.get_or_insert_default();
                            if let Some(old_id) = &old_id && old_id.0.as_ref() != provider_name {
                                providers.remove(old_id.0.as_ref());
                            }
                            providers.insert(
                                Arc::from(provider_name.as_str()),
                                OpenAiCompatibleSettingsContent {
                                    api_url: api_url.clone(),
                                    api_key: None,
                                    available_models,
                                    custom_headers,
                                },
                            );
                        }
                        ParsedModels::Gemini(available_models) => {
                            let providers =
                                language_models.gemini_compatible.get_or_insert_default();
                            if let Some(old_id) = &old_id
                                && old_id.0.as_ref() != provider_name
                            {
                                providers.remove(old_id.0.as_ref());
                            }
                            providers.insert(
                                Arc::from(provider_name.as_str()),
                                GeminiCompatibleSettingsContent {
                                    api_url: api_url.clone(),
                                    api_key: None,
                                    available_models,
                                    custom_headers,
                                },
                            );
                        }
                        ParsedModels::Anthropic(available_models) => {
                            let providers = language_models.anthropic_compatible.get_or_insert_default();
                            if let Some(old_id) = &old_id && old_id.0.as_ref() != provider_name {
                                providers.remove(old_id.0.as_ref());
                            }
                            providers.insert(
                                Arc::from(provider_name.as_str()),
                                AnthropicCompatibleSettingsContent {
                                    api_url: api_url.clone(),
                                    api_key: None,
                                    available_models,
                                    custom_headers,
                                },
                            );
                        }
                    }
                })
            })?;

            settings_update
                .await
                .map_err(|_| anyhow::anyhow!("设置更新已取消"))??;

            if let Some(key) = key_to_store {
                let task = cx.update(|_window, cx| {
                    let provider = LanguageModelRegistry::read_global(cx)
                        .provider(&provider_id)
                        .ok_or_else(|| anyhow::anyhow!("提供商未注册"))?;
                    anyhow::Ok(provider.set_api_key(key, cx))
                })??;
                task.await?;
            }

            cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    this.provider_configuration_views.remove(&provider_id);
                    this.llm_provider_form = None;
                    this.pop_sub_page(window, cx);
                })
            })??;

            anyhow::Ok(())
        }
        .await;

        if let Err(error) = result {
            this.update(cx, |this, cx| {
                if let Some(form) = this.llm_provider_form.as_mut() {
                    form.error = Some(error.to_string().into());
                }
                cx.notify();
            })?;
        }

        anyhow::Ok(())
    })
    .detach_and_log_err(cx);
}

fn validate_llm_provider_form(
    values: &LlmProviderFormValues,
    cx: &App,
) -> Result<(String, String, String, ParsedModels), SharedString> {
    let provider_name = values.provider_name.clone();
    if provider_name.is_empty() {
        return Err("提供商名称不能为空".into());
    }

    if LanguageModelRegistry::read_global(cx)
        .providers()
        .iter()
        .any(|provider| {
            (values.original_id.as_ref() != Some(&provider.id()))
                && (provider.id().0.as_ref() == provider_name.as_str()
                    || provider.name().0.as_ref() == provider_name.as_str())
        })
    {
        return Err("提供商名称已被其他提供商占用".into());
    }

    let api_url = values.api_url.clone();
    if api_url.is_empty() {
        return Err("API URL 不能为空".into());
    }

    let api_key = values.api_key.clone();
    if api_key.is_empty() && values.original_id.is_none() {
        return Err("API 密钥不能为空".into());
    }

    let models = match values.kind {
        CompatibleProviderKind::OpenAi => ParsedModels::OpenAi(
            values
                .models
                .iter()
                .map(parse_open_ai_model)
                .collect::<Result<Vec<_>, _>>()?,
        ),
        CompatibleProviderKind::Gemini => ParsedModels::Gemini(
            values
                .models
                .iter()
                .map(parse_gemini_model)
                .collect::<Result<Vec<_>, _>>()?,
        ),
        CompatibleProviderKind::Anthropic => ParsedModels::Anthropic(
            values
                .models
                .iter()
                .map(parse_anthropic_model)
                .collect::<Result<Vec<_>, _>>()?,
        ),
    };

    let mut model_names = HashSet::new();
    let model_names_are_unique = match &models {
        ParsedModels::OpenAi(models) => models
            .iter()
            .all(|model| model_names.insert(model.name.clone())),
        ParsedModels::Gemini(models) => models
            .iter()
            .all(|model| model_names.insert(model.name.clone())),
        ParsedModels::Anthropic(models) => models
            .iter()
            .all(|model| model_names.insert(model.name.clone())),
    };
    if !model_names_are_unique {
        return Err("模型名称必须唯一".into());
    }

    Ok((provider_name, api_url, api_key, models))
}

fn parse_model_name(model: &ModelValues) -> Result<String, SharedString> {
    if model.name.is_empty() {
        return Err("模型名称不能为空".into());
    }
    Ok(model.name.clone())
}

fn parse_display_name(model: &ModelValues) -> Option<String> {
    (!model.display_name.is_empty()).then(|| model.display_name.clone())
}

fn parse_open_ai_model(
    model: &ModelValues,
) -> Result<OpenAiCompatibleAvailableModel, SharedString> {
    if let Some(OriginalModel::OpenAi(original)) = &model.original {
        let mut result = original.clone();
        result.name = parse_model_name(model)?;
        result.display_name = parse_display_name(model);
        result.max_tokens = parse_u64_field(&model.max_tokens, "上下文窗口 Token")?;
        result.reasoning_effort = model.reasoning_effort;
        if original.capabilities.chat_completions != model.supports_chat_completions {
            // Same derivation as for new models below.
            result.capabilities.chat_completions = model.supports_chat_completions;
            result.capabilities.interleaved_reasoning =
                model.reasoning_effort.is_some() && model.supports_chat_completions;
            result.capabilities.max_tokens_parameter = model.supports_chat_completions;
        }
        return Ok(result);
    }
    Ok(OpenAiCompatibleAvailableModel {
        name: parse_model_name(model)?,
        display_name: parse_display_name(model),
        max_completion_tokens: model.max_output_tokens,
        max_output_tokens: model.max_output_tokens,
        max_tokens: parse_u64_field(&model.max_tokens, "上下文窗口 Token")?,
        reasoning_effort: model.reasoning_effort,
        // Capabilities are derived so users only configure token limits; thinking is
        // kept in chat history. Third-party Chat Completions servers widely accept
        // `max_tokens`, while official OpenAI goes through the Responses API.
        capabilities: OpenAiCompatibleModelCapabilities {
            tools: true,
            images: true,
            parallel_tool_calls: true,
            chat_completions: model.supports_chat_completions,
            interleaved_reasoning: model.reasoning_effort.is_some()
                && model.supports_chat_completions,
            max_tokens_parameter: model.supports_chat_completions,
        },
    })
}

fn parse_anthropic_model(
    model: &ModelValues,
) -> Result<AnthropicCompatibleAvailableModel, SharedString> {
    if let Some(OriginalModel::Anthropic(original)) = &model.original {
        let mut result = original.clone();
        result.name = parse_model_name(model)?;
        result.display_name = parse_display_name(model);
        result.max_tokens = parse_u64_field(&model.max_tokens, "上下文窗口 Token")?;
        result.reasoning_effort = model.reasoning_effort;
        // A fixed thinking budget is kept unless an effort level replaces it.
        if model.reasoning_effort.is_some() {
            result.mode = Some(ModelMode::Adaptive);
        } else if matches!(original.mode, Some(ModelMode::Adaptive)) {
            result.mode = None;
        }
        return Ok(result);
    }
    Ok(AnthropicCompatibleAvailableModel {
        name: parse_model_name(model)?,
        display_name: parse_display_name(model),
        max_tokens: parse_u64_field(&model.max_tokens, "上下文窗口 Token")?,
        tool_override: None,
        max_output_tokens: model.max_output_tokens,
        default_temperature: None,
        extra_beta_headers: Vec::new(),
        mode: model.reasoning_effort.map(|_| ModelMode::Adaptive),
        reasoning_effort: model.reasoning_effort,
        capabilities: AnthropicCompatibleModelCapabilities {
            tools: true,
            images: true,
        },
    })
}

fn parse_gemini_model(model: &ModelValues) -> Result<GeminiCompatibleAvailableModel, SharedString> {
    let (generation_config, native_tools) = match &model.original {
        Some(OriginalModel::Gemini(original)) => (
            original.generation_config.clone(),
            original.native_tools.clone(),
        ),
        _ => (None, None),
    };
    let name = parse_model_name(model)?;
    let name = gemini_compatible::model_id(&name);
    if matches!(name, "" | "." | "..")
        || !name.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"._-@".contains(&byte))
    {
        return Err("Gemini 模型名称无效".into());
    }
    Ok(GeminiCompatibleAvailableModel {
        name: name.to_owned(),
        display_name: parse_display_name(model),
        max_tokens: parse_u64_field(&model.max_tokens, "上下文窗口 Token")?,
        max_output_tokens: model.max_output_tokens,
        thinking_level: if model.thinking_levels.is_empty() {
            None
        } else {
            model.reasoning_effort.map(|effort| effort.value().to_owned())
        },
        thinking_levels: model.thinking_levels.clone(),
        generation_config,
        native_tools,
    })
}

fn parse_u64_field(value: &str, name: &str) -> Result<u64, SharedString> {
    value
        .parse::<u64>()
        .map_err(|_| format!("{name} 必须是数字").into())
}
