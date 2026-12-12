use std::sync::Arc;

use collections::HashMap;
use settings::RegisterSetting;

use crate::provider::{
    anthropic_compatible::AnthropicCompatibleSettings, deepseek::DeepSeekSettings,
    gemini_compatible::GeminiCompatibleSettings, llama_cpp::LlamaCppSettings,
    ollama::OllamaSettings, open_ai::OpenAiSettings, open_ai_compatible::OpenAiCompatibleSettings,
    opencode, opencode::OpenCodeSettings, resolve_custom_headers,
};

#[derive(Debug, RegisterSetting)]
pub struct AllLanguageModelSettings {
    pub anthropic_compatible: HashMap<Arc<str>, AnthropicCompatibleSettings>,
    pub deepseek: DeepSeekSettings,
    pub gemini_compatible: HashMap<Arc<str>, GeminiCompatibleSettings>,
    pub llama_cpp: LlamaCppSettings,
    pub ollama: OllamaSettings,
    pub openai: OpenAiSettings,
    pub openai_compatible: HashMap<Arc<str>, OpenAiCompatibleSettings>,
    pub opencode: OpenCodeSettings,
    pub request_monitor: RequestMonitorSettings,
}

#[derive(Debug)]
pub struct RequestMonitorSettings {
    /// Whether model calls also keep their full request and streamed response.
    pub detailed: bool,
}

fn custom_headers_from(
    provider_name: &str,
    raw: Option<HashMap<String, String>>,
    reserved: &[&str],
) -> http_client::CustomHeaders {
    raw.as_ref()
        .filter(|map| !map.is_empty())
        .map(|map| resolve_custom_headers(provider_name, map, reserved))
        .unwrap_or_default()
}

impl settings::Settings for AllLanguageModelSettings {
    const PRESERVED_KEYS: Option<&'static [&'static str]> = Some(&["version"]);

    fn from_settings(content: &settings::SettingsContent) -> Self {
        let language_models = content.language_models.clone().unwrap();
        let anthropic_compatible = language_models.anthropic_compatible.unwrap();
        let deepseek = language_models.deepseek.unwrap_or_default();
        let llama_cpp = language_models.llama_cpp.unwrap();
        let ollama = language_models.ollama.unwrap();
        let openai_compatible = language_models.openai_compatible.unwrap();
        let opencode = language_models.opencode.unwrap_or_default();
        let request_monitor = language_models.request_monitor.unwrap();
        Self {
            anthropic_compatible: anthropic_compatible
                .into_iter()
                .map(|(key, value)| {
                    let provider_label = format!("Anthropic 兼容 ({key})");
                    (
                        key,
                        AnthropicCompatibleSettings {
                            api_url: value.api_url,
                            api_key: value.api_key,
                            available_models: value.available_models,
                            custom_headers: custom_headers_from(
                                &provider_label,
                                value.custom_headers,
                                &["X-Api-Key", "Anthropic-Version", "Anthropic-Beta"],
                            ),
                        },
                    )
                })
                .collect(),
            gemini_compatible: language_models
                .gemini_compatible
                .unwrap_or_default()
                .into_iter()
                .map(|(key, value)| {
                    let provider_label = format!("Gemini 兼容 ({key})");
                    (
                        key,
                        GeminiCompatibleSettings {
                            api_url: value.api_url,
                            api_key: value.api_key,
                            available_models: value.available_models,
                            custom_headers: custom_headers_from(
                                &provider_label,
                                value.custom_headers,
                                &["X-Goog-Api-Key"],
                            ),
                        },
                    )
                })
                .collect(),
            deepseek: DeepSeekSettings {
                api_url: deepseek.api_url.unwrap_or_default(),
                available_models: deepseek.available_models.unwrap_or_default(),
                custom_headers: custom_headers_from("DeepSeek", deepseek.custom_headers, &[]),
            },
            llama_cpp: LlamaCppSettings {
                enabled: llama_cpp.enabled.unwrap_or(false),
                api_url: llama_cpp.api_url.unwrap(),
                auto_discover: llama_cpp.auto_discover.unwrap_or(true),
                available_models: llama_cpp.available_models.unwrap_or_default(),
                context_window: llama_cpp.context_window,
                custom_headers: custom_headers_from("llama.cpp", llama_cpp.custom_headers, &[]),
            },
            ollama: OllamaSettings {
                enabled: ollama.enabled.unwrap_or(false),
                api_url: ollama.api_url.unwrap(),
                auto_discover: ollama.auto_discover.unwrap_or(true),
                available_models: ollama.available_models.unwrap_or_default(),
                context_window: ollama.context_window,
                custom_headers: custom_headers_from("Ollama", ollama.custom_headers, &[]),
            },
            openai: language_models
                .openai
                .map(|openai| OpenAiSettings {
                    api_url: openai.api_url.unwrap_or_default(),
                    available_models: openai.available_models.unwrap_or_default(),
                    custom_headers: custom_headers_from("OpenAI", openai.custom_headers, &[]),
                })
                .unwrap_or_default(),
            openai_compatible: openai_compatible
                .into_iter()
                .map(|(key, value)| {
                    let provider_label = format!("OpenAI 兼容 ({key})");
                    (
                        key,
                        OpenAiCompatibleSettings {
                            api_url: value.api_url,
                            api_key: value.api_key,
                            available_models: value.available_models,
                            custom_headers: custom_headers_from(
                                &provider_label,
                                value.custom_headers,
                                &[],
                            ),
                        },
                    )
                })
                .collect(),
            opencode: OpenCodeSettings {
                api_url: opencode.api_url.unwrap_or_default(),
                available_models: opencode.available_models.unwrap_or_default(),
                custom_headers: custom_headers_from(
                    "OpenCode",
                    opencode.custom_headers,
                    opencode::RESERVED_HEADER_NAMES,
                ),
                show_zen_models: opencode.show_zen_models.unwrap_or(true),
                show_go_models: opencode.show_go_models.unwrap_or(true),
            },
            request_monitor: RequestMonitorSettings {
                detailed: request_monitor.detailed.unwrap(),
            },
        }
    }
}
