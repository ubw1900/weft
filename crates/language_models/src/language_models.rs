use std::sync::Arc;

use ::settings::{Settings, SettingsStore};
use client::Client;
use collections::{HashMap, HashSet};
use credentials_provider::CredentialsProvider;
use gpui::{App, Context};
use language_model::{LanguageModelProviderId, LanguageModelRegistry, OPEN_AI_PROVIDER_ID};

pub mod extension;
mod model_monitor;
pub mod model_pricing;
pub mod provider;
mod settings;

pub use crate::extension::init_proxy as init_extension_proxy;
pub use crate::model_monitor::ModelCallStore;

use crate::model_monitor::{ObservedHttpClient, ObservedProvider};
use crate::provider::anthropic_compatible::AnthropicCompatibleLanguageModelProvider;
use crate::provider::deepseek::{
    DeepSeekLanguageModelProvider, PROVIDER_ID as DEEPSEEK_PROVIDER_ID,
};
use crate::provider::gemini_compatible::GeminiCompatibleLanguageModelProvider;
use crate::provider::llama_cpp::LlamaCppLanguageModelProvider;
use crate::provider::ollama::OllamaLanguageModelProvider;
use crate::provider::open_ai::OpenAiLanguageModelProvider;
use crate::provider::open_ai_compatible::OpenAiCompatibleLanguageModelProvider;
use crate::provider::openai_subscribed::OpenAiSubscribedProvider;
use crate::provider::opencode::{
    OpenCodeLanguageModelProvider, PROVIDER_ID as OPENCODE_PROVIDER_ID,
};
pub use crate::settings::*;

pub fn init(client: Arc<Client>, cx: &mut App) {
    language_model::set_credentials_read_gate::<SettingsStore>(ai_disabled, cx);
    ModelCallStore::init(cx);
    let credentials_provider = client.credentials_provider();
    let registry = LanguageModelRegistry::global(cx);
    let mut compatible_providers = CompatibleProviders::from_settings(cx);
    registry.update(cx, |registry, cx| {
        register_builtin_api_providers(
            registry,
            &compatible_providers,
            &client,
            &credentials_provider,
            cx,
        );
        register_language_model_providers(
            registry,
            client.clone(),
            credentials_provider.clone(),
            cx,
        );
    });

    // Subscribe to extension store events to track LLM extension installations
    if let Some(extension_store) = extension_host::ExtensionStore::try_global(cx) {
        cx.subscribe(&extension_store, {
            let registry = registry.downgrade();
            move |extension_store, event, cx| {
                let Some(registry) = registry.upgrade() else {
                    return;
                };
                match event {
                    extension_host::Event::ExtensionInstalled(extension_id) => {
                        if let Some(manifest) = extension_store
                            .read(cx)
                            .extension_manifest_for_id(extension_id)
                        {
                            if !manifest.language_model_providers.is_empty() {
                                registry.update(cx, |registry, cx| {
                                    registry.extension_installed(extension_id.clone(), cx);
                                });
                            }
                        }
                    }
                    extension_host::Event::ExtensionUninstalled(extension_id) => {
                        registry.update(cx, |registry, cx| {
                            registry.extension_uninstalled(extension_id, cx);
                        });
                    }
                    extension_host::Event::ExtensionsUpdated => {
                        let mut new_ids = HashSet::default();
                        for (extension_id, entry) in extension_store.read(cx).installed_extensions()
                        {
                            if !entry.manifest.language_model_providers.is_empty() {
                                new_ids.insert(extension_id.clone());
                            }
                        }
                        registry.update(cx, |registry, cx| {
                            registry.sync_installed_llm_extensions(new_ids, cx);
                        });
                    }
                    _ => {}
                }
            }
        })
        .detach();

        // Initialize with currently installed extensions
        registry.update(cx, |registry, cx| {
            let mut initial_ids = HashSet::default();
            for (extension_id, entry) in extension_store.read(cx).installed_extensions() {
                if !entry.manifest.language_model_providers.is_empty() {
                    initial_ids.insert(extension_id.clone());
                }
            }
            registry.sync_installed_llm_extensions(initial_ids, cx);
        });
    }

    registry.update(cx, |registry, cx| {
        register_compatible_providers(
            registry,
            &CompatibleProviders::default(),
            &compatible_providers,
            &client,
            &credentials_provider,
            cx,
        );
    });

    model_pricing::init(cx);

    let registry = registry.downgrade();
    cx.observe_global::<SettingsStore>(move |cx| {
        let Some(registry) = registry.upgrade() else {
            return;
        };
        let compatible_providers_new = CompatibleProviders::from_settings(cx);
        if compatible_providers_new != compatible_providers {
            registry.update(cx, |registry, cx| {
                register_compatible_providers(
                    registry,
                    &compatible_providers,
                    &compatible_providers_new,
                    &client,
                    &credentials_provider,
                    cx,
                );
                register_builtin_api_providers(
                    registry,
                    &compatible_providers_new,
                    &client,
                    &credentials_provider,
                    cx,
                );
            });
            compatible_providers = compatible_providers_new;
        }
    })
    .detach();
}

fn ai_disabled(_cx: &App) -> bool {
    false
}

#[derive(Default, PartialEq, Eq)]
struct CompatibleProviders(HashMap<Arc<str>, CompatibleProviderKind>);

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum CompatibleProviderKind {
    OpenAi,
    Anthropic,
    Gemini,
}

impl CompatibleProviders {
    fn from_settings(cx: &App) -> Self {
        let settings = AllLanguageModelSettings::get_global(cx);
        let mut providers: HashMap<Arc<str>, CompatibleProviderKind> = settings
            .openai_compatible
            .keys()
            .map(|id| (id.clone(), CompatibleProviderKind::OpenAi))
            .collect();
        for id in settings.anthropic_compatible.keys() {
            // The registry has a single provider ID namespace, so a name can
            // only refer to one provider. OpenAI-compatible entries win
            // collisions because they predate Anthropic-compatible ones, so
            // existing configurations keep working.
            if providers.contains_key(id) {
                log::warn!(
                    "ignoring `anthropic_compatible` provider `{id}`: \
                     an `openai_compatible` provider with the same name exists"
                );
            } else {
                providers.insert(id.clone(), CompatibleProviderKind::Anthropic);
            }
        }
        for id in settings.gemini_compatible.keys() {
            if providers.contains_key(id) {
                log::warn!(
                    "ignoring `gemini_compatible` provider `{id}`: another compatible provider with the same name exists"
                );
            } else {
                providers.insert(id.clone(), CompatibleProviderKind::Gemini);
            }
        }
        Self(providers)
    }
}

fn register_compatible_providers(
    registry: &mut LanguageModelRegistry,
    old: &CompatibleProviders,
    new: &CompatibleProviders,
    client: &Arc<Client>,
    credentials_provider: &Arc<dyn CredentialsProvider>,
    cx: &mut Context<LanguageModelRegistry>,
) {
    for (provider_id, old_kind) in &old.0 {
        if new.0.get(provider_id) != Some(old_kind) {
            registry.unregister_provider(LanguageModelProviderId::from(provider_id.clone()), cx);
        }
    }

    for (provider_id, kind) in &new.0 {
        if old.0.get(provider_id) != Some(kind) {
            match kind {
                CompatibleProviderKind::OpenAi => registry.register_provider(
                    ObservedProvider::new(
                        OpenAiCompatibleLanguageModelProvider::new(
                            provider_id.clone(),
                            ObservedHttpClient::new(client.http_client()),
                            credentials_provider.clone(),
                            cx,
                        ),
                        cx,
                    ),
                    cx,
                ),
                CompatibleProviderKind::Gemini => registry.register_provider(
                    ObservedProvider::new(
                        GeminiCompatibleLanguageModelProvider::new(
                            provider_id.clone(),
                            ObservedHttpClient::new(client.http_client()),
                            credentials_provider.clone(),
                            cx,
                        ),
                        cx,
                    ),
                    cx,
                ),
                CompatibleProviderKind::Anthropic => registry.register_provider(
                    ObservedProvider::new(
                        AnthropicCompatibleLanguageModelProvider::new(
                            provider_id.clone(),
                            ObservedHttpClient::new(client.http_client()),
                            credentials_provider.clone(),
                            cx,
                        ),
                        cx,
                    ),
                    cx,
                ),
            }
        }
    }

    // Keep existing compatible providers named `openai` under their original ID.
    if !new.0.contains_key(OPEN_AI_PROVIDER_ID.0.as_str())
        && registry.provider(&OPEN_AI_PROVIDER_ID).is_none()
    {
        registry.register_provider(
            ObservedProvider::new(
                OpenAiLanguageModelProvider::new(
                    ObservedHttpClient::new(client.http_client()),
                    credentials_provider.clone(),
                    cx,
                ),
                cx,
            ),
            cx,
        );
    }
}

fn register_builtin_api_providers(
    registry: &mut LanguageModelRegistry,
    compatible: &CompatibleProviders,
    client: &Client,
    credentials_provider: &Arc<dyn CredentialsProvider>,
    cx: &mut Context<LanguageModelRegistry>,
) {
    // A compatible provider configured before the built-in was restored keeps its ID.
    if !compatible.0.contains_key(DEEPSEEK_PROVIDER_ID.0.as_str())
        && registry.provider(&DEEPSEEK_PROVIDER_ID).is_none()
    {
        registry.register_provider(
            ObservedProvider::new(
                DeepSeekLanguageModelProvider::new(
                    ObservedHttpClient::new(client.http_client()),
                    credentials_provider.clone(),
                    cx,
                ),
                cx,
            ),
            cx,
        );
    }
    if !compatible.0.contains_key(OPENCODE_PROVIDER_ID.0.as_str())
        && registry.provider(&OPENCODE_PROVIDER_ID).is_none()
    {
        registry.register_provider(
            ObservedProvider::new(
                OpenCodeLanguageModelProvider::new(
                    client.http_client(),
                    credentials_provider.clone(),
                    cx,
                ),
                cx,
            ),
            cx,
        );
    }
}

fn register_language_model_providers(
    registry: &mut LanguageModelRegistry,
    client: Arc<Client>,
    credentials_provider: Arc<dyn CredentialsProvider>,
    cx: &mut Context<LanguageModelRegistry>,
) {
    registry.register_provider(
        ObservedProvider::new(
            OllamaLanguageModelProvider::new(
                ObservedHttpClient::new(client.http_client()),
                credentials_provider.clone(),
                cx,
            ),
            cx,
        ),
        cx,
    );
    registry.register_provider(
        ObservedProvider::new(
            LlamaCppLanguageModelProvider::new(
                ObservedHttpClient::new(client.http_client()),
                credentials_provider.clone(),
                cx,
            ),
            cx,
        ),
        cx,
    );
    registry.register_provider(
        ObservedProvider::new(
            OpenAiSubscribedProvider::new(
                ObservedHttpClient::new(client.http_client()),
                credentials_provider,
                cx,
            ),
            cx,
        ),
        cx,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use gpui::{AppContext as _, AsyncApp, BorrowAppContext as _};
    use http_client::FakeHttpClient;
    use language_model::IconOrSvg;
    use release_channel::AppVersion;
    use std::future::Future;
    use std::pin::Pin;
    use ui::IconName;

    struct FakeCredentialsProvider;

    impl CredentialsProvider for FakeCredentialsProvider {
        fn read_credentials<'a>(
            &'a self,
            _url: &'a str,
            _cx: &'a AsyncApp,
        ) -> Pin<Box<dyn Future<Output = Result<Option<(String, Vec<u8>)>>> + 'a>> {
            Box::pin(async { Ok(None) })
        }

        fn write_credentials<'a>(
            &'a self,
            _url: &'a str,
            _username: &'a str,
            _password: &'a [u8],
            _cx: &'a AsyncApp,
        ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
            Box::pin(async { Ok(()) })
        }

        fn delete_credentials<'a>(
            &'a self,
            _url: &'a str,
            _cx: &'a AsyncApp,
        ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
            Box::pin(async { Ok(()) })
        }
    }

    fn init_test(cx: &mut App) -> (Arc<Client>, Arc<dyn CredentialsProvider>) {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        cx.set_global(db::AppDatabase::test_new());
        let app_version = AppVersion::global(cx);
        release_channel::init_test(app_version, release_channel::ReleaseChannel::Dev, cx);
        ModelCallStore::init(cx);
        let client = Client::new(FakeHttpClient::with_404_response());
        (client, Arc::new(FakeCredentialsProvider))
    }

    fn update_compatible_provider_settings(
        openai: &[&str],
        anthropic: &[&str],
        cx: &mut App,
    ) -> CompatibleProviders {
        fn section(ids: &[&str]) -> serde_json::Value {
            ids.iter()
                .map(|id| {
                    (
                        id.to_string(),
                        serde_json::json!({
                            "api_url": "https://example.com",
                            "available_models": [],
                        }),
                    )
                })
                .collect::<serde_json::Map<String, serde_json::Value>>()
                .into()
        }

        let content = serde_json::json!({
            "language_models": {
                "openai_compatible": section(openai),
                "anthropic_compatible": section(anthropic),
            }
        })
        .to_string();
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(&content, cx)
                .expect("解析测试设置失败");
        });
        CompatibleProviders::from_settings(cx)
    }

    fn provider_icons(registry: &LanguageModelRegistry, id: &str) -> Vec<IconOrSvg> {
        registry
            .providers()
            .into_iter()
            .filter(|provider| provider.id().0.as_ref() == id)
            .map(|provider| provider.icon())
            .collect()
    }

    #[gpui::test]
    fn test_native_openai_provider_returns_after_removing_same_id_compatible_provider(cx: &mut App) {
        let (client, credentials_provider) = init_test(cx);
        let registry = cx.new(|_| LanguageModelRegistry::default());

        let compatible = update_compatible_provider_settings(&["openai"], &[], cx);
        registry.update(cx, |registry, cx| {
            register_compatible_providers(
                registry,
                &CompatibleProviders::default(),
                &compatible,
                &client,
                &credentials_provider,
                cx,
            );
        });
        assert_eq!(
            provider_icons(registry.read(cx), "openai"),
            vec![IconOrSvg::Icon(IconName::AiOpenAiCompat)],
        );

        let none = update_compatible_provider_settings(&[], &[], cx);
        registry.update(cx, |registry, cx| {
            register_compatible_providers(
                registry,
                &compatible,
                &none,
                &client,
                &credentials_provider,
                cx,
            );
        });
        let provider = registry
            .read(cx)
            .visible_providers()
            .into_iter()
            .find(|provider| provider.id() == OPEN_AI_PROVIDER_ID)
            .expect("应恢复内置 OpenAI API 提供商");
        assert_eq!(provider.icon(), IconOrSvg::Icon(IconName::AiOpenAi));
        assert!(!provider.is_added(cx));
        assert!(provider.provided_models(cx).is_empty());
    }

    #[gpui::test]
    fn test_compatible_provider_id_collision_resolves_when_one_entry_is_removed(cx: &mut App) {
        let (client, credentials_provider) = init_test(cx);
        let registry = cx.new(|_| LanguageModelRegistry::default());

        // The same provider name is configured in both `openai_compatible`
        // and `anthropic_compatible` settings sections; the OpenAI-compatible
        // entry wins the collision.
        let both = update_compatible_provider_settings(&["acme"], &["acme"], cx);
        registry.update(cx, |registry, cx| {
            register_compatible_providers(
                registry,
                &CompatibleProviders::default(),
                &both,
                &client,
                &credentials_provider,
                cx,
            );
        });
        assert_eq!(
            registry.read_with(cx, |registry, _| provider_icons(registry, "acme")),
            vec![IconOrSvg::Icon(IconName::AiOpenAiCompat)],
            "OpenAI 兼容提供者应赢得名称冲突"
        );

        // The user removes the `anthropic_compatible` entry; the remaining
        // `openai_compatible` entry must stay registered.
        let openai_only = update_compatible_provider_settings(&["acme"], &[], cx);
        registry.update(cx, |registry, cx| {
            register_compatible_providers(
                registry,
                &both,
                &openai_only,
                &client,
                &credentials_provider,
                cx,
            );
        });
        assert_eq!(
            registry.read_with(cx, |registry, _| provider_icons(registry, "acme")),
            vec![IconOrSvg::Icon(IconName::AiOpenAiCompat)],
            "为 `acme` 注册的提供者应为 OpenAI 兼容的提供者"
        );
    }

    #[gpui::test]
    fn test_compatible_provider_changes_kind_and_unregisters(cx: &mut App) {
        let (client, credentials_provider) = init_test(cx);
        let registry = cx.new(|_| LanguageModelRegistry::default());

        let both = update_compatible_provider_settings(&["acme"], &["acme"], cx);
        registry.update(cx, |registry, cx| {
            register_compatible_providers(
                registry,
                &CompatibleProviders::default(),
                &both,
                &client,
                &credentials_provider,
                cx,
            );
        });

        // Removing the `openai_compatible` entry hands the name over to the
        // remaining `anthropic_compatible` entry.
        let anthropic_only = update_compatible_provider_settings(&[], &["acme"], cx);
        registry.update(cx, |registry, cx| {
            register_compatible_providers(
                registry,
                &both,
                &anthropic_only,
                &client,
                &credentials_provider,
                cx,
            );
        });
        assert_eq!(
            registry.read_with(cx, |registry, _| provider_icons(registry, "acme")),
            vec![IconOrSvg::Icon(IconName::AiAnthropicCompat)],
            "移除 openai_compatible 条目后,应注册 anthropic_compatible 提供者"
        );

        // Removing the last entry unregisters the provider entirely.
        let none = update_compatible_provider_settings(&[], &[], cx);
        registry.update(cx, |registry, cx| {
            register_compatible_providers(
                registry,
                &anthropic_only,
                &none,
                &client,
                &credentials_provider,
                cx,
            );
        });
        assert_eq!(
            registry.read_with(cx, |registry, _| provider_icons(registry, "acme")),
            Vec::new(),
            "移除所有条目应注销提供者"
        );
    }
}
