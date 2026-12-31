use std::sync::Arc;

use ::util::ResultExt;
use anyhow::Result;
use convert_case::{Case, Casing};
use credentials_provider::CredentialsProvider;
use gpui::{App, AppContext as _, Context, Entity, SharedString, Task, TaskExt, Window};
use language_model::{ApiKeyState, AuthenticateError, EnvVar};
use settings::SettingsStore;
use ui::{ElevationIndex, Tooltip, prelude::*};
use ui_input::InputField;

pub trait ApiCompatibleProviderSettings: Clone + Default + PartialEq + 'static {
    fn api_url(&self) -> &str;
    fn api_key(&self) -> Option<&str>;

    fn credential_key(_provider_id: &str, api_url: &str) -> SharedString {
        SharedString::new(api_url)
    }
}

pub struct ApiCompatibleProviderState<S: ApiCompatibleProviderSettings> {
    id: Arc<str>,
    credential_key: SharedString,
    pub api_key_state: ApiKeyState,
    pub settings: S,
    credentials_provider: Arc<dyn CredentialsProvider>,
}

impl<S: ApiCompatibleProviderSettings> ApiCompatibleProviderState<S> {
    pub fn new(
        id: Arc<str>,
        credentials_provider: Arc<dyn CredentialsProvider>,
        resolve_settings: for<'a> fn(&'a str, &'a App) -> Option<&'a S>,
        cx: &mut App,
    ) -> Entity<Self> {
        let api_key_env_var_name: SharedString =
            format!("{}_API_KEY", id).to_case(Case::UpperSnake).into();
        cx.new(|cx| {
            cx.observe_global::<SettingsStore>(move |this: &mut Self, cx| {
                let Some(settings) = resolve_settings(&this.id, cx).cloned() else {
                    return;
                };
                this.update_settings(settings, cx);
            })
            .detach();

            let settings = resolve_settings(&id, cx).cloned().unwrap_or_default();
            let credential_key = S::credential_key(&id, settings.api_url());
            Self {
                id,
                api_key_state: ApiKeyState::new(
                    credential_key.clone(),
                    EnvVar::new(api_key_env_var_name),
                ),
                credential_key,
                settings,
                credentials_provider,
            }
        })
    }

    pub fn is_authenticated(&self) -> bool {
        match self.settings.api_key() {
            Some(key) => !key.is_empty(),
            None => self.api_key_state.has_key(),
        }
    }

    pub fn api_key(&self) -> Option<Arc<str>> {
        match self.settings.api_key() {
            Some("") => None,
            Some(key) => Some(Arc::from(key)),
            None => self.api_key_state.key(&self.credential_key),
        }
    }

    pub fn set_api_key(
        &mut self,
        api_key: Option<String>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let id = self.id.clone();
        let remove_plaintext = self.settings.api_key().is_some();
        let fs = <dyn fs::Fs>::global(cx);
        let store = self.api_key_state.store(
            self.credential_key.clone(),
            api_key,
            |this| &mut this.api_key_state,
            self.credentials_provider.clone(),
            cx,
        );
        cx.spawn(async move |_, cx| {
            store.await?;
            if remove_plaintext {
                let update = cx.update(|cx| {
                    settings::update_settings_file_with_completion(fs, cx, move |settings, _| {
                        if let Some(language_models) = settings.language_models.as_mut() {
                            if std::any::TypeId::of::<S>()
                                == std::any::TypeId::of::<
                                    crate::provider::gemini_compatible::GeminiCompatibleSettings,
                                >()
                            {
                                if let Some(provider) = language_models
                                    .gemini_compatible
                                    .as_mut()
                                    .and_then(|providers| providers.get_mut(id.as_ref()))
                                {
                                    provider.api_key = None;
                                }
                            } else if let Some(provider) = language_models
                                .openai_compatible
                                .as_mut()
                                .and_then(|providers| providers.get_mut(id.as_ref()))
                            {
                                provider.api_key = None;
                            } else if let Some(provider) = language_models.anthropic_compatible.as_mut()
                                .and_then(|providers| providers.get_mut(id.as_ref()))
                            {
                                provider.api_key = None;
                            }
                        }
                    })
                });
                update.await.map_err(|_| anyhow::anyhow!("设置更新已取消"))??;
            }
            Ok(())
        })
    }

    pub fn authenticate(&mut self, cx: &mut Context<Self>) -> Task<Result<(), AuthenticateError>> {
        if let Some(key) = self.settings.api_key() {
            return Task::ready(if key.is_empty() {
                Err(AuthenticateError::CredentialsNotFound)
            } else {
                Ok(())
            });
        }
        self.api_key_state.load_if_needed(
            self.credential_key.clone(),
            |this| &mut this.api_key_state,
            self.credentials_provider.clone(),
            cx,
        )
    }

    pub fn update_settings(&mut self, settings: S, cx: &mut Context<Self>) {
        if self.settings != settings {
            if self.settings.api_url() != settings.api_url() {
                self.credential_key = S::credential_key(&self.id, settings.api_url());
            }
            if settings.api_key().is_none() {
                self.api_key_state.handle_url_change(
                    self.credential_key.clone(),
                    |this| &mut this.api_key_state,
                    self.credentials_provider.clone(),
                    cx,
                );
            }
            self.settings = settings;
            cx.notify();
        }
    }
}

pub struct ApiCompatibleProviderConfigurationView<S: ApiCompatibleProviderSettings> {
    api_key_editor: Entity<InputField>,
    state: Entity<ApiCompatibleProviderState<S>>,
    provider_name: &'static str,
    load_credentials_task: Option<Task<()>>,
}

impl<S: ApiCompatibleProviderSettings> ApiCompatibleProviderConfigurationView<S> {
    pub fn new(
        state: Entity<ApiCompatibleProviderState<S>>,
        provider_name: &'static str,
        placeholder_text: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let api_key_editor = cx.new(|cx| InputField::new(window, cx, placeholder_text));

        cx.observe(&state, |_, _, cx| {
            cx.notify();
        })
        .detach();

        let load_credentials_task = Some(cx.spawn_in(window, {
            let state = state.clone();
            async move |this, cx| {
                let task = state.update(cx, |state, cx| state.authenticate(cx));
                match task.await {
                    Ok(()) | Err(AuthenticateError::CredentialsNotFound) => {}
                    Err(error) => {
                        log::error!(
                            "加载 {provider_name} 兼容提供商的 API 凭据失败: {error}"
                        );
                    }
                }
                this.update(cx, |this, cx| {
                    this.load_credentials_task = None;
                    cx.notify();
                })
                .log_err();
            }
        }));

        Self {
            api_key_editor,
            state,
            provider_name,
            load_credentials_task,
        }
    }

    fn save_api_key(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let api_key = self.api_key_editor.read(cx).text(cx).trim().to_string();
        if api_key.is_empty() {
            return;
        }

        // url changes can cause the editor to be displayed again
        self.api_key_editor
            .update(cx, |input, cx| input.set_text("", window, cx));

        let state = self.state.clone();
        cx.spawn_in(window, async move |_, cx| {
            state
                .update(cx, |state, cx| state.set_api_key(Some(api_key), cx))
                .await
        })
        .detach_and_log_err(cx);
    }

    fn reset_api_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.api_key_editor
            .update(cx, |input, cx| input.set_text("", window, cx));

        let state = self.state.clone();
        cx.spawn_in(window, async move |_, cx| {
            state
                .update(cx, |state, cx| state.set_api_key(None, cx))
                .await
        })
        .detach_and_log_err(cx);
    }

    fn remove_provider(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let id = self.state.read(cx).id.clone();
        let fs = <dyn fs::Fs>::global(cx);
        settings::update_settings_file(fs, cx, move |settings, _| {
            let Some(language_models) = settings.language_models.as_mut() else {
                return;
            };

            if std::any::TypeId::of::<S>()
                == std::any::TypeId::of::<
                    crate::provider::gemini_compatible::GeminiCompatibleSettings,
                >()
            {
                if let Some(providers) = language_models.gemini_compatible.as_mut() {
                    providers.remove(id.as_ref());
                }
                return;
            }
            if let Some(providers) = language_models.openai_compatible.as_mut() {
                providers.remove(id.as_ref());
            }
            if let Some(providers) = language_models.anthropic_compatible.as_mut() {
                providers.remove(id.as_ref());
            }
        });
    }

    fn should_render_editor(&self, cx: &Context<Self>) -> bool {
        !self.state.read(cx).is_authenticated()
    }
}

impl<S: ApiCompatibleProviderSettings> Render for ApiCompatibleProviderConfigurationView<S> {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
        let env_var_set = state.settings.api_key().is_none() && state.api_key_state.is_from_env_var();
        let env_var_name = state.api_key_state.env_var_name();
        let provider_name = self.provider_name;

        let api_key_section = if self.should_render_editor(cx) {
            v_flex()
                .on_action(cx.listener(Self::save_api_key))
                .child(Label::new(format!(
                    "要使用 Weft 的代理与 {provider_name} 兼容提供商,您需要添加一个 API 密钥。"
                )))
                .child(
                    div()
                        .pt(DynamicSpacing::Base04.rems(cx))
                        .child(self.api_key_editor.clone()),
                )
                .child(
                    Label::new(format!(
                        "您也可以设置 {env_var_name} 环境变量并重启 Weft。",
                    ))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
                )
                .into_any()
        } else {
            h_flex()
                .mt_1()
                .p_1()
                .justify_between()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().colors().border)
                .bg(cx.theme().colors().background)
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(Icon::new(IconName::Check).color(Color::Success))
                        .child(
                            div().w_full().overflow_x_hidden().text_ellipsis().child(Label::new(
                                if env_var_set {
                                    format!("API 密钥已在 {env_var_name} 环境变量中设置")
                                } else {
                                    format!("已为 {} 配置 API 密钥", state.settings.api_url())
                                },
                            )),
                        ),
                )
                .child(
                    h_flex().flex_shrink_0().child(
                        Button::new("reset-api-key", "重置 API 密钥")
                            .label_size(LabelSize::Small)
                            .start_icon(Icon::new(IconName::Undo).size(IconSize::Small))
                            .layer(ElevationIndex::ModalSurface)
                            .when(env_var_set, |this| {
                                this.tooltip(Tooltip::text(format!(
                                    "要重置 API 密钥,请取消设置 {env_var_name} 环境变量。",
                                )))
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.reset_api_key(window, cx)
                            })),
                    ),
                )
                .into_any()
        };

        if self.load_credentials_task.is_some() {
            div().child(Label::new("正在加载凭据…")).into_any()
        } else {
            v_flex()
                .size_full()
                .gap_4()
                .child(api_key_section)
                .child(
                    h_flex().w_full().justify_end().child(
                        Button::new("remove-compatible-provider", "移除提供商")
                            .style(ButtonStyle::OutlinedGhost)
                            .label_size(LabelSize::Small)
                            .start_icon(
                                Icon::new(IconName::Trash)
                                    .size(IconSize::Small)
                                    .color(Color::Muted),
                            )
                            .on_click(cx.listener(|this, _event, window, cx| {
                                this.remove_provider(window, cx)
                            })),
                    ),
                )
                .into_any()
        }
    }
}
