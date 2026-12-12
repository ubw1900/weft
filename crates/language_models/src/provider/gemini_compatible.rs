use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, ensure};
use credentials_provider::CredentialsProvider;
use futures::{AsyncReadExt as _, FutureExt as _, StreamExt as _, future::BoxFuture};
use gpui::{App, AppContext as _, AsyncApp, Entity, SharedString, Task};
use http_client::{AsyncBody, CustomHeaders, HttpClient, Method, Request, Response, Url};
use language_model::{
    AuthenticateError, IconOrSvg, LanguageModel, LanguageModelClient, LanguageModelCompletionError,
    LanguageModelCompletionStream, LanguageModelEffortLevel, LanguageModelId, LanguageModelName,
    LanguageModelProvider, LanguageModelProviderId, LanguageModelProviderName,
    LanguageModelProviderState, LanguageModelRequest, LanguageModelToolChoiceSupport,
    ModelRateLimiters, ProviderSettingsView, SubPageProviderSettings, current_model_call,
    unavailable_error,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use settings::Settings;
use sha2::{Digest as _, Sha256};
use ui::IconName;

use super::{
    api_compatible::{
        ApiCompatibleProviderConfigurationView, ApiCompatibleProviderSettings,
        ApiCompatibleProviderState,
    },
    gemini_request::generate_body,
    gemini_response::{api_error, stream_events},
};

pub use settings::GeminiCompatibleAvailableModel as AvailableModel;
use settings::OpenAiReasoningEffort as Effort;

#[derive(Default, Clone, Debug, PartialEq)]
pub struct GeminiCompatibleSettings {
    pub api_url: String,
    pub api_key: Option<String>,
    pub available_models: Vec<AvailableModel>,
    pub custom_headers: CustomHeaders,
}

impl ApiCompatibleProviderSettings for GeminiCompatibleSettings {
    fn api_url(&self) -> &str {
        &self.api_url
    }

    fn api_key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }

    fn credential_key(provider_id: &str, api_url: &str) -> SharedString {
        let identity = format!("{}:{provider_id}{api_url}", provider_id.len());
        format!("weft:gemini-compatible:{:x}", Sha256::digest(identity)).into()
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GeminiModelInfo {
    #[serde(rename = "name", deserialize_with = "deserialize_model_id")]
    pub id: String,
    pub display_name: Option<String>,
    #[serde(alias = "maxInputTokens")]
    pub input_token_limit: Option<u64>,
    #[serde(alias = "maxOutputTokens")]
    pub output_token_limit: Option<u64>,
    #[serde(default, rename = "supportedGenerationMethods")]
    pub generation_methods: Vec<String>,
    #[serde(skip)]
    pub thinking_levels: Vec<Effort>,
}

impl GeminiModelInfo {
    pub fn supports_streaming_generation(&self) -> bool {
        self.generation_methods
            .iter()
            .any(|method| method == "streamGenerateContent")
    }
}

const THINKING_LEVELS: [Effort; 5] = [
    Effort::Low,
    Effort::Medium,
    Effort::High,
    Effort::XHigh,
    Effort::Max,
];

pub fn split_thinking_variant(id: &str) -> Option<(&str, Effort)> {
    let (base, suffix) = id.rsplit_once('-')?;
    if !base.starts_with("gemini-") || base.ends_with("-tiered") {
        return None;
    }
    THINKING_LEVELS
        .into_iter()
        .find(|level| level.value() == suffix)
        .map(|level| (base, level))
}

pub fn default_thinking_level(levels: &[Effort], configured: Option<&str>) -> Option<Effort> {
    configured
        .and_then(|configured| {
            levels
                .iter()
                .copied()
                .find(|level| level.value().eq_ignore_ascii_case(configured))
        })
        .or_else(|| levels.contains(&Effort::Medium).then_some(Effort::Medium))
        .or_else(|| levels.first().copied())
}

pub fn group_models(models: Vec<GeminiModelInfo>) -> Vec<GeminiModelInfo> {
    let mut groups = BTreeMap::<String, GeminiModelInfo>::new();
    for mut model in models
        .into_iter()
        .filter(GeminiModelInfo::supports_streaming_generation)
    {
        if let Some((base, effort)) = split_thinking_variant(&model.id) {
            model.id = base.to_owned();
            model.thinking_levels.push(effort);
            if let Some(display) = model.display_name.as_mut()
                && display.ends_with(')')
                && let Some((base, label)) = display[..display.len() - 1].rsplit_once(" (")
                && (label.eq_ignore_ascii_case(effort.value())
                    || (effort == Effort::XHigh && label.eq_ignore_ascii_case("extra high")))
            {
                *display = base.to_owned();
            }
        }
        match groups.entry(model.id.clone()) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(model);
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let group = entry.get_mut();
                if let Some(name) = model.display_name
                    && (model.thinking_levels.is_empty() || group.display_name.is_none())
                {
                    group.display_name = Some(name);
                }
                // A shared limit must also work when a smaller variant is selected.
                group.input_token_limit = group
                    .input_token_limit
                    .into_iter()
                    .chain(model.input_token_limit)
                    .min();
                group.output_token_limit = group
                    .output_token_limit
                    .into_iter()
                    .chain(model.output_token_limit)
                    .min();
                group.thinking_levels.extend(model.thinking_levels);
            }
        }
    }
    groups
        .into_values()
        .map(|mut model| {
            model.thinking_levels.sort_by_key(|level| *level as u8);
            model.thinking_levels.dedup();
            model
        })
        .collect()
}

fn deserialize_model_id<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let name = String::deserialize(deserializer)?;
    Ok(model_id(&name).to_owned())
}

pub fn model_id(name: &str) -> &str {
    name.strip_prefix("models/").unwrap_or(name)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelPage {
    #[serde(default)]
    models: Vec<GeminiModelInfo>,
    next_page_token: Option<String>,
}

fn model_url(api_url: &str, model: Option<&str>, action: Option<&str>) -> Result<Url> {
    let mut url = Url::parse(api_url).context("Gemini API 地址无效")?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "Gemini API 地址必须是无凭据、查询参数和片段的 HTTP(S) 地址"
    );
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| anyhow!("Gemini API 地址不能用作基础地址"))?;
        segments.pop_if_empty().push("models");
        if let Some(name) = model {
            let id = model_id(name);
            ensure!(
                !matches!(id, "" | "." | "..")
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-@".contains(&b)),
                "无效的 Gemini 模型 ID：{id}"
            );
            if let Some(action) = action {
                segments.push(&format!("{id}:{action}"));
            } else {
                segments.push(id);
            }
        }
    }
    Ok(url)
}

async fn send(
    client: &dyn HttpClient,
    url: Url,
    api_key: &str,
    headers: &CustomHeaders,
    session: Option<&str>,
    body: Option<Map<String, Value>>,
    sse: bool,
    provider: &LanguageModelProviderName,
) -> Result<Response<AsyncBody>, LanguageModelCompletionError> {
    let mut builder = Request::builder()
        .method(if body.is_some() {
            Method::POST
        } else {
            Method::GET
        })
        .uri(url.as_str())
        .header("x-goog-api-key", api_key)
        .header(
            "accept",
            if sse {
                "text/event-stream"
            } else {
                "application/json"
            },
        );
    if let Some(headers_map) = builder.headers_mut() {
        for (name, value) in headers.iter() {
            if matches!(
                name.as_str(),
                "authorization" | "x-goog-api-key" | "accept" | "content-type"
            ) || (session.is_some()
                && matches!(name.as_str(), "x-session-id" | "x-http-session-id"))
            {
                continue;
            }
            headers_map.append(name.clone(), value.clone());
        }
    }
    if let Some(session) = session {
        builder = builder.header("x-session-id", session);
    }
    let body = if let Some(body) = body {
        builder = builder.header("content-type", "application/json");
        serde_json::to_vec(&body)
            .map_err(|error| LanguageModelCompletionError::SerializeRequest {
                provider: provider.clone(),
                error,
            })?
            .into()
    } else {
        AsyncBody::empty()
    };
    let request =
        builder
            .body(body)
            .map_err(|error| LanguageModelCompletionError::BuildRequestBody {
                provider: provider.clone(),
                error,
            })?;
    let mut response =
        client
            .send(request)
            .await
            .map_err(|error| LanguageModelCompletionError::HttpSend {
                provider: provider.clone(),
                host: url.host_str().unwrap_or_default().to_owned(),
                error,
            })?;
    if !response.status().is_success() {
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok())
            .map(Duration::from_secs);
        let status = response.status();
        let mut body = String::new();
        response
            .body_mut()
            .read_to_string(&mut body)
            .await
            .map_err(|error| LanguageModelCompletionError::ApiReadResponseError {
                provider: provider.clone(),
                error,
            })?;
        return Err(api_error(
            provider.clone(),
            Some(status),
            retry_after,
            &body,
        ));
    }
    Ok(response)
}

async fn read_json<T: DeserializeOwned>(
    mut response: Response<AsyncBody>,
    provider: &LanguageModelProviderName,
) -> Result<T, LanguageModelCompletionError> {
    let mut body = String::new();
    response
        .body_mut()
        .read_to_string(&mut body)
        .await
        .map_err(|error| LanguageModelCompletionError::ApiReadResponseError {
            provider: provider.clone(),
            error,
        })?;
    let deserialize_error = |error| LanguageModelCompletionError::DeserializeResponse {
        provider: provider.clone(),
        error,
    };
    let value: Value = serde_json::from_str(&body).map_err(deserialize_error)?;
    if value.get("error").is_some() {
        return Err(api_error(provider.clone(), None, None, &body));
    }
    serde_json::from_value(value).map_err(deserialize_error)
}

async fn get_json<T: DeserializeOwned>(
    client: &dyn HttpClient,
    url: Url,
    api_key: &str,
    headers: &CustomHeaders,
) -> Result<T> {
    let provider = LanguageModelProviderName::from("Gemini".to_owned());
    let response = send(client, url, api_key, headers, None, None, false, &provider).await?;
    Ok(read_json(response, &provider).await?)
}

pub async fn list_models(
    client: &dyn HttpClient,
    api_url: &str,
    api_key: &str,
    headers: &CustomHeaders,
) -> Result<Vec<GeminiModelInfo>> {
    let mut models = Vec::new();
    let mut token: Option<String> = None;
    let mut seen = HashSet::new();
    loop {
        let mut url = model_url(api_url, None, None)?;
        if let Some(token) = &token {
            url.query_pairs_mut().append_pair("pageToken", token);
        }
        let page: ModelPage = get_json(client, url, api_key, headers).await?;
        models.extend(page.models);
        match page.next_page_token.filter(|token| !token.is_empty()) {
            Some(next) if seen.insert(next.clone()) => token = Some(next),
            Some(_) => return Err(anyhow!("Gemini 模型目录返回了重复的分页游标")),
            None => return Ok(models),
        }
    }
}

pub async fn get_model(
    client: &dyn HttpClient,
    api_url: &str,
    api_key: &str,
    headers: &CustomHeaders,
    model: &str,
) -> Result<GeminiModelInfo> {
    get_json(
        client,
        model_url(api_url, Some(model), None)?,
        api_key,
        headers,
    )
    .await
}

pub(super) struct ReplaySource {
    pub provider_id: String,
    pub api_url: String,
    pub model_id: String,
}

struct PreparedRequest {
    source: ReplaySource,
    wire_model_id: String,
    body: Map<String, Value>,
    api_key: Arc<str>,
    headers: CustomHeaders,
}

pub type State = ApiCompatibleProviderState<GeminiCompatibleSettings>;

pub struct GeminiCompatibleLanguageModelProvider {
    id: LanguageModelProviderId,
    name: LanguageModelProviderName,
    http_client: Arc<dyn HttpClient>,
    state: Entity<State>,
    request_limiters: ModelRateLimiters,
}

impl GeminiCompatibleLanguageModelProvider {
    pub fn new(
        id: Arc<str>,
        http_client: Arc<dyn HttpClient>,
        credentials_provider: Arc<dyn CredentialsProvider>,
        cx: &mut App,
    ) -> Self {
        let state = State::new(
            id.clone(),
            credentials_provider,
            |id, cx| {
                crate::AllLanguageModelSettings::get_global(cx)
                    .gemini_compatible
                    .get(id)
            },
            cx,
        );
        Self {
            id: id.clone().into(),
            name: id.into(),
            http_client,
            state,
            request_limiters: ModelRateLimiters::default(),
        }
    }

    fn create_model(&self, config: &AvailableModel) -> LanguageModel {
        let id = model_id(&config.name);
        let default_effort =
            default_thinking_level(&config.thinking_levels, config.thinking_level.as_deref());
        LanguageModel {
            supports_tools: true,
            supports_images: true,
            tool_choice_support: LanguageModelToolChoiceSupport::ALL,
            supports_thinking: default_effort.is_some()
                || config.thinking_level.is_some()
                || config
                    .generation_config
                    .as_ref()
                    .is_some_and(|config| config.get("thinkingConfig").is_some()),
            supported_effort_levels: config
                .thinking_levels
                .iter()
                .map(|effort| LanguageModelEffortLevel {
                    name: effort.label().into(),
                    value: effort.value().into(),
                    is_default: Some(*effort) == default_effort,
                    supports_disabling_thinking: None,
                })
                .collect(),
            max_output_tokens: config.max_output_tokens,
            ..LanguageModel::new(
                LanguageModelId::from(id.to_owned()),
                LanguageModelName::from(config.display_name.as_deref().unwrap_or(id).to_owned()),
                self.id.clone(),
                self.name.clone(),
                config.max_tokens,
            )
        }
    }

    fn prepare(
        &self,
        model: &LanguageModel,
        request: &LanguageModelRequest,
        cx: &App,
    ) -> Result<PreparedRequest, LanguageModelCompletionError> {
        let state = self.state.read(cx);
        let api_key = state
            .api_key()
            .ok_or_else(|| LanguageModelCompletionError::NoApiKey {
                provider: self.name.clone(),
            })?;
        let config = state
            .settings
            .available_models
            .iter()
            .find(|config| model_id(&config.name) == model.id.0.as_ref())
            .ok_or_else(|| unavailable_error(model))?;
        let source = ReplaySource {
            provider_id: self.id.0.to_string(),
            api_url: state
                .settings
                .api_url
                .trim()
                .trim_end_matches('/')
                .to_owned(),
            model_id: model.id.0.to_string(),
        };
        let selected_effort = request.thinking_effort.as_deref().filter(|requested| {
            config
                .thinking_levels
                .iter()
                .any(|effort| effort.value() == *requested)
        });
        let effort = default_thinking_level(
            &config.thinking_levels,
            selected_effort.or(config.thinking_level.as_deref()),
        );
        let wire_model_id = effort.map_or_else(
            || source.model_id.clone(),
            |effort| format!("{}-{}", source.model_id, effort.value()),
        );
        Ok(PreparedRequest {
            body: generate_body(request, config, &source)?,
            source,
            wire_model_id,
            api_key,
            headers: state.settings.custom_headers.clone(),
        })
    }
}

impl LanguageModelProviderState for GeminiCompatibleLanguageModelProvider {
    type ObservableEntity = State;

    fn observable_entity(&self) -> Option<Entity<Self::ObservableEntity>> {
        Some(self.state.clone())
    }
}

impl LanguageModelProvider for GeminiCompatibleLanguageModelProvider {
    fn id(&self) -> LanguageModelProviderId {
        self.id.clone()
    }

    fn name(&self) -> LanguageModelProviderName {
        self.name.clone()
    }

    fn icon(&self) -> IconOrSvg {
        IconOrSvg::Icon(IconName::AiGemini)
    }

    fn default_model(&self, cx: &App) -> Option<LanguageModel> {
        self.state
            .read(cx)
            .settings
            .available_models
            .first()
            .map(|model| self.create_model(model))
    }

    fn default_fast_model(&self, _cx: &App) -> Option<LanguageModel> {
        None
    }

    fn provided_models(&self, cx: &App) -> Vec<LanguageModel> {
        self.state
            .read(cx)
            .settings
            .available_models
            .iter()
            .map(|model| self.create_model(model))
            .collect()
    }

    fn is_authenticated(&self, cx: &App) -> bool {
        self.state.read(cx).is_authenticated()
    }

    fn authenticate(&self, cx: &mut App) -> Task<Result<(), AuthenticateError>> {
        self.state.update(cx, |state, cx| state.authenticate(cx))
    }

    fn set_api_key(&self, api_key: Option<String>, cx: &mut App) -> Task<Result<()>> {
        self.state
            .update(cx, |state, cx| state.set_api_key(api_key, cx))
    }

    fn settings_view(&self, _cx: &mut App) -> Option<ProviderSettingsView> {
        let state = self.state.clone();
        Some(ProviderSettingsView::SubPage(SubPageProviderSettings::new(
            move |window, cx| {
                cx.new(|cx| {
                    ApiCompatibleProviderConfigurationView::new(
                        state.clone(),
                        "Gemini",
                        "Client Key",
                        window,
                        cx,
                    )
                })
                .into()
            },
        )))
    }
}

impl LanguageModelClient for GeminiCompatibleLanguageModelProvider {
    fn stream_completion(
        &self,
        model: &LanguageModel,
        request: LanguageModelRequest,
        cx: &AsyncApp,
    ) -> BoxFuture<'static, Result<LanguageModelCompletionStream, LanguageModelCompletionError>>
    {
        let prepared = cx.update(|cx| self.prepare(model, &request, cx));
        if let Ok(prepared) = &prepared
            && let Some(call) = current_model_call()
        {
            let effort = prepared
                .body
                .get("generationConfig")
                .and_then(|config| config.get("thinkingConfig"))
                .and_then(|thinking| {
                    thinking
                        .get("thinkingLevel")
                        .or_else(|| thinking.get("thinking_level"))
                })
                .and_then(Value::as_str)
                .map(str::to_ascii_lowercase)
                .or_else(|| {
                    split_thinking_variant(&prepared.wire_model_id)
                        .map(|(_, effort)| effort.value().to_owned())
                });
            call.record_thinking_effort(effort);
        }
        let session = request.thread_id;
        let provider = self.name.clone();
        let client = self.http_client.clone();
        let limiter = self.request_limiters.for_model(&model.id);
        let executor = cx.background_executor().clone();
        let future = limiter.stream(async move {
            let PreparedRequest {
                source,
                wire_model_id,
                body,
                api_key,
                headers,
            } = prepared?;
            let mut url = model_url(
                &source.api_url,
                Some(&wire_model_id),
                Some("streamGenerateContent"),
            )?;
            url.query_pairs_mut().append_pair("alt", "sse");
            let response = send(
                client.as_ref(),
                url,
                &api_key,
                &headers,
                session.as_deref(),
                Some(body),
                true,
                &provider,
            )
            .await?;
            Ok(language_model::stream_in_background(
                stream_events(response.into_body(), source, provider),
                executor,
            ))
        });
        async move { Ok(future.await?.boxed()) }.boxed()
    }

    fn count_input_tokens(
        &self,
        model: &LanguageModel,
        request: LanguageModelRequest,
        cx: &AsyncApp,
    ) -> BoxFuture<'static, Result<Option<u64>, LanguageModelCompletionError>> {
        let prepared = cx.update(|cx| self.prepare(model, &request, cx));
        let provider = self.name.clone();
        let client = self.http_client.clone();
        async move {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct Count {
                total_tokens: u64,
            }

            let PreparedRequest {
                source,
                wire_model_id,
                mut body,
                api_key,
                headers,
            } = prepared?;
            let url = model_url(&source.api_url, Some(&wire_model_id), Some("countTokens"))?;
            body.insert("model".into(), json!(format!("models/{wire_model_id}")));
            let envelope = Map::from_iter([("generateContentRequest".into(), Value::Object(body))]);
            let response = send(
                client.as_ref(),
                url,
                &api_key,
                &headers,
                None,
                Some(envelope),
                false,
                &provider,
            )
            .await?;
            let count: Count = read_json(response, &provider).await?;
            Ok(Some(count.total_tokens))
        }
        .boxed()
    }

    fn api_key(&self, _model: &LanguageModel, cx: &App) -> Option<String> {
        self.state.read(cx).api_key().map(|key| key.to_string())
    }
}
