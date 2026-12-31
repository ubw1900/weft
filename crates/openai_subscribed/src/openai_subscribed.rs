use anyhow::{Context as _, Result, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use credentials_provider::CredentialsProvider;
use db::kvp::KeyValueStore;
use futures::{FutureExt, StreamExt, future::BoxFuture, future::Shared};
use gpui::{App, AppContext as _, AsyncApp, Context, Entity, SharedString, Task, WeakEntity};
use gpui_util::ResultExt as _;
use http_client::{
    AsyncBody, CustomHeaders, HttpClient, Method, Request as HttpRequest, RequestBuilderExt as _,
    http::{HeaderName, HeaderValue},
};
use language_model::quota::{ProviderQuota, QuotaBucket, QuotaGroup, QuotaWindow};
use language_model::{
    CompactionResult, LanguageModel, LanguageModelCompletionError, LanguageModelCompletionEvent,
    LanguageModelCompletionStream, LanguageModelEffortLevel, LanguageModelId, LanguageModelName,
    LanguageModelProviderId, LanguageModelProviderName, LanguageModelRequest,
    LanguageModelToolChoiceSupport, PromptCompactionStrategy, RateLimiter, Speed, current_model_call,
    scope_model_call,
};
use open_ai::{
    ReasoningEffort,
    responses::{ResponseInputItem, stream_response},
};
use rand::RngCore as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::form_urlencoded;

use open_ai::completion::{OpenAiResponseEventMapper, into_open_ai_response};

pub const PROVIDER_ID: LanguageModelProviderId = LanguageModelProviderId::new("openai-subscribed");
pub const PROVIDER_NAME: LanguageModelProviderName =
    LanguageModelProviderName::new("ChatGPT 订阅");

const CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
const OPENAI_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const OPENAI_AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

const CREDENTIALS_KEY: &str = "https://chatgpt.com/backend-api/codex";
const MODEL_CATALOG_CACHE_NAMESPACE: &str = "openai-subscribed-model-catalog-v1";
const TOKEN_REFRESH_BUFFER_MS: u64 = Duration::from_mins(5).as_millis() as u64;
/// Client compatibility version sent to the ChatGPT model catalog.
///
/// The backend compares this value with each model's `minimal_client_version`.
const MODEL_CATALOG_CLIENT_VERSION: &str = "0.999.0";
/// How long credential loading and sign-in wait for model discovery before
/// continuing with the models known so far.
///
/// Model discovery is startup-critical, so this matches the 5s bound Codex uses.
const MODEL_CATALOG_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
/// The authenticated catalog can take tens of seconds to respond, so the request
/// keeps running in the background well past [`MODEL_CATALOG_WAIT_TIMEOUT`].
const MODEL_CATALOG_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const MODEL_CATALOG_INITIAL_RETRY_DELAY: Duration = Duration::from_secs(1);
const MODEL_CATALOG_MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

#[derive(Debug)]
struct RetryableModelCatalogError;

impl std::fmt::Display for RetryableModelCatalogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("failed to request ChatGPT models")
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct CodexCredentials {
    access_token: String,
    refresh_token: String,
    expires_at_ms: u64,
    account_id: Option<String>,
    email: Option<String>,
}

impl CodexCredentials {
    fn is_expired(&self) -> bool {
        let now = now_ms();
        now + TOKEN_REFRESH_BUFFER_MS >= self.expires_at_ms
    }

    fn model_catalog_cache_key(&self) -> Option<String> {
        let account_id = self.account_id.as_deref().unwrap_or_default();
        let email = self.email.as_deref().unwrap_or_default();
        if account_id.is_empty() && email.is_empty() {
            return None;
        }
        let identity = format!("{account_id}\0{email}");
        Some(URL_SAFE_NO_PAD.encode(Sha256::digest(identity.as_bytes())))
    }
}

enum SignInState {
    Idle,
    Authorizing(Task<Result<()>>),
    PersistingCredentials { _task: Task<Result<()>> },
}

pub struct State {
    credentials: Option<CodexCredentials>,
    quota: Option<Entity<ProviderQuota>>,
    sign_in_state: SignInState,
    refresh_task: Option<Shared<Task<Result<CodexCredentials, Arc<anyhow::Error>>>>>,
    load_task: Option<Shared<Task<Result<(), Arc<anyhow::Error>>>>>,
    credentials_provider: Arc<dyn CredentialsProvider>,
    http_client: Arc<dyn HttpClient>,
    client_version: SharedString,
    available_models: Vec<ChatGptModel>,
    auth_generation: u64,
    model_catalog_generation: u64,
    is_refreshing_model_catalog: bool,
    last_auth_error: Option<SharedString>,
    last_model_catalog_error: Option<SharedString>,
}

#[derive(Debug)]
enum RefreshError {
    Fatal(anyhow::Error),
    Transient(anyhow::Error),
}

impl std::fmt::Display for RefreshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RefreshError::Fatal(e) => write!(f, "{e}"),
            RefreshError::Transient(e) => write!(f, "{e}"),
        }
    }
}

impl State {
    /// Creates state and starts loading persisted credentials.
    ///
    /// Model discovery requests the ungated account catalog because host
    /// application versions are unrelated to Codex CLI compatibility versions.
    ///
    /// [`State::load_task`] resolves once the load finishes.
    pub fn new(
        http_client: Arc<dyn HttpClient>,
        credentials_provider: Arc<dyn CredentialsProvider>,
        cx: &mut Context<Self>,
    ) -> Self {
        let load_task = cx
            .spawn({
                let credentials_provider = credentials_provider.clone();
                async move |this, cx| {
                    let result = language_model::read_credentials(
                        credentials_provider.as_ref(),
                        CREDENTIALS_KEY,
                        cx,
                    )
                    .await;
                    let refresh_models_task = this.update(cx, |state, cx| {
                        if state.auth_generation != 0 {
                            return None;
                        }
                        match result {
                            Ok(Some((_, bytes))) => {
                                match serde_json::from_slice::<CodexCredentials>(&bytes) {
                                    Ok(credentials) => {
                                        return state.set_credentials_and_refresh_catalog(
                                            credentials, cx,
                                        );
                                    }
                                    Err(error) => {
                                        log::warn!(
                                            "无法反序列化 ChatGPT 订阅凭据:{error}"
                                        );
                                    }
                                }
                            }
                            Ok(None) => {}
                            Err(error) => {
                                log::error!(
                                    "无法加载 ChatGPT 订阅凭据:{error:#}"
                                );
                            }
                        }
                        None
                    })?;
                    if let Some(refresh_models_task) = refresh_models_task {
                        wait_for_model_catalog(refresh_models_task, cx).await;
                    }
                    this.update(cx, |state, cx| {
                        state.load_task = None;
                        cx.notify();
                    })?;
                    Ok::<(), Arc<anyhow::Error>>(())
                }
            })
            .shared();

        Self {
            credentials: None,
            quota: None,
            sign_in_state: SignInState::Idle,
            refresh_task: None,
            load_task: Some(load_task),
            credentials_provider,
            http_client,
            client_version: MODEL_CATALOG_CLIENT_VERSION.into(),
            available_models: ChatGptModel::all(),
            auth_generation: 0,
            model_catalog_generation: 0,
            is_refreshing_model_catalog: false,
            last_auth_error: None,
            last_model_catalog_error: None,
        }
    }

    pub fn is_authenticated(&self) -> bool {
        self.credentials.is_some()
    }

    pub fn quota(&self) -> Option<Entity<ProviderQuota>> {
        self.quota.clone()
    }

    pub fn email(&self) -> Option<&str> {
        self.credentials.as_ref().and_then(|c| c.email.as_deref())
    }

    pub fn is_signing_in(&self) -> bool {
        !matches!(self.sign_in_state, SignInState::Idle)
    }

    pub fn is_sign_in_cancellable(&self) -> bool {
        matches!(self.sign_in_state, SignInState::Authorizing(_))
    }

    fn begin_persisting_credentials(&mut self, cx: &mut Context<Self>) {
        let sign_in_state = std::mem::replace(&mut self.sign_in_state, SignInState::Idle);
        self.sign_in_state = match sign_in_state {
            SignInState::Authorizing(task) => {
                cx.notify();
                SignInState::PersistingCredentials { _task: task }
            }
            sign_in_state => sign_in_state,
        };
    }

    pub fn last_auth_error(&self) -> Option<SharedString> {
        self.last_auth_error.clone()
    }

    pub fn is_refreshing_model_catalog(&self) -> bool {
        self.is_refreshing_model_catalog
    }

    pub fn model_catalog_error(&self) -> Option<SharedString> {
        self.last_model_catalog_error.clone()
    }

    pub fn available_models(&self) -> &[ChatGptModel] {
        &self.available_models
    }

    pub fn default_model(&self) -> Option<ChatGptModel> {
        self.available_models.first().cloned()
    }

    pub fn default_fast_model(&self) -> Option<ChatGptModel> {
        self.available_models
            .iter()
            .find(|model| model.id() == "gpt-5.6-luna")
            .cloned()
    }

    /// The in-flight task loading persisted credentials, or `None` once the
    /// initial load has finished.
    pub fn load_task(&self) -> Option<Shared<Task<Result<(), Arc<anyhow::Error>>>>> {
        self.load_task.clone()
    }

    fn set_credentials_and_refresh_catalog(
        &mut self,
        credentials: CodexCredentials,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<(), Arc<anyhow::Error>>>> {
        self.auth_generation = self.auth_generation.wrapping_add(1);
        self.last_auth_error = None;
        self.reset_model_catalog();
        let cache_key = credentials.model_catalog_cache_key();
        self.credentials = Some(credentials);
        let state = cx.weak_entity();
        let generation = self.auth_generation;
        let fetch = move |cx: &mut App| {
            let state = state.clone();
            cx.spawn(async move |cx| {
                let http_client = state
                    .read_with(cx, |state, _| {
                        (state.auth_generation == generation).then(|| state.http_client.clone())
                    })?
                    .context("ChatGPT 登录状态已变化")?;
                let credentials = get_fresh_credentials(&state, &http_client, cx)
                    .await
                    .map_err(|error| anyhow!("{error}"))?;
                let timeout = cx.background_executor().timer(Duration::from_secs(15));
                futures::select! {
                    result = fetch_quota(http_client.as_ref(), &credentials).fuse() => result,
                    () = timeout.fuse() => Err(anyhow!("ChatGPT 配额查询超时")),
                }
            })
        };
        self.quota = Some(cx.new(|_| ProviderQuota::new(fetch)));

        if let Some(cache_key) = cache_key {
            let cached_models = KeyValueStore::global(cx)
                .scoped(MODEL_CATALOG_CACHE_NAMESPACE)
                .read(&cache_key)
                .and_then(|entry| {
                    entry
                        .map(|value| serde_json::from_str::<Vec<ChatGptModel>>(&value))
                        .transpose()
                        .map_err(Into::into)
                })
                .context("无法读取 ChatGPT 模型缓存")
                .log_err()
                .flatten();
            if let Some(models) = cached_models.filter(|models| !models.is_empty()) {
                self.available_models = models;
                self.refresh_models(cx);
                return None;
            }
        }

        Some(self.refresh_model_catalog(cx))
    }

    pub fn refresh_models(&mut self, cx: &mut Context<Self>) {
        if self.is_authenticated() && !self.is_refreshing_model_catalog {
            let refresh = self.refresh_model_catalog(cx);
            cx.spawn(async move |_, _| log_model_catalog_error(refresh.await))
                .detach();
        }
    }

    fn refresh_model_catalog(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), Arc<anyhow::Error>>> {
        self.model_catalog_generation = self.model_catalog_generation.wrapping_add(1);
        self.is_refreshing_model_catalog = true;
        self.last_model_catalog_error = None;
        cx.notify();

        let model_catalog_generation = self.model_catalog_generation;
        let http_client = self.http_client.clone();
        let client_version = self.client_version.clone();

        cx.spawn(async move |this, cx| {
            let mut retry_delay = MODEL_CATALOG_INITIAL_RETRY_DELAY;
            while this
                .read_with(&*cx, |state, _| {
                    state.model_catalog_generation == model_catalog_generation
                })
                .map_err(Arc::new)?
            {
                let result = async {
                    let credentials = get_fresh_credentials(&this, &http_client, cx)
                        .await
                        .map_err(|error| anyhow!("{error}"))?;
                    let request =
                        list_models(http_client.as_ref(), &credentials, client_version.as_ref());
                    let timeout = cx
                        .background_executor()
                        .timer(MODEL_CATALOG_REQUEST_TIMEOUT);
                    futures::select! {
                        result = request.fuse() => result,
                        () = timeout.fuse() => Err(anyhow!(
                            "ChatGPT models request timed out after {MODEL_CATALOG_REQUEST_TIMEOUT:?}"
                        ).context(RetryableModelCatalogError)),
                    }
                }
                .await;

                let error = match result {
                    Ok(models) => {
                        return this
                            .update(cx, |state, cx| {
                                if state.model_catalog_generation == model_catalog_generation {
                                    state.available_models = models;
                                    state.last_model_catalog_error = None;
                                    cx.notify();
                                }
                            })
                            .map_err(Arc::new);
                    }
                    Err(error) => error,
                };

                this.update(cx, |state, cx| {
                    if state.model_catalog_generation == model_catalog_generation {
                        let message = format!("Failed to load models: {error:#}");
                        if state.last_model_catalog_error.as_deref() != Some(message.as_str()) {
                            state.last_model_catalog_error = Some(message.into());
                            cx.notify();
                        }
                    }
                })
                .map_err(Arc::new)?;

                if !error.is::<RetryableModelCatalogError>() {
                    return Err(Arc::new(error));
                }

                cx.background_executor().timer(retry_delay).await;
                retry_delay = (retry_delay * 2).min(MODEL_CATALOG_MAX_RETRY_DELAY);
            }

            Ok(())
        })
    }

    fn reset_model_catalog(&mut self) {
        self.model_catalog_generation = self.model_catalog_generation.wrapping_add(1);
        self.available_models = ChatGptModel::all();
        self.is_refreshing_model_catalog = false;
        self.last_model_catalog_error = None;
    }

    /// Starts the browser-based OAuth sign-in flow. No-op while a sign-in is
    /// already in progress; observe the entity to react to the outcome.
    pub fn sign_in(&mut self, cx: &mut Context<Self>) {
        if self.is_signing_in() {
            return;
        }

        let http_client = self.http_client.clone();
        let task = cx.spawn(async move |this, cx| {
            match do_oauth_flow(http_client, cx).await {
                Ok(creds) => {
                    this.update(cx, |state, cx| {
                        state.begin_persisting_credentials(cx);
                    })?;

                    let persist_result = async {
                        let credentials_provider =
                            this.read_with(cx, |state, _| state.credentials_provider.clone())?;
                        let json = serde_json::to_vec(&creds)?;
                        credentials_provider
                            .write_credentials(CREDENTIALS_KEY, "Bearer", &json, cx)
                            .await?;
                        anyhow::Ok(())
                    }
                    .await;

                    match persist_result {
                        Ok(()) => {
                            let refresh_models_task = this.update(cx, |state, cx| {
                                state.set_credentials_and_refresh_catalog(creds, cx)
                            })?;
                            if let Some(refresh_models_task) = refresh_models_task {
                                wait_for_model_catalog(refresh_models_task, cx).await;
                            }
                            this.update(cx, |state, cx| {
                                state.sign_in_state = SignInState::Idle;
                                cx.notify();
                            })?;
                        }
                        Err(err) => {
                            log::error!(
                                "ChatGPT 订阅登录无法持久化凭据:{err:?}"
                            );
                            this.update(cx, |state, cx| {
                                state.sign_in_state = SignInState::Idle;
                                state.last_auth_error =
                                    Some("无法保存凭据,请重试。".into());
                                cx.notify();
                            })
                            .log_err();
                        }
                    }
                }
                Err(err) => {
                    log::error!("ChatGPT 订阅登录失败:{err:?}");
                    this.update(cx, |state, cx| {
                        state.sign_in_state = SignInState::Idle;
                        state.last_auth_error = Some("登录失败,请重试。".into());
                        cx.notify();
                    })
                    .log_err();
                }
            }
            anyhow::Ok(())
        });

        self.last_auth_error = None;
        self.sign_in_state = SignInState::Authorizing(task);
        cx.notify();
    }

    pub fn cancel_sign_in(&mut self, cx: &mut Context<Self>) {
        if matches!(self.sign_in_state, SignInState::Authorizing(_)) {
            self.sign_in_state = SignInState::Idle;
            cx.notify();
        }
    }

    /// Clears credentials and in-flight work immediately (so observers see the
    /// sign-out right away); the returned task deletes the persisted
    /// credentials.
    pub fn sign_out(&mut self, cx: &mut Context<Self>) -> Task<Result<()>> {
        self.auth_generation += 1;
        self.credentials = None;
        self.quota = None;
        self.sign_in_state = SignInState::Idle;
        self.refresh_task = None;
        self.last_auth_error = None;
        self.reset_model_catalog();
        cx.notify();

        let credentials_provider = self.credentials_provider.clone();
        cx.spawn(async move |_this, cx| {
            credentials_provider
                .delete_credentials(CREDENTIALS_KEY, cx)
                .await
                .context("无法从钥匙串中删除 ChatGPT 订阅凭据")?;
            anyhow::Ok(())
        })
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub enum ChatGptModel {
    Gpt56Sol,
    Gpt56Terra,
    Gpt56Luna,
    Gpt55,
    Gpt54,
    Gpt54Mini,
    Discovered(Box<DiscoveredChatGptModel>),
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct DiscoveredChatGptModel {
    id: String,
    display_name: String,
    max_token_count: u64,
    supports_images: bool,
    default_reasoning_effort: Option<ReasoningEffort>,
    supported_reasoning_efforts: Vec<ReasoningEffort>,
    supports_priority: bool,
    supports_ultrafast: bool,
}

impl ChatGptModel {
    pub fn all() -> Vec<Self> {
        vec![
            Self::Gpt56Sol,
            Self::Gpt56Terra,
            Self::Gpt56Luna,
            Self::Gpt55,
            Self::Gpt54,
            Self::Gpt54Mini,
        ]
    }

    pub fn id(&self) -> &str {
        match self {
            Self::Gpt56Sol => "gpt-5.6-sol",
            Self::Gpt56Terra => "gpt-5.6-terra",
            Self::Gpt56Luna => "gpt-5.6-luna",
            Self::Gpt55 => "gpt-5.5",
            Self::Gpt54 => "gpt-5.4",
            Self::Gpt54Mini => "gpt-5.4-mini",
            Self::Discovered(model) => &model.id,
        }
    }

    pub fn display_name(&self) -> &str {
        match self {
            Self::Gpt56Sol => "GPT-5.6 Sol",
            Self::Gpt56Terra => "GPT-5.6 Terra",
            Self::Gpt56Luna => "GPT-5.6 Luna",
            Self::Gpt55 => "GPT-5.5",
            Self::Gpt54 => "GPT-5.4",
            Self::Gpt54Mini => "GPT-5.4 Mini",
            Self::Discovered(model) => &model.display_name,
        }
    }

    fn max_token_count(&self) -> u64 {
        match self {
            Self::Gpt56Sol | Self::Gpt56Terra | Self::Gpt56Luna => 372_000,
            Self::Gpt55 | Self::Gpt54 | Self::Gpt54Mini => 272_000,
            Self::Discovered(model) => model.max_token_count,
        }
    }

    fn max_output_tokens(&self) -> Option<u64> {
        // Codex model metadata does not expose a max output token cap for these
        // models. Source: openai/codex models-manager/models.json.
        None
    }

    fn supports_images(&self) -> bool {
        match self {
            Self::Discovered(model) => model.supports_images,
            _ => true,
        }
    }

    fn default_reasoning_effort(&self) -> Option<ReasoningEffort> {
        match self {
            Self::Gpt56Sol => Some(ReasoningEffort::Low),
            Self::Gpt56Terra | Self::Gpt56Luna | Self::Gpt55 | Self::Gpt54 | Self::Gpt54Mini => {
                Some(ReasoningEffort::Medium)
            }
            Self::Discovered(model) => model.default_reasoning_effort,
        }
    }

    fn supported_reasoning_efforts(&self) -> &[ReasoningEffort] {
        match self {
            Self::Gpt56Sol | Self::Gpt56Terra | Self::Gpt56Luna => &[
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
                ReasoningEffort::XHigh,
                ReasoningEffort::Max,
            ],
            Self::Gpt55 | Self::Gpt54 | Self::Gpt54Mini => &[
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
                ReasoningEffort::XHigh,
            ],
            Self::Discovered(model) => &model.supported_reasoning_efforts,
        }
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn supports_prompt_cache_key(&self) -> bool {
        true
    }

    pub fn supports_priority(&self) -> bool {
        match self {
            Self::Gpt56Sol | Self::Gpt56Terra | Self::Gpt56Luna | Self::Gpt55 | Self::Gpt54 => true,
            Self::Gpt54Mini => false,
            Self::Discovered(model) => model.supports_priority,
        }
    }

    pub fn supports_ultrafast(&self) -> bool {
        matches!(self, Self::Discovered(model) if model.supports_ultrafast)
    }
}

fn codex_responses_request(
    model: &ChatGptModel,
    mut request: LanguageModelRequest,
) -> Result<open_ai::responses::Request> {
    request.speed = request.speed.filter(|speed| match speed {
        Speed::Standard => true,
        Speed::Fast => model.supports_priority(),
        Speed::Ultrafast => model.supports_ultrafast(),
    });
    into_open_ai_response(
        request,
        model.id(),
        model.supports_parallel_tool_calls(),
        model.supports_prompt_cache_key(),
        None,
        model.default_reasoning_effort(),
        model
            .supported_reasoning_efforts()
            .contains(&ReasoningEffort::None),
        &PROVIDER_ID,
    )
}

fn codex_extra_headers(
    credentials: &CodexCredentials,
    routing_cache_key: Option<&str>,
) -> CustomHeaders {
    let mut header_pairs: Vec<(HeaderName, HeaderValue)> = vec![
        (
            HeaderName::from_static("originator"),
            HeaderValue::from_static("zed"),
        ),
        (
            HeaderName::from_static("openai-beta"),
            HeaderValue::from_static("responses=experimental"),
        ),
    ];
    if let Some(id) = &credentials.account_id
        && !id.is_empty()
        && let Ok(value) = HeaderValue::from_str(id)
    {
        header_pairs.push((HeaderName::from_static("chatgpt-account-id"), value));
    }
    if let Some(routing_cache_key) = routing_cache_key
        && let Ok(value) = HeaderValue::from_str(routing_cache_key)
    {
        header_pairs.push((HeaderName::from_static("session-id"), value.clone()));
        header_pairs.push((HeaderName::from_static("thread-id"), value));
    }
    CustomHeaders::new(header_pairs)
}

#[derive(Deserialize)]
struct ModelsResponse {
    models: Vec<CatalogModel>,
}

#[derive(Deserialize)]
struct CatalogModel {
    slug: String,
    display_name: String,
    default_reasoning_level: Option<String>,
    #[serde(default)]
    supported_reasoning_levels: Vec<ReasoningEffortPreset>,
    visibility: ModelVisibility,
    priority: i32,
    #[serde(default)]
    additional_speed_tiers: Vec<String>,
    #[serde(default)]
    service_tiers: Vec<ModelServiceTier>,
    context_window: Option<u64>,
    max_context_window: Option<u64>,
    input_modalities: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct ReasoningEffortPreset {
    effort: String,
}

#[derive(Deserialize)]
struct ModelServiceTier {
    id: String,
}

#[derive(Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum ModelVisibility {
    List,
    Hide,
    None,
}

impl From<CatalogModel> for ChatGptModel {
    fn from(model: CatalogModel) -> Self {
        let default_reasoning_effort = model
            .default_reasoning_level
            .as_deref()
            .and_then(parse_reasoning_effort);
        let mut supported_reasoning_efforts = model
            .supported_reasoning_levels
            .iter()
            .filter_map(|preset| parse_reasoning_effort(&preset.effort))
            .collect::<Vec<_>>();
        if supported_reasoning_efforts.is_empty()
            && let Some(default_reasoning_effort) = default_reasoning_effort
        {
            supported_reasoning_efforts.push(default_reasoning_effort);
        }
        let supports_priority = model
            .additional_speed_tiers
            .iter()
            .any(|tier| tier == "fast")
            || model
                .service_tiers
                .iter()
                .any(|tier| matches!(tier.id.as_str(), "priority" | "fast"));
        let supports_ultrafast = model
            .service_tiers
            .iter()
            .any(|tier| tier.id == "ultrafast");
        let supports_images = model
            .input_modalities
            .as_ref()
            .is_none_or(|modalities| modalities.iter().any(|modality| modality == "image"));

        Self::Discovered(Box::new(DiscoveredChatGptModel {
            id: model.slug,
            display_name: model.display_name,
            max_token_count: model
                .context_window
                .or(model.max_context_window)
                .unwrap_or(272_000),
            supports_images,
            default_reasoning_effort,
            supported_reasoning_efforts,
            supports_priority,
            supports_ultrafast,
        }))
    }
}

fn parse_reasoning_effort(effort: &str) -> Option<ReasoningEffort> {
    match effort {
        "none" => Some(ReasoningEffort::None),
        "minimal" => Some(ReasoningEffort::Minimal),
        "low" => Some(ReasoningEffort::Low),
        "medium" => Some(ReasoningEffort::Medium),
        "high" => Some(ReasoningEffort::High),
        "xhigh" => Some(ReasoningEffort::XHigh),
        "max" => Some(ReasoningEffort::Max),
        _ => None,
    }
}

#[derive(Deserialize)]
struct UsageResponse {
    account_id: Option<String>,
    plan_type: Option<String>,
    rate_limit: Option<UsageLimits>,
}

#[derive(Deserialize)]
struct UsageLimits {
    primary_window: Option<UsageWindow>,
    secondary_window: Option<UsageWindow>,
}

#[derive(Deserialize)]
struct UsageWindow {
    used_percent: f64,
    limit_window_seconds: u64,
    reset_at: Option<i64>,
    reset_after_seconds: Option<i64>,
}

impl UsageWindow {
    fn into_bucket(self) -> Option<QuotaBucket> {
        // Some plans only have a weekly window, reported as the primary limit.
        let window = match self.limit_window_seconds {
            18_000 => QuotaWindow::FiveHour,
            604_800 => QuotaWindow::Weekly,
            _ => return None,
        };
        let used = self.used_percent.clamp(0.0, 100.0);
        let reset_time = self
            .reset_at
            .or_else(|| {
                chrono::Utc::now()
                    .timestamp()
                    .checked_add(self.reset_after_seconds?)
            })
            .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
            .map(|time| time.to_rfc3339());
        Some(QuotaBucket {
            id: window.short_label().to_owned(),
            name: window.label().to_owned(),
            window,
            used_fraction: used / 100.0,
            remaining_fraction: (100.0 - used) / 100.0,
            reset_time,
        })
    }
}

async fn fetch_quota(
    http_client: &dyn HttpClient,
    credentials: &CodexCredentials,
) -> Result<QuotaGroup> {
    let request = HttpRequest::builder()
        .method(Method::GET)
        .uri("https://chatgpt.com/backend-api/wham/usage")
        .header("Accept", "application/json")
        .header("Authorization", format!("Bearer {}", credentials.access_token))
        .extra_headers(&codex_extra_headers(credentials, None))
        .body(AsyncBody::default())
        .context("无法构建 ChatGPT 配额请求")?;
    let mut response = http_client
        .send(request)
        .await
        .context("无法获取 ChatGPT 配额")?;
    let status = response.status();
    if !status.is_success() {
        return Err(anyhow!("ChatGPT 配额查询失败（HTTP {status}）"));
    }
    let mut body = Vec::new();
    smol::io::AsyncReadExt::read_to_end(response.body_mut(), &mut body)
        .await
        .context("无法读取 ChatGPT 配额")?;
    let usage: UsageResponse = serde_json::from_slice(&body).context("无法解析 ChatGPT 配额")?;
    if let (Some(expected), Some(actual)) = (&credentials.account_id, &usage.account_id)
        && expected != actual
    {
        return Err(anyhow!("ChatGPT 配额与当前账号不匹配"));
    }
    let limits = usage.rate_limit.context("当前订阅未返回 ChatGPT 配额")?;
    let buckets: Vec<_> = [limits.primary_window, limits.secondary_window]
        .into_iter()
        .flatten()
        .filter_map(UsageWindow::into_bucket)
        .collect();
    if buckets.is_empty() {
        return Err(anyhow!("ChatGPT 未返回 5 小时或 7 天配额数据"));
    }
    let name = match usage.plan_type.as_deref() {
        Some("plus") => "ChatGPT Plus",
        Some("pro") => "ChatGPT Pro",
        _ => "ChatGPT 订阅",
    };
    Ok(QuotaGroup {
        name: name.to_owned(),
        description: None,
        buckets,
    })
}

async fn list_models(
    http_client: &dyn HttpClient,
    credentials: &CodexCredentials,
    client_version: &str,
) -> Result<Vec<ChatGptModel>> {
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("client_version", client_version)
        .finish();
    let uri = format!("{CODEX_BASE_URL}/models?{query}");
    let extra_headers = codex_extra_headers(credentials, None);
    let request = HttpRequest::builder()
        .method(Method::GET)
        .uri(uri)
        .header("Accept", "application/json")
        .header(
            "Authorization",
            format!("Bearer {}", credentials.access_token),
        )
        .extra_headers(&extra_headers)
        .body(AsyncBody::default())
        .context("无法构建 ChatGPT 模型请求")?;
    let mut response = http_client
        .send(request)
        .await
        .context(RetryableModelCatalogError)?;
    let status = response.status();
    let mut body = Vec::new();
    let read_result = smol::io::AsyncReadExt::read_to_end(response.body_mut(), &mut body)
        .await
        .context("failed to read ChatGPT models response");
    if !status.is_success() {
        read_result?;
        return Err(anyhow!(
            "ChatGPT models request failed (HTTP {status}): {}",
            String::from_utf8_lossy(&body)
        ));
    }
    read_result.context(RetryableModelCatalogError)?;

    let mut models = serde_json::from_slice::<ModelsResponse>(&body)
        .context("failed to parse ChatGPT models response")?
        .models;
    models.retain(|model| model.visibility == ModelVisibility::List);
    models.sort_by_key(|model| model.priority);
    if models.is_empty() {
        return Err(anyhow!(
            "ChatGPT 模型响应中不包含任何选择器可见的模型"
        ));
    }
    Ok(models.into_iter().map(ChatGptModel::from).collect())
}

/// Describes a ChatGPT subscription model as a [`LanguageModel`].
pub fn language_model(model: &ChatGptModel) -> LanguageModel {
    let default_effort = model.default_reasoning_effort();
    let supported_effort_levels = model
        .supported_reasoning_efforts()
        .iter()
        .copied()
        .filter_map(|effort| {
            let (name, value) = match effort {
                ReasoningEffort::None => return None,
                ReasoningEffort::Minimal => ("最低", "minimal"),
                ReasoningEffort::Low => ("低", "low"),
                ReasoningEffort::Medium => ("中", "medium"),
                ReasoningEffort::High => ("高", "high"),
                ReasoningEffort::XHigh => ("极高", "xhigh"),
                ReasoningEffort::Max => ("最大", "max"),
            };

            Some(LanguageModelEffortLevel {
                name: name.into(),
                value: value.into(),
                is_default: Some(effort) == default_effort,
                supports_disabling_thinking: None,
            })
        })
        .collect();
    LanguageModel {
        supports_tools: true,
        supports_images: model.supports_images(),
        tool_choice_support: LanguageModelToolChoiceSupport::ALL,
        prompt_compaction_strategy: PromptCompactionStrategy::PreserveRequestPrefix,
        supports_streaming_tools: true,
        supports_thinking: true,
        supports_fast_mode: model.supports_priority(),
        supports_ultrafast_mode: model.supports_ultrafast(),
        supports_server_side_compaction: true,
        supports_explicit_compaction: true,
        supported_effort_levels,
        max_output_tokens: model.max_output_tokens(),
        ..LanguageModel::new(
            LanguageModelId::from(model.id().to_string()),
            LanguageModelName::from(model.display_name().to_string()),
            PROVIDER_ID,
            PROVIDER_NAME,
            model.max_token_count(),
        )
    }
}

/// Compacts `request`'s conversation with the ChatGPT model `model`, using
/// `state`'s credentials, which are refreshed as needed.
pub fn compact(
    model: &ChatGptModel,
    state: &Entity<State>,
    request_limiter: &RateLimiter,
    request: LanguageModelRequest,
    cx: &AsyncApp,
) -> BoxFuture<'static, Result<CompactionResult, LanguageModelCompletionError>> {
    let mut responses_request = match codex_responses_request(model, request) {
        Ok(responses_request) => responses_request,
        Err(error) => return async move { Err(error.into()) }.boxed(),
    };
    responses_request.context_management = None;
    responses_request
        .input
        .push(ResponseInputItem::CompactionTrigger);

    let http_client = state.read_with(cx, |state, _| state.http_client.clone());
    let state = state.downgrade();
    let request_limiter = request_limiter.clone();
    let model_call = current_model_call();
    let mapper = OpenAiResponseEventMapper::new(PROVIDER_ID)
        .with_response_duration(language_model::upstream_response_recorder());

    cx.spawn(async move |cx| {
        let creds = get_fresh_credentials(&state, &http_client, cx).await?;
        let extra_headers =
            codex_extra_headers(&creds, responses_request.prompt_cache_key.as_deref());
        let access_token = creds.access_token.clone();
        let response_stream = request_limiter
            .stream(async move {
                scope_model_call(
                    model_call,
                    stream_response(
                        http_client.as_ref(),
                        PROVIDER_NAME.0.as_str(),
                        CODEX_BASE_URL,
                        &access_token,
                        responses_request,
                        &extra_headers,
                    ),
                )
                .await
                .map_err(LanguageModelCompletionError::from)
            })
            .await?;
        let mut event_stream = language_model::stream_in_background(
            mapper.map_stream(response_stream.boxed()).boxed(),
            cx.background_executor().clone(),
        );
        let mut compacted_context = None;
        let mut usage = language_model::TokenUsage::default();

        while let Some(event) = event_stream.next().await {
            match event? {
                LanguageModelCompletionEvent::Compaction(
                    language_model::CompactionUpdate::Finished(context),
                ) => {
                    if compacted_context.replace(context).is_some() {
                        return Err(LanguageModelCompletionError::Other(anyhow!(
                            "ChatGPT 订阅压缩返回了多个替换上下文"
                        )));
                    }
                }
                LanguageModelCompletionEvent::UsageUpdate(updated_usage) => {
                    usage = updated_usage;
                }
                _ => {}
            }
        }

        let context = compacted_context.ok_or_else(|| {
            LanguageModelCompletionError::Other(anyhow!(
                "ChatGPT 订阅压缩未返回替换上下文"
            ))
        })?;
        Ok(CompactionResult { context, usage })
    })
    .boxed()
}

/// Streams a completion of `request` from the ChatGPT model `model`, using
/// `state`'s credentials, which are refreshed as needed.
pub fn stream_completion(
    model: &ChatGptModel,
    state: &Entity<State>,
    request_limiter: &RateLimiter,
    request: LanguageModelRequest,
    cx: &AsyncApp,
) -> BoxFuture<'static, Result<LanguageModelCompletionStream, LanguageModelCompletionError>> {
    let responses_request = match codex_responses_request(model, request) {
        Ok(responses_request) => responses_request,
        Err(error) => return async move { Err(error.into()) }.boxed(),
    };

    let http_client = state.read_with(cx, |state, _| state.http_client.clone());
    let state = state.downgrade();
    let request_limiter = request_limiter.clone();
    let executor = cx.background_executor().clone();
    let model_call = current_model_call();
    let mapper = OpenAiResponseEventMapper::new(PROVIDER_ID)
        .with_response_duration(language_model::upstream_response_recorder());

    let future = cx.spawn(async move |cx| {
        let creds = get_fresh_credentials(&state, &http_client, cx).await?;
        let extra_headers =
            codex_extra_headers(&creds, responses_request.prompt_cache_key.as_deref());

        let access_token = creds.access_token.clone();
        request_limiter
            .stream(async move {
                scope_model_call(
                    model_call,
                    stream_response(
                        http_client.as_ref(),
                        PROVIDER_NAME.0.as_str(),
                        CODEX_BASE_URL,
                        &access_token,
                        responses_request,
                        &extra_headers,
                    ),
                )
                .await
                .map_err(LanguageModelCompletionError::from)
            })
            .await
    });

    async move {
        Ok(language_model::stream_in_background(
            mapper.map_stream(future.await?.boxed()).boxed(),
            executor,
        ))
    }
    .boxed()
}
async fn get_fresh_credentials(
    state: &WeakEntity<State>,
    http_client: &Arc<dyn HttpClient>,
    cx: &mut AsyncApp,
) -> Result<CodexCredentials, LanguageModelCompletionError> {
    let (creds, existing_task) = state
        .read_with(&*cx, |s, _| (s.credentials.clone(), s.refresh_task.clone()))
        .map_err(LanguageModelCompletionError::Other)?;

    let creds = creds.ok_or(LanguageModelCompletionError::NoApiKey {
        provider: PROVIDER_NAME,
    })?;

    if !creds.is_expired() {
        return Ok(creds);
    }

    // If another caller is already refreshing, await their result.
    if let Some(shared_task) = existing_task {
        return shared_task
            .await
            .map_err(|e| LanguageModelCompletionError::Other(anyhow::anyhow!("{e}")));
    }

    // We are the first caller to notice expiry — spawn the refresh task.
    let http_client_clone = http_client.clone();
    let state_clone = state.clone();
    let refresh_token_value = creds.refresh_token.clone();

    // Capture the generation so we can detect sign-outs that happened during refresh.
    let generation = state
        .read_with(&*cx, |s, _| s.auth_generation)
        .map_err(LanguageModelCompletionError::Other)?;

    let shared_task = cx
        .spawn(async move |cx| {
            let result = refresh_token(&http_client_clone, &refresh_token_value).await;
            let current_generation = state_clone
                .read_with(&*cx, |s, _| s.auth_generation)
                .map_err(Arc::new)?;
            if current_generation != generation {
                return Err(Arc::new(anyhow!("令牌刷新期间登录状态已变化")));
            }

            match result {
                Ok(refreshed) => {
                    let persist_result: Result<CodexCredentials, Arc<anyhow::Error>> = async {
                        let credentials_provider = state_clone
                            .read_with(&*cx, |s, _| s.credentials_provider.clone())
                            .map_err(|e| Arc::new(e))?;

                        let json =
                            serde_json::to_vec(&refreshed).map_err(|e| Arc::new(e.into()))?;

                        credentials_provider
                            .write_credentials(CREDENTIALS_KEY, "Bearer", &json, &*cx)
                            .await
                            .map_err(|e| Arc::new(e))?;

                        state_clone
                            .update(cx, |s, _| {
                                if s.auth_generation != generation {
                                    return Err(Arc::new(anyhow!("令牌刷新期间登录状态已变化")));
                                }
                                s.credentials = Some(refreshed.clone());
                                s.refresh_task = None;
                                Ok(())
                            })
                            .map_err(Arc::new)??;

                        Ok(refreshed)
                    }
                    .await;

                    // Clear refresh_task on failure too.
                    if persist_result.is_err() {
                        state_clone
                            .update(cx, |s, _| {
                                if s.auth_generation == generation {
                                    s.refresh_task = None;
                                }
                            })
                            .log_err();
                    }

                    persist_result
                }
                Err(RefreshError::Fatal(e)) => {
                    log::error!("ChatGPT 订阅令牌刷新发生致命错误:{e:?}");
                    state_clone
                        .update(cx, |s, cx| {
                            s.refresh_task = None;
                            s.credentials = None;
                            s.quota = None;
                            s.last_auth_error =
                                Some("您的会话已过期,请重新登录。".into());
                            s.reset_model_catalog();
                            cx.notify();
                        })
                        .ok();
                    // Also clear the keychain so stale credentials aren't loaded next time.
                    if let Ok(credentials_provider) =
                        state_clone.read_with(&*cx, |s, _| s.credentials_provider.clone())
                    {
                        credentials_provider
                            .delete_credentials(CREDENTIALS_KEY, &*cx)
                            .await
                            .log_err();
                    }
                    Err(Arc::new(e))
                }
                Err(RefreshError::Transient(e)) => {
                    log::warn!("ChatGPT 订阅令牌刷新发生临时错误:{e:?}");
                    state_clone
                        .update(cx, |s, _| {
                            s.refresh_task = None;
                        })
                        .ok();
                    Err(Arc::new(e))
                }
            }
        })
        .shared();

    // Store the shared task so concurrent callers can join on it.
    state
        .update(cx, |s, _| {
            s.refresh_task = Some(shared_task.clone());
        })
        .map_err(LanguageModelCompletionError::Other)?;

    shared_task
        .await
        .map_err(|e| LanguageModelCompletionError::Other(anyhow::anyhow!("{e}")))
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: String,
    #[serde(default)]
    id_token: Option<String>,
    expires_in: u64,
    #[serde(default)]
    email: Option<String>,
}

// The OAuth client registered for `CLIENT_ID` (the Codex CLI's client) only allows
// `http://localhost:1455/auth/callback` and `http://localhost:1457/auth/callback`
// as redirect URIs; using anything else (different host, port, or path) causes
// auth.openai.com to reject the authorize request with a generic `unknown_error`
// before redirecting back. Keep these in sync with the Codex CLI's redirect URI
// allow-list (see codex-rs/login/src/server.rs in openai/codex).
const CODEX_CALLBACK_HOST: &str = "localhost";
const CODEX_CALLBACK_PORT: u16 = 1455;
const CODEX_CALLBACK_FALLBACK_PORT: u16 = 1457;
const CODEX_CALLBACK_PATH: &str = "/auth/callback";

async fn do_oauth_flow(
    http_client: Arc<dyn HttpClient>,
    cx: &AsyncApp,
) -> Result<CodexCredentials> {
    // Start the callback server FIRST so the redirect URI is ready
    let (redirect_uri, callback_rx) =
        oauth_callback_server::start_oauth_callback_server_with_config(
            oauth_callback_server::OAuthCallbackServerConfig {
                host: CODEX_CALLBACK_HOST,
                preferred_port: CODEX_CALLBACK_PORT,
                fallback_port: Some(CODEX_CALLBACK_FALLBACK_PORT),
                path: CODEX_CALLBACK_PATH,
            },
        )
        .context("启动 OAuth 回调服务器失败")?;

    // PKCE verifier: 32 random bytes → base64url (no padding)
    let mut verifier_bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut verifier_bytes);
    let verifier = URL_SAFE_NO_PAD.encode(verifier_bytes);

    // PKCE challenge: SHA-256(verifier) → base64url
    let mut hasher = Sha256::new();
    hasher.update(verifier.as_bytes());
    let challenge = URL_SAFE_NO_PAD.encode(hasher.finalize().as_slice());

    // CSRF state: 16 random bytes → hex string
    let mut state_bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut state_bytes);
    let oauth_state: String = state_bytes.iter().map(|b| format!("{b:02x}")).collect();

    let mut auth_url = url::Url::parse(OPENAI_AUTHORIZE_URL).expect("有效的基 URL");
    auth_url
        .query_pairs_mut()
        .append_pair("client_id", CLIENT_ID)
        .append_pair("redirect_uri", &redirect_uri)
        // Deliberately excludes `api.connectors.read api.connectors.invoke`
        // (which Codex CLI requests): extra scopes inflate the
        // access-token JWT, and the serialized credentials must fit within
        // Windows Credential Manager's 2560-byte blob limit
        // (CRED_MAX_CREDENTIAL_BLOB_SIZE). See #58541.
        .append_pair("scope", "openid profile email offline_access")
        .append_pair("response_type", "code")
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("id_token_add_organizations", "true")
        .append_pair("state", &oauth_state)
        .append_pair("codex_cli_simplified_flow", "true")
        .append_pair("originator", "zed");

    // Open browser AFTER the listener is ready
    cx.update(|cx| cx.open_url(auth_url.as_str()));

    // Await the callback
    let callback = callback_rx
        .await
        .map_err(|_| anyhow!("OAuth 回调已取消"))?
        .context("OAuth 回调失败")?;

    // Validate CSRF state
    if callback.state != oauth_state {
        return Err(anyhow!("OAuth 状态不匹配"));
    }

    let tokens = exchange_code(&http_client, &callback.code, &verifier, &redirect_uri)
        .await
        .context("令牌交换失败")?;

    let jwt = tokens
        .id_token
        .as_deref()
        .unwrap_or(tokens.access_token.as_str());
    let claims = extract_jwt_claims(jwt);

    Ok(CodexCredentials {
        access_token: tokens.access_token,
        refresh_token: tokens.refresh_token,
        expires_at_ms: now_ms() + tokens.expires_in * 1000,
        account_id: claims.account_id,
        email: claims.email.or(tokens.email),
    })
}

async fn exchange_code(
    client: &Arc<dyn HttpClient>,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<TokenResponse> {
    let body = form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("code", code)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("code_verifier", verifier)
        .finish();

    let request = HttpRequest::builder()
        .method(Method::POST)
        .uri(OPENAI_TOKEN_URL)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(AsyncBody::from(body))?;

    let mut response = client.send(request).await?;
    let mut body = String::new();
    smol::io::AsyncReadExt::read_to_string(response.body_mut(), &mut body).await?;

    if !response.status().is_success() {
        return Err(anyhow!(
            "令牌交换失败(HTTP {}):{body}",
            response.status()
        ));
    }

    serde_json::from_str::<TokenResponse>(&body).context("无法解析令牌响应")
}

/// Waits up to [`MODEL_CATALOG_WAIT_TIMEOUT`] for a model catalog refresh.
///
/// A slower refresh is left running and replaces the available models once it
/// completes, so a slow catalog never holds up authentication or sign-in.
async fn wait_for_model_catalog(refresh: Task<Result<(), Arc<anyhow::Error>>>, cx: &mut AsyncApp) {
    let mut refresh = refresh.fuse();
    let mut wait_timeout = cx
        .background_executor()
        .timer(MODEL_CATALOG_WAIT_TIMEOUT)
        .fuse();
    futures::select! {
        result = refresh => log_model_catalog_error(result),
        () = wait_timeout => {
            cx.spawn(async move |_| log_model_catalog_error(refresh.await))
                .detach();
        }
    }
}

fn log_model_catalog_error(result: Result<(), Arc<anyhow::Error>>) {
    if let Err(error) = result {
        log::warn!("无法刷新 ChatGPT 模型:{error:#}");
    }
}

async fn refresh_token(
    client: &Arc<dyn HttpClient>,
    refresh_token: &str,
) -> Result<CodexCredentials, RefreshError> {
    let body = form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "refresh_token")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("refresh_token", refresh_token)
        .finish();

    let request = HttpRequest::builder()
        .method(Method::POST)
        .uri(OPENAI_TOKEN_URL)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(AsyncBody::from(body))
        .map_err(|e| RefreshError::Transient(e.into()))?;

    let mut response = client
        .send(request)
        .await
        .map_err(|e| RefreshError::Transient(e))?;
    let status = response.status();
    let mut body = String::new();
    smol::io::AsyncReadExt::read_to_string(response.body_mut(), &mut body)
        .await
        .map_err(|e| RefreshError::Transient(e.into()))?;

    if !status.is_success() {
        let err = anyhow!("令牌刷新失败(HTTP {}):{body}", status);
        // 400/401/403 indicate a revoked or invalid refresh token.
        // 5xx and other errors are treated as transient.
        if status == http_client::StatusCode::BAD_REQUEST
            || status == http_client::StatusCode::UNAUTHORIZED
            || status == http_client::StatusCode::FORBIDDEN
        {
            return Err(RefreshError::Fatal(err));
        }
        return Err(RefreshError::Transient(err));
    }

    let tokens: TokenResponse =
        serde_json::from_str(&body).map_err(|e| RefreshError::Transient(e.into()))?;
    let jwt = tokens
        .id_token
        .as_deref()
        .unwrap_or(tokens.access_token.as_str());
    let claims = extract_jwt_claims(jwt);

    Ok(CodexCredentials {
        access_token: tokens.access_token,
        refresh_token: tokens.refresh_token,
        expires_at_ms: now_ms() + tokens.expires_in * 1000,
        account_id: claims.account_id,
        email: claims.email.or(tokens.email),
    })
}

struct JwtClaims {
    account_id: Option<String>,
    email: Option<String>,
}

/// Extract claims from a JWT payload (base64url middle segment).
/// Extracts `chatgpt_account_id` from three possible locations (matching Roo Code's
/// implementation) and the `email` claim.
fn extract_jwt_claims(jwt: &str) -> JwtClaims {
    let Some(payload_b64) = jwt.split('.').nth(1) else {
        return JwtClaims {
            account_id: None,
            email: None,
        };
    };
    let Ok(payload) = URL_SAFE_NO_PAD.decode(payload_b64) else {
        return JwtClaims {
            account_id: None,
            email: None,
        };
    };
    let Ok(claims) = serde_json::from_slice::<serde_json::Value>(&payload) else {
        return JwtClaims {
            account_id: None,
            email: None,
        };
    };

    let account_id = claims
        .get("chatgpt_account_id")
        .and_then(|v| v.as_str())
        .or_else(|| {
            claims
                .get("https://api.openai.com/auth")
                .and_then(|v| v.get("chatgpt_account_id"))
                .and_then(|v| v.as_str())
        })
        .or_else(|| {
            claims
                .get("organizations")
                .and_then(|v| v.as_array())
                .and_then(|arr| arr.first())
                .and_then(|org| org.get("id"))
                .and_then(|v| v.as_str())
        })
        .map(|s| s.to_owned());

    let email = claims
        .get("email")
        .and_then(|v| v.as_str())
        .map(|s| s.to_owned());

    JwtClaims { account_id, email }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_else(|err| {
            log::error!("系统时钟早于 UNIX 纪元: {err}");
            0
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::TryStreamExt as _;
    use gpui::{AppContext as _, TestAppContext};
    use http_client::FakeHttpClient;
    use language_model::DEFAULT_MODEL_CONCURRENCY;
    use parking_lot::Mutex;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[gpui::test]
    async fn test_concurrent_refresh_deduplicates(cx: &mut TestAppContext) {
        let refresh_count = Arc::new(AtomicUsize::new(0));
        let refresh_count_clone = refresh_count.clone();

        let http_client = FakeHttpClient::create(move |_request| {
            let refresh_count = refresh_count_clone.clone();
            async move {
                refresh_count.fetch_add(1, Ordering::SeqCst);
                let body = fake_token_response();
                Ok(http_client::Response::builder()
                    .status(200)
                    .body(http_client::AsyncBody::from(body))?)
            }
        });

        let http: Arc<dyn HttpClient> = http_client;
        let state = make_state(http.clone(), Some(make_expired_credentials()), cx);

        let weak_state = cx.read(|_cx| state.downgrade());

        // Spawn two concurrent refresh attempts.
        let weak1 = weak_state.clone();
        let http1 = http.clone();
        let task1 =
            cx.spawn(async move |mut cx| get_fresh_credentials(&weak1, &http1, &mut cx).await);

        let weak2 = weak_state.clone();
        let http2 = http.clone();
        let task2 =
            cx.spawn(async move |mut cx| get_fresh_credentials(&weak2, &http2, &mut cx).await);

        // Drive both to completion.
        cx.run_until_parked();
        let result1 = task1.await;
        let result2 = task2.await;

        assert!(result1.is_ok(), "第一次刷新应成功");
        assert!(result2.is_ok(), "第二次刷新应成功");
        assert_eq!(result1.unwrap().access_token, "fresh_access");
        assert_eq!(result2.unwrap().access_token, "fresh_access");
        assert_eq!(
            refresh_count.load(Ordering::SeqCst),
            1,
            "尽管有两个并发调用者,refresh_token 应只被调用一次"
        );
    }

    #[gpui::test]
    async fn test_fresh_credentials_skip_refresh(cx: &mut TestAppContext) {
        let refresh_count = Arc::new(AtomicUsize::new(0));
        let refresh_count_clone = refresh_count.clone();

        let http_client = FakeHttpClient::create(move |_request| {
            let refresh_count = refresh_count_clone.clone();
            async move {
                refresh_count.fetch_add(1, Ordering::SeqCst);
                let body = fake_token_response();
                Ok(http_client::Response::builder()
                    .status(200)
                    .body(http_client::AsyncBody::from(body))?)
            }
        });

        let http: Arc<dyn HttpClient> = http_client;
        let state = make_state(http.clone(), Some(make_fresh_credentials()), cx);

        let weak_state = cx.read(|_cx| state.downgrade());

        let weak = weak_state.clone();
        let http_clone = http.clone();
        let result = cx
            .spawn(async move |mut cx| get_fresh_credentials(&weak, &http_clone, &mut cx).await)
            .await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap().access_token, "fresh_access");
        assert_eq!(
            refresh_count.load(Ordering::SeqCst),
            0,
            "凭据新鲜时不应发生刷新"
        );
    }

    #[gpui::test]
    async fn test_no_credentials_returns_no_api_key(cx: &mut TestAppContext) {
        let http_client = FakeHttpClient::create(|_| async {
            Ok(http_client::Response::builder()
                .status(200)
                .body(http_client::AsyncBody::default())?)
        });

        let http: Arc<dyn HttpClient> = http_client;
        let state = make_state(http.clone(), None, cx);

        let weak_state = cx.read(|_cx| state.downgrade());

        let weak = weak_state.clone();
        let http_clone = http.clone();
        let result = cx
            .spawn(async move |mut cx| get_fresh_credentials(&weak, &http_clone, &mut cx).await)
            .await;

        assert!(matches!(
            result,
            Err(LanguageModelCompletionError::NoApiKey { .. })
        ));
    }

    #[gpui::test]
    async fn test_fatal_refresh_clears_auth_state(cx: &mut TestAppContext) {
        let http_client = FakeHttpClient::create(move |_request| async move {
            Ok(http_client::Response::builder()
                .status(401)
                .body(http_client::AsyncBody::from(r#"{"error":"invalid_grant"}"#))?)
        });

        let http: Arc<dyn HttpClient> = http_client;
        let state = make_state(http.clone(), Some(make_expired_credentials()), cx);

        let weak_state = cx.read(|_cx| state.downgrade());

        let weak = weak_state.clone();
        let http_clone = http.clone();
        let result = cx
            .spawn(async move |mut cx| get_fresh_credentials(&weak, &http_clone, &mut cx).await)
            .await;

        cx.run_until_parked();

        assert!(result.is_err(), "致命刷新应返回错误");
        cx.read(|cx| {
            let s = state.read(cx);
            assert!(
                s.credentials.is_none(),
                "致命刷新失败时应清除凭据"
            );
            assert!(
                s.last_auth_error.is_some(),
                "致命刷新失败时应设置 last_auth_error"
            );
        });
    }

    #[gpui::test]
    async fn test_transient_refresh_keeps_credentials(cx: &mut TestAppContext) {
        let http_client = FakeHttpClient::create(move |_request| async move {
            Ok(http_client::Response::builder()
                .status(500)
                .body(http_client::AsyncBody::from("内部服务器错误"))?)
        });

        let http: Arc<dyn HttpClient> = http_client;
        let state = make_state(http.clone(), Some(make_expired_credentials()), cx);

        let weak_state = cx.read(|_cx| state.downgrade());

        let weak = weak_state.clone();
        let http_clone = http.clone();
        let result = cx
            .spawn(async move |mut cx| get_fresh_credentials(&weak, &http_clone, &mut cx).await)
            .await;

        cx.run_until_parked();

        assert!(result.is_err(), "临时刷新应返回错误");
        cx.read(|cx| {
            let s = state.read(cx);
            assert!(
                s.credentials.is_some(),
                "临时刷新失败时应保留凭据"
            );
            assert!(
                s.last_auth_error.is_none(),
                "临时刷新失败时不应设置 last_auth_error"
            );
        });
    }

    #[gpui::test]
    async fn test_cancel_sign_in_drops_pending_task(cx: &mut TestAppContext) {
        let http: Arc<dyn HttpClient> = FakeHttpClient::create(|_| async {
            Ok(http_client::Response::builder()
                .status(200)
                .body(http_client::AsyncBody::default())?)
        });
        let state = make_state(http, None, cx);
        let (continue_sign_in_tx, continue_sign_in_rx) = futures::channel::oneshot::channel::<()>();

        state.update(cx, |state, cx| {
            let task = cx.spawn(async move |_this, _cx| {
                continue_sign_in_rx.await?;
                anyhow::Ok(())
            });
            state.sign_in_state = SignInState::Authorizing(task);
        });

        cx.read(|cx| assert!(state.read(cx).is_signing_in()));
        state.update(cx, |state, cx| state.cancel_sign_in(cx));
        cx.run_until_parked();
        cx.read(|cx| assert!(!state.read(cx).is_signing_in()));
        assert!(
            continue_sign_in_tx.send(()).is_err(),
            "取消登录应丢弃任务"
        );
    }

    #[gpui::test]
    async fn test_sign_in_task_remains_alive_while_persisting_credentials(cx: &mut TestAppContext) {
        let http: Arc<dyn HttpClient> = FakeHttpClient::create(|_| async {
            Ok(http_client::Response::builder()
                .status(200)
                .body(http_client::AsyncBody::default())?)
        });
        let state = make_state(http, None, cx);
        let (begin_persisting_tx, begin_persisting_rx) = futures::channel::oneshot::channel::<()>();
        let (finish_persisting_tx, finish_persisting_rx) =
            futures::channel::oneshot::channel::<()>();

        state.update(cx, |state, cx| {
            let task = cx.spawn(async move |this, cx| {
                begin_persisting_rx.await?;
                this.update(cx, |state, cx| {
                    state.begin_persisting_credentials(cx);
                })?;
                finish_persisting_rx.await?;
                this.update(cx, |state, cx| {
                    state.sign_in_state = SignInState::Idle;
                    cx.notify();
                })?;
                anyhow::Ok(())
            });
            state.sign_in_state = SignInState::Authorizing(task);
        });

        begin_persisting_tx
            .send(())
            .expect("登录任务应正在等待持久化凭据");
        cx.run_until_parked();
        cx.read(|cx| {
            let state = state.read(cx);
            assert!(state.is_signing_in());
            assert!(!state.is_sign_in_cancellable());
        });

        state.update(cx, |state, cx| state.cancel_sign_in(cx));
        cx.run_until_parked();
        cx.read(|cx| assert!(state.read(cx).is_signing_in()));

        finish_persisting_tx
            .send(())
            .expect("登录任务应仍在持久化凭据");
        cx.run_until_parked();
        cx.read(|cx| assert!(!state.read(cx).is_signing_in()));
    }

    #[gpui::test]
    async fn test_sign_out_during_refresh_discards_result(cx: &mut TestAppContext) {
        let (gate_tx, gate_rx) = futures::channel::oneshot::channel::<()>();
        let gate_rx = Arc::new(Mutex::new(Some(gate_rx)));
        let gate_rx_clone = gate_rx.clone();

        let http_client = FakeHttpClient::create(move |_request| {
            let gate_rx = gate_rx_clone.clone();
            async move {
                // Wait until the gate is opened, simulating a slow network.
                let rx = gate_rx.lock().take();
                if let Some(rx) = rx {
                    let _ = rx.await;
                }
                let body = fake_token_response();
                Ok(http_client::Response::builder()
                    .status(200)
                    .body(http_client::AsyncBody::from(body))?)
            }
        });

        let http: Arc<dyn HttpClient> = http_client;
        let state = make_state(http.clone(), Some(make_expired_credentials()), cx);

        let weak_state = cx.read(|_cx| state.downgrade());

        // Start a refresh
        let weak = weak_state.clone();
        let http_clone = http.clone();
        let refresh_task =
            cx.spawn(async move |mut cx| get_fresh_credentials(&weak, &http_clone, &mut cx).await);

        cx.run_until_parked();

        // Sign out while the refresh is in-flight
        state.update(cx, |state, cx| {
            state.sign_out(cx).detach();
        });
        cx.run_until_parked();

        // Now let the refresh respond by opening the gate
        let _ = gate_tx.send(());
        cx.run_until_parked();

        let result = refresh_task.await;
        assert!(result.is_err(), "登出后刷新应失败");

        cx.read(|cx| {
            let s = state.read(cx);
            assert!(
                s.credentials.is_none(),
                "登出应已清除凭据"
            );
        });
    }

    #[gpui::test]
    async fn test_sign_out_completes_fully(cx: &mut TestAppContext) {
        let creds_provider = Arc::new(FakeCredentialsProvider::new());
        // Pre-populate the credential store
        creds_provider
            .storage
            .lock()
            .replace(("Bearer".to_string(), b"some-creds".to_vec()));

        let http: Arc<dyn HttpClient> = FakeHttpClient::create(|_| async {
            Ok(http_client::Response::builder()
                .status(200)
                .body(http_client::AsyncBody::default())?)
        });
        let state = make_state_with_credentials_provider(
            http,
            Some(make_fresh_credentials()),
            creds_provider.clone(),
            cx,
        );

        let sign_out_task = state.update(cx, |state, cx| state.sign_out(cx));

        cx.run_until_parked();
        sign_out_task.await.expect("登出应成功");

        assert!(
            creds_provider.storage.lock().is_none(),
            "登出后凭据存储应为空"
        );
        cx.read(|cx| {
            assert!(
                !state.read(cx).is_authenticated(),
                "状态应显示未认证"
            );
        });
    }

    #[gpui::test]
    async fn test_initial_load_restores_persisted_credentials(cx: &mut TestAppContext) {
        let creds = make_fresh_credentials();
        let creds_json = serde_json::to_vec(&creds).unwrap();
        let creds_provider = Arc::new(FakeCredentialsProvider::new());
        creds_provider
            .storage
            .lock()
            .replace(("Bearer".to_string(), creds_json));

        let http: Arc<dyn HttpClient> = FakeHttpClient::create(|request| async move {
            assert_eq!(
                request.uri().to_string(),
                format!(
                    "https://chatgpt.com/backend-api/codex/models?client_version={MODEL_CATALOG_CLIENT_VERSION}"
                )
            );
            Ok(http_client::Response::builder()
                .status(200)
                .body(http_client::AsyncBody::from(
                    serde_json::json!({
                        "models": [{
                            "slug": "gpt-account-default",
                            "display_name": "账户默认",
                            "default_reasoning_level": "medium",
                            "supported_reasoning_levels": [{
                                "effort": "medium",
                                "description": "中"
                            }],
                            "visibility": "list",
                            "priority": 0,
                            "additional_speed_tiers": [],
                            "service_tiers": [],
                            "context_window": 128_000,
                            "max_context_window": null,
                            "input_modalities": ["text"]
                        }]
                    })
                    .to_string(),
                ))?)
        });

        let state = cx.new(|cx| State::new(http.clone(), creds_provider.clone(), cx));

        let load_task = cx
            .read(|cx| state.read(cx).load_task())
            .expect("构造函数应启动凭据加载");

        cx.run_until_parked();
        load_task.await.expect("加载应成功");

        cx.read(|cx| {
            let state = state.read(cx);
            assert!(state.is_authenticated());
            assert!(state.load_task().is_none());
            assert_eq!(
                state.available_models().first().map(ChatGptModel::id),
                Some("gpt-account-default")
            );
        });

        let state = cx.new(|cx| State::new(http, creds_provider, cx));
        state.update(cx, |state, _| state.auth_generation += 1);
        let load_task = cx
            .read(|cx| state.read(cx).load_task())
            .expect("构造函数应启动凭据加载");
        cx.run_until_parked();
        load_task.await.expect("stale load should complete");
        cx.read(|cx| {
            let state = state.read(cx);
            assert_eq!(
                state
                    .credentials
                    .as_ref()
                    .map(|creds| creds.access_token.as_str()),
                None
            );
            assert!(state.load_task().is_none());
        });
    }

    #[test]
    fn ultrafast_requests_require_catalog_support() -> Result<()> {
        for (tier, expected) in [("priority", false), ("ultrafast", true)] {
            let catalog: CatalogModel = serde_json::from_value(serde_json::json!({
                "slug": "gpt-6.2-sol",
                "display_name": "GPT-6.2 Sol",
                "visibility": "list",
                "priority": 0,
                "service_tiers": [{"id": tier}],
            }))?;
            let model = ChatGptModel::from(catalog);
            let request = LanguageModelRequest {
                speed: Some(Speed::Ultrafast),
                ..Default::default()
            };
            assert_eq!(model.supports_ultrafast(), expected);
            assert_eq!(
                codex_responses_request(&model, request)?.service_tier,
                expected.then_some(open_ai::ServiceTier::Ultrafast),
            );
        }
        Ok(())
    }

    #[gpui::test]
    async fn test_model_catalog_uses_account_visible_models(cx: &mut TestAppContext) {
        let http_client = FakeHttpClient::create(|request| async move {
            assert_eq!(request.method(), Method::GET);
            assert_eq!(
                request.uri().to_string(),
                "https://chatgpt.com/backend-api/codex/models?client_version=1.2.3"
            );
            assert_eq!(
                request
                    .headers()
                    .get("authorization")
                    .and_then(|value| value.to_str().ok()),
                Some("Bearer fresh_access")
            );
            assert_eq!(
                request
                    .headers()
                    .get("chatgpt-account-id")
                    .and_then(|value| value.to_str().ok()),
                Some("account-123")
            );
            assert_eq!(
                request
                    .headers()
                    .get("originator")
                    .and_then(|value| value.to_str().ok()),
                Some("zed")
            );
            Ok(http_client::Response::builder()
                .status(200)
                .body(http_client::AsyncBody::from(
                    serde_json::json!({
                        "models": [
                            {
                                "slug": "gpt-5.6-sol",
                                "display_name": "GPT-5.6 Sol",
                                "default_reasoning_level": "low",
                                "supported_reasoning_levels": [{
                                    "effort": "low",
                                    "description": "低"
                                }],
                                "visibility": "hide",
                                "priority": 0,
                                "additional_speed_tiers": ["fast"],
                                "service_tiers": [],
                                "context_window": 372_000,
                                "max_context_window": null,
                                "input_modalities": ["text", "image"]
                            },
                            {
                                "slug": "gpt-5.6-luna",
                                "display_name": "GPT-5.6 Luna",
                                "default_reasoning_level": "medium",
                                "supported_reasoning_levels": [{
                                    "effort": "medium",
                                    "description": "中"
                                }],
                                "visibility": "list",
                                "priority": 2,
                                "additional_speed_tiers": [],
                                "service_tiers": [{"id": "priority"}],
                                "context_window": 372_000,
                                "max_context_window": null,
                                "input_modalities": ["text", "image"]
                            },
                            {
                                "slug": "gpt-5.5",
                                "display_name": "GPT-5.5",
                                "default_reasoning_level": "medium",
                                "supported_reasoning_levels": [{
                                    "effort": "medium",
                                    "description": "中"
                                }],
                                "visibility": "list",
                                "priority": 1,
                                "additional_speed_tiers": [],
                                "service_tiers": [],
                                "context_window": 272_000,
                                "max_context_window": null,
                                "input_modalities": ["text"]
                            }
                        ]
                    })
                    .to_string(),
                ))?)
        });
        let mut credentials = make_fresh_credentials();
        credentials.account_id = Some("account-123".to_string());
        let state = make_state(http_client, Some(credentials), cx);
        state.update(cx, |state, _cx| {
            state.client_version = "1.2.3".into();
        });

        state
            .update(cx, |state, cx| state.refresh_model_catalog(cx))
            .await
            .expect("模型发现应成功");

        cx.read(|cx| {
            let state = state.read(cx);
            let model_ids = state
                .available_models()
                .iter()
                .map(ChatGptModel::id)
                .collect::<Vec<_>>();
            assert_eq!(model_ids, ["gpt-5.5", "gpt-5.6-luna"]);
            assert_eq!(
                state.default_model().as_ref().map(ChatGptModel::id),
                Some("gpt-5.5")
            );
            assert_eq!(
                state.default_fast_model().as_ref().map(ChatGptModel::id),
                Some("gpt-5.6-luna")
            );
            let default_model = state
                .available_models()
                .iter()
                .find(|model| model.id() == "gpt-5.5")
                .expect("默认模型应存在");
            let fast_model = state
                .available_models()
                .iter()
                .find(|model| model.id() == "gpt-5.6-luna")
                .expect("快速模型应存在");
            assert!(!default_model.supports_images());
            assert!(fast_model.supports_priority());
            assert!(state.model_catalog_error().is_none());
        });
    }

    #[gpui::test]
    async fn test_startup_model_catalog_retries_after_transport_failures(cx: &mut TestAppContext) {
        let credentials = make_fresh_credentials();
        let credentials_json =
            serde_json::to_vec(&credentials).expect("credentials should serialize");
        let credentials_provider = Arc::new(FakeCredentialsProvider::new());
        credentials_provider
            .storage
            .lock()
            .replace(("Bearer".to_string(), credentials_json));

        let request_count = Arc::new(AtomicUsize::new(0));
        let http_client = FakeHttpClient::create({
            let request_count = request_count.clone();
            move |request| {
                let attempt = request_count.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert_eq!(request.method(), Method::GET);
                    assert_eq!(request.uri().path(), "/backend-api/codex/models");
                    assert_eq!(
                        request
                            .headers()
                            .get("authorization")
                            .and_then(|value| value.to_str().ok()),
                        Some("Bearer fresh_access")
                    );
                    if attempt == 0 {
                        return Err(anyhow!("DNS resolution failed"));
                    }

                    if attempt == 1 {
                        let disconnected_body = futures::stream::iter([Err::<Vec<u8>, _>(
                            std::io::Error::from(std::io::ErrorKind::ConnectionReset),
                        )])
                        .into_async_read();
                        return Ok(http_client::Response::builder()
                            .status(200)
                            .body(AsyncBody::from_reader(disconnected_body))?);
                    }

                    recovered_catalog_response()
                }
            }
        });

        let state = cx.new(|cx| State::new(http_client, credentials_provider, cx));
        cx.run_until_parked();
        assert_eq!(request_count.load(Ordering::SeqCst), 1);
        cx.read(|cx| {
            let state = state.read(cx);
            assert!(state.is_authenticated());
            assert_eq!(state.available_models(), ChatGptModel::all());
            assert!(
                state
                    .model_catalog_error()
                    .is_some_and(|error| error.contains("DNS resolution failed"))
            );
        });

        cx.executor()
            .advance_clock(MODEL_CATALOG_INITIAL_RETRY_DELAY);
        cx.run_until_parked();
        assert_eq!(request_count.load(Ordering::SeqCst), 2);
        cx.read(|cx| {
            assert!(
                state.read(cx).model_catalog_error().is_some_and(|error| {
                    error.contains("failed to read ChatGPT models response")
                })
            );
        });

        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        assert_eq!(request_count.load(Ordering::SeqCst), 3);
        cx.read(|cx| {
            let state = state.read(cx);
            assert!(state.is_authenticated());
            assert!(state.model_catalog_error().is_none());
            assert_eq!(
                state.available_models().first().map(ChatGptModel::id),
                Some("gpt-recovered-model")
            );
        });
    }

    #[gpui::test]
    async fn test_model_catalog_stops_retrying_after_sign_out(cx: &mut TestAppContext) {
        let request_count = Arc::new(AtomicUsize::new(0));
        let http_client = FakeHttpClient::create({
            let request_count = request_count.clone();
            move |_| {
                request_count.fetch_add(1, Ordering::SeqCst);
                async { Err(anyhow!("DNS resolution failed")) }
            }
        });
        let state = make_state(http_client, Some(make_fresh_credentials()), cx);
        let refresh_task = state.update(cx, |state, cx| state.refresh_model_catalog(cx));
        cx.run_until_parked();
        assert_eq!(request_count.load(Ordering::SeqCst), 1);

        state
            .update(cx, |state, cx| state.sign_out(cx))
            .await
            .expect("sign-out should succeed");
        cx.executor()
            .advance_clock(MODEL_CATALOG_INITIAL_RETRY_DELAY);
        cx.run_until_parked();
        refresh_task.await.expect("obsolete refresh should stop");

        assert_eq!(request_count.load(Ordering::SeqCst), 1);
        cx.read(|cx| assert!(state.read(cx).model_catalog_error().is_none()));
    }

    #[gpui::test]
    async fn test_model_catalog_failure_preserves_fallback_models(cx: &mut TestAppContext) {
        let http_client = FakeHttpClient::create(|_| async move {
            Ok(http_client::Response::builder()
                .status(500)
                .body(http_client::AsyncBody::from("后端不可用"))?)
        });
        let state = make_state(http_client, Some(make_fresh_credentials()), cx);
        let fallback_model_ids = cx.read(|cx| {
            state
                .read(cx)
                .available_models()
                .iter()
                .map(ChatGptModel::id)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        });

        state
            .update(cx, |state, cx| state.refresh_model_catalog(cx))
            .await
            .expect_err("模型发现应失败");

        cx.read(|cx| {
            let state = state.read(cx);
            let model_ids = state
                .available_models()
                .iter()
                .map(ChatGptModel::id)
                .map(str::to_owned)
                .collect::<Vec<_>>();
            assert_eq!(model_ids, fallback_model_ids);
            assert!(
                state
                    .model_catalog_error()
                    .is_some_and(|error| error.contains("后端不可用"))
            );
        });
    }

    #[gpui::test]
    async fn test_model_catalog_recovers_after_request_timeout(cx: &mut TestAppContext) {
        let request_count = Arc::new(AtomicUsize::new(0));
        let http_client = FakeHttpClient::create({
            let request_count = request_count.clone();
            move |_| {
                let attempt = request_count.fetch_add(1, Ordering::SeqCst);
                async move {
                    if attempt == 0 {
                        return futures::future::pending().await;
                    }
                    recovered_catalog_response()
                }
            }
        });
        let state = make_state(http_client, Some(make_fresh_credentials()), cx);

        let refresh_task = state.update(cx, |state, cx| state.refresh_model_catalog(cx));
        cx.run_until_parked();
        cx.executor().advance_clock(MODEL_CATALOG_REQUEST_TIMEOUT);
        cx.run_until_parked();

        assert_eq!(request_count.load(Ordering::SeqCst), 1);
        cx.read(|cx| {
            let state = state.read(cx);
            assert_eq!(state.available_models(), ChatGptModel::all());
            assert!(
                state
                    .model_catalog_error()
                    .is_some_and(|error| error.contains("timed out after 60s"))
            );
        });

        cx.executor()
            .advance_clock(MODEL_CATALOG_INITIAL_RETRY_DELAY);
        cx.run_until_parked();
        refresh_task.await.expect("model discovery should recover");
        assert_eq!(request_count.load(Ordering::SeqCst), 2);
        cx.read(|cx| {
            let state = state.read(cx);
            assert!(state.model_catalog_error().is_none());
            assert_eq!(
                state.available_models().first().map(ChatGptModel::id),
                Some("gpt-recovered-model")
            );
        });
    }

    #[gpui::test]
    async fn test_slow_model_catalog_does_not_block_initial_load(cx: &mut TestAppContext) {
        let creds_json = serde_json::to_vec(&make_fresh_credentials()).unwrap();
        let creds_provider = Arc::new(FakeCredentialsProvider::new());
        creds_provider
            .storage
            .lock()
            .replace(("Bearer".to_string(), creds_json));

        let (release_catalog, catalog_released) = futures::channel::oneshot::channel::<()>();
        let catalog_released = Arc::new(Mutex::new(Some(catalog_released)));
        let http: Arc<dyn HttpClient> = FakeHttpClient::create(move |_| {
            let catalog_released = catalog_released.lock().take();
            async move {
                if let Some(catalog_released) = catalog_released {
                    catalog_released
                        .await
                        .expect("catalog request should be released");
                }
                Ok(http_client::Response::builder().status(200).body(
                    http_client::AsyncBody::from(
                        serde_json::json!({
                            "models": [{
                                "slug": "gpt-slow-account-model",
                                "display_name": "Slow Account Model",
                                "default_reasoning_level": "medium",
                                "supported_reasoning_levels": [],
                                "visibility": "list",
                                "priority": 0,
                                "additional_speed_tiers": [],
                                "service_tiers": [],
                                "context_window": 128_000,
                                "max_context_window": null,
                                "input_modalities": ["text"]
                            }]
                        })
                        .to_string(),
                    ),
                )?)
            }
        });

        let state = cx.new(|cx| State::new(http, creds_provider, cx));
        let load_task = cx
            .read(|cx| state.read(cx).load_task())
            .expect("构造函数应启动凭据加载");
        let fallback_model_ids = ChatGptModel::all()
            .iter()
            .map(|model| model.id().to_owned())
            .collect::<Vec<_>>();
        let available_model_ids = |cx: &TestAppContext| {
            cx.read(|cx| {
                state
                    .read(cx)
                    .available_models()
                    .iter()
                    .map(|model| model.id().to_owned())
                    .collect::<Vec<_>>()
            })
        };

        cx.run_until_parked();
        cx.executor().advance_clock(MODEL_CATALOG_WAIT_TIMEOUT);
        cx.run_until_parked();
        cx.read(|cx| {
            let state = state.read(cx);
            assert!(
                state.load_task().is_none(),
                "load should finish without waiting for the model catalog"
            );
            assert!(state.is_authenticated());
            assert!(state.model_catalog_error().is_none());
        });
        load_task.await.expect("加载应成功");
        assert_eq!(available_model_ids(cx), fallback_model_ids);

        cx.executor().advance_clock(Duration::from_secs(25));
        release_catalog
            .send(())
            .expect("catalog request should still be pending");
        cx.run_until_parked();

        assert_eq!(available_model_ids(cx), ["gpt-slow-account-model"]);
        cx.read(|cx| assert!(state.read(cx).model_catalog_error().is_none()));
    }

    #[gpui::test]
    async fn test_obsolete_model_catalog_cannot_replace_newer_models(cx: &mut TestAppContext) {
        let (release_obsolete_request, obsolete_request) =
            futures::channel::oneshot::channel::<()>();
        let obsolete_request = Arc::new(Mutex::new(Some(obsolete_request)));
        let request_count = Arc::new(AtomicUsize::new(0));
        let http_client = FakeHttpClient::create({
            let obsolete_request = obsolete_request.clone();
            let request_count = request_count.clone();
            move |_| {
                let obsolete_request = obsolete_request.clone();
                let request_count = request_count.clone();
                async move {
                    let request_index = request_count.fetch_add(1, Ordering::SeqCst);
                    if request_index == 0 {
                        let receiver = obsolete_request.lock().take();
                        if let Some(receiver) = receiver {
                            receiver.await.expect("过时请求应被释放");
                        }
                    }
                    let model_id = if request_index == 0 {
                        "obsolete-model"
                    } else {
                        "current-model"
                    };
                    Ok(http_client::Response::builder().status(200).body(
                        http_client::AsyncBody::from(
                            serde_json::json!({
                                "models": [{
                                    "slug": model_id,
                                    "display_name": model_id,
                                    "default_reasoning_level": "medium",
                                    "supported_reasoning_levels": [],
                                    "visibility": "list",
                                    "priority": 0,
                                    "additional_speed_tiers": [],
                                    "service_tiers": [],
                                    "context_window": 128_000,
                                    "max_context_window": null,
                                    "input_modalities": ["text"]
                                }]
                            })
                            .to_string(),
                        ),
                    )?)
                }
            }
        });
        let state = make_state(http_client, Some(make_fresh_credentials()), cx);

        let obsolete_refresh = state.update(cx, |state, cx| state.refresh_model_catalog(cx));
        cx.run_until_parked();
        state
            .update(cx, |state, cx| state.refresh_model_catalog(cx))
            .await
            .expect("较新的模型发现应成功");
        release_obsolete_request
            .send(())
            .expect("过时请求应保持连接");
        obsolete_refresh
            .await
            .expect("过时模型发现可能仍会完成");

        cx.read(|cx| {
            assert_eq!(
                state
                    .read(cx)
                    .available_models()
                    .first()
                    .map(ChatGptModel::id),
                Some("current-model")
            );
        });
    }

    #[gpui::test]
    async fn test_server_side_compaction_streams_from_codex_responses(cx: &mut TestAppContext) {
        let compaction_request_count = Arc::new(AtomicUsize::new(0));
        let http_client = FakeHttpClient::create({
            let compaction_request_count = compaction_request_count.clone();
            move |request| {
                let compaction_request_count = compaction_request_count.clone();
                async move {
                    assert_eq!(
                        request.uri().to_string(),
                        "https://chatgpt.com/backend-api/codex/responses"
                    );
                    assert_eq!(
                        request
                            .headers()
                            .get("authorization")
                            .and_then(|value| value.to_str().ok()),
                        Some("Bearer fresh_access")
                    );
                    assert_eq!(
                        request
                            .headers()
                            .get("chatgpt-account-id")
                            .and_then(|value| value.to_str().ok()),
                        Some("account-123")
                    );
                    assert_eq!(
                        request
                            .headers()
                            .get("session-id")
                            .and_then(|value| value.to_str().ok()),
                        Some("thread-123")
                    );
                    assert_eq!(
                        request
                            .headers()
                            .get("thread-id")
                            .and_then(|value| value.to_str().ok()),
                        Some("thread-123")
                    );
                    let mut request_body = String::new();
                    smol::io::AsyncReadExt::read_to_string(
                        &mut request.into_body(),
                        &mut request_body,
                    )
                    .await?;
                    let request_body: serde_json::Value = serde_json::from_str(&request_body)?;
                    assert_eq!(
                        request_body["context_management"],
                        serde_json::json!([{
                            "type": "compaction",
                            "compact_threshold": 100_000,
                        }])
                    );
                    compaction_request_count.fetch_add(1, Ordering::SeqCst);
                    Ok(http_client::Response::builder()
                        .status(200)
                        .body(http_client::AsyncBody::from(compaction_response_stream()))?)
                }
            }
        });

        let http: Arc<dyn HttpClient> = http_client;
        let mut credentials = make_fresh_credentials();
        credentials.account_id = Some("account-123".to_string());
        let state = make_state(http, Some(credentials), cx);
        let language_model = language_model(&ChatGptModel::Gpt55);
        assert!(language_model.supports_server_side_compaction());
        assert!(language_model.supports_explicit_compaction());
        let request_limiter = RateLimiter::new(DEFAULT_MODEL_CONCURRENCY);

        let request = LanguageModelRequest {
            messages: vec![language_model::LanguageModelRequestMessage {
                role: language_model::Role::User,
                content: vec![language_model::MessageContent::Text("Hello".into())],
                cache: false,
                reasoning_details: None,
            }],
            compact_at_tokens: Some(100_000),
            thread_id: Some("thread-123".to_string()),
            ..Default::default()
        };
        let async_cx = cx.to_async();
        let events = stream_completion(
            &ChatGptModel::Gpt55,
            &state,
            &request_limiter,
            request,
            &async_cx,
        )
        .await
        .expect("响应流应启动")
        .collect::<Vec<_>>()
        .await;

        assert_eq!(compaction_request_count.load(Ordering::SeqCst), 1);
        assert!(matches!(
            events.first(),
            Some(Ok(LanguageModelCompletionEvent::Compaction(
                language_model::CompactionUpdate::Started
            )))
        ));
        let Some(Ok(LanguageModelCompletionEvent::Compaction(
            language_model::CompactionUpdate::Finished(
                language_model::CompactedContext::ProviderState(compaction_state),
            ),
        ))) = events.get(1)
        else {
            panic!("期望流式提供程序压缩状态");
        };
        assert_eq!(compaction_state.provider_id(), &PROVIDER_ID);
        let items = open_ai::responses::provider_compaction_items(&compaction_state, &PROVIDER_ID)
            .expect("压缩状态应可解析")
            .expect("压缩状态应由订阅提供程序拥有");
        assert_eq!(
            items,
            vec![serde_json::json!({
                "type": "compaction",
                "id": "cmp_1",
                "encrypted_content": "opaque-state",
            })]
        );
    }

    #[gpui::test]
    async fn test_explicit_compaction_streams_with_codex_compaction_trigger(
        cx: &mut TestAppContext,
    ) {
        let http_client = FakeHttpClient::create(move |request| async move {
            assert_eq!(
                request.uri().to_string(),
                "https://chatgpt.com/backend-api/codex/responses"
            );
            assert_eq!(
                request
                    .headers()
                    .get("session-id")
                    .and_then(|value| value.to_str().ok()),
                Some("thread-123")
            );
            assert_eq!(
                request
                    .headers()
                    .get("thread-id")
                    .and_then(|value| value.to_str().ok()),
                Some("thread-123")
            );
            let mut request_body = String::new();
            smol::io::AsyncReadExt::read_to_string(&mut request.into_body(), &mut request_body)
                .await?;
            let request_body: serde_json::Value = serde_json::from_str(&request_body)?;
            assert!(request_body.get("context_management").is_none());
            assert_eq!(
                request_body["input"]
                    .as_array()
                    .and_then(|input| input.last()),
                Some(&serde_json::json!({"type": "compaction_trigger"}))
            );
            Ok(http_client::Response::builder()
                .status(200)
                .body(http_client::AsyncBody::from(compaction_response_stream()))?)
        });

        let http: Arc<dyn HttpClient> = http_client;
        let state = make_state(http, Some(make_fresh_credentials()), cx);
        let request_limiter = RateLimiter::new(DEFAULT_MODEL_CONCURRENCY);
        let request = LanguageModelRequest {
            messages: vec![language_model::LanguageModelRequestMessage {
                role: language_model::Role::User,
                content: vec![language_model::MessageContent::Text("Hello".into())],
                cache: false,
                reasoning_details: None,
            }],
            compact_at_tokens: Some(100_000),
            thread_id: Some("thread-123".to_string()),
            ..Default::default()
        };

        let result = compact(
            &ChatGptModel::Gpt55,
            &state,
            &request_limiter,
            request,
            &cx.to_async(),
        )
        .await
        .expect("手动压缩应成功");
        let language_model::CompactedContext::ProviderState(compaction_state) = result.context
        else {
            panic!("预期提供商压缩状态");
        };
        let items = open_ai::responses::provider_compaction_items(&compaction_state, &PROVIDER_ID)
            .expect("压缩状态应可解析")
            .expect("压缩状态应由订阅提供程序拥有");
        assert_eq!(
            items,
            vec![serde_json::json!({
                "type": "compaction",
                "id": "cmp_1",
                "encrypted_content": "opaque-state",
            })]
        );
    }

    fn compaction_response_stream() -> String {
        let compaction_item = serde_json::json!({
            "type": "compaction",
            "id": "cmp_1",
            "encrypted_content": "opaque-state",
        });
        [
            serde_json::json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": compaction_item,
            }),
            serde_json::json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": compaction_item,
            }),
            serde_json::json!({
                "type": "response.completed",
                "response": {
                    "status": "completed",
                    "output": [],
                },
            }),
        ]
        .into_iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect()
    }

    struct FakeCredentialsProvider {
        storage: Mutex<Option<(String, Vec<u8>)>>,
    }

    impl FakeCredentialsProvider {
        fn new() -> Self {
            Self {
                storage: Mutex::new(None),
            }
        }
    }

    impl CredentialsProvider for FakeCredentialsProvider {
        fn read_credentials<'a>(
            &'a self,
            _url: &'a str,
            _cx: &'a AsyncApp,
        ) -> Pin<Box<dyn Future<Output = Result<Option<(String, Vec<u8>)>>> + 'a>> {
            Box::pin(async { Ok(self.storage.lock().clone()) })
        }

        fn write_credentials<'a>(
            &'a self,
            _url: &'a str,
            username: &'a str,
            password: &'a [u8],
            _cx: &'a AsyncApp,
        ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
            self.storage
                .lock()
                .replace((username.to_string(), password.to_vec()));
            Box::pin(async { Ok(()) })
        }

        fn delete_credentials<'a>(
            &'a self,
            _url: &'a str,
            _cx: &'a AsyncApp,
        ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
            *self.storage.lock() = None;
            Box::pin(async { Ok(()) })
        }
    }

    fn make_state(
        http_client: Arc<dyn HttpClient>,
        credentials: Option<CodexCredentials>,
        cx: &mut TestAppContext,
    ) -> Entity<State> {
        make_state_with_credentials_provider(
            http_client,
            credentials,
            Arc::new(FakeCredentialsProvider::new()),
            cx,
        )
    }

    fn make_state_with_credentials_provider(
        http_client: Arc<dyn HttpClient>,
        credentials: Option<CodexCredentials>,
        credentials_provider: Arc<dyn CredentialsProvider>,
        cx: &mut TestAppContext,
    ) -> Entity<State> {
        cx.new(|_cx| State {
            credentials,
            quota: None,
            sign_in_state: SignInState::Idle,
            refresh_task: None,
            load_task: None,
            credentials_provider,
            http_client,
            client_version: "0.0.0".into(),
            available_models: ChatGptModel::all(),
            auth_generation: 0,
            model_catalog_generation: 0,
            is_refreshing_model_catalog: false,
            last_auth_error: None,
            last_model_catalog_error: None,
        })
    }

    fn make_expired_credentials() -> CodexCredentials {
        CodexCredentials {
            access_token: "old_access".to_string(),
            refresh_token: "old_refresh".to_string(),
            expires_at_ms: 0,
            account_id: None,
            email: None,
        }
    }

    fn make_fresh_credentials() -> CodexCredentials {
        CodexCredentials {
            access_token: "fresh_access".to_string(),
            refresh_token: "fresh_refresh".to_string(),
            expires_at_ms: now_ms() + 3_600_000,
            account_id: None,
            email: None,
        }
    }

    fn fake_token_response() -> String {
        serde_json::json!({
            "access_token": "fresh_access",
            "refresh_token": "fresh_refresh",
            "expires_in": 3600
        })
        .to_string()
    }

    fn recovered_catalog_response() -> Result<http_client::Response<AsyncBody>> {
        Ok(http_client::Response::builder()
            .status(200)
            .body(AsyncBody::from(
                serde_json::json!({
                    "models": [{
                        "slug": "gpt-recovered-model",
                        "display_name": "Recovered Model",
                        "visibility": "list",
                        "priority": 0
                    }]
                })
                .to_string(),
            ))?)
    }
}
