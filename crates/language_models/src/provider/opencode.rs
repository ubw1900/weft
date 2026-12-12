use super::opencode_auth::{CREDENTIALS_KEY, Device, Session};
use crate::model_monitor::ObservedHttpClient;
use anyhow::{Context as _, Result, anyhow, bail};
use collections::{BTreeMap, HashMap};
use credentials_provider::CredentialsProvider;
use fs::Fs;
use futures::{
    AsyncReadExt, FutureExt, StreamExt,
    future::{BoxFuture, Shared},
};
use gpui::{App, AsyncApp, BackgroundExecutor, Context, Entity, SharedString, Task, Window};
use http_client::{AsyncBody, CustomHeaders, HttpClient, Method, Request, http};
use language_model::{
    ApiKeyConfiguration, ApiKeyState, AuthenticateError, EnvVar, IconOrSvg, LanguageModel,
    LanguageModelClient, LanguageModelCompletionError, LanguageModelCompletionStream,
    LanguageModelEffortLevel, LanguageModelId, LanguageModelName, LanguageModelProvider,
    LanguageModelProviderId, LanguageModelProviderName, LanguageModelProviderState,
    LanguageModelRequest, LanguageModelToolChoiceSupport, ModelRateLimiters, ProviderSettingsView,
    ReasoningEffort, SubPageProviderSettings, env_var, unavailable_error,
};
use opencode::catalog::{DiscoveredModel, MODEL_CATALOG_URL as RICH_MODEL_CATALOG_URL};
use opencode::{ApiProtocol, INFERENCE_URL, OPENCODE_API_URL, OpenCodeSubscription};
pub use settings::OpenCodeApiProtocol;
pub use settings::OpenCodeAvailableModel as AvailableModel;
use settings::{Settings, SettingsStore, update_settings_file};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
    time::{Duration, SystemTime},
};
use ui::{
    Banner, ButtonLink, ConfiguredApiCard, Severity, Switch, SwitchLabelPosition, ToggleState,
    prelude::*,
};
use util::ResultExt;

fn reasoning_effort_display(effort: ReasoningEffort) -> (&'static str, &'static str) {
    match effort {
        ReasoningEffort::None => ("无", "none"),
        ReasoningEffort::Minimal => ("最低", "minimal"),
        ReasoningEffort::Low => ("低", "low"),
        ReasoningEffort::Medium => ("中", "medium"),
        ReasoningEffort::High => ("高", "high"),
        ReasoningEffort::XHigh => ("极高", "xhigh"),
        ReasoningEffort::Max => ("最大", "max"),
    }
}

fn model_supports_thinking(model: &opencode::Model) -> bool {
    model
        .supported_reasoning_effort_levels()
        .is_some_and(|levels| levels.iter().any(|effort| *effort != ReasoningEffort::None))
}

pub(crate) const PROVIDER_ID: LanguageModelProviderId = LanguageModelProviderId::new("opencode");
const PROVIDER_NAME: LanguageModelProviderName = LanguageModelProviderName::new("OpenCode");

const API_KEY_ENV_VAR_NAME: &str = "OPENCODE_API_KEY";
static API_KEY_ENV_VAR: LazyLock<EnvVar> = env_var!(API_KEY_ENV_VAR_NAME);
const OPENCODE_SESSION_HEADER_NAME: &str = "x-opencode-session";
const MODEL_CATALOG_RESPONSE_LIMIT_BYTES: u64 = 8 * 1024 * 1024;
const MODEL_CATALOG_FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const MODEL_CATALOG_DISK_FRESHNESS: Duration = Duration::from_secs(5 * 60);
const MODEL_CATALOG_REFRESH_INTERVAL: Duration = Duration::from_secs(60 * 60);
pub(crate) const RESERVED_HEADER_NAMES: &[&str] = &[OPENCODE_SESSION_HEADER_NAME];

#[derive(Default, Clone, Debug, PartialEq)]
pub struct OpenCodeSettings {
    pub api_url: String,
    pub available_models: Vec<AvailableModel>,
    pub custom_headers: CustomHeaders,
    pub show_zen_models: bool,
    pub show_go_models: bool,
}

pub struct OpenCodeLanguageModelProvider {
    http_client: Arc<dyn HttpClient>,
    state: Entity<State>,
    request_limiters: ModelRateLimiters,
}

pub struct State {
    session: Option<Session>,
    refresh_task: Option<Shared<Task<Result<Arc<str>, Arc<anyhow::Error>>>>>,
    login_task: Option<Task<()>>,
    challenge: Option<(String, String)>,
    auth_error: Option<SharedString>,
    updating_credentials: bool,
    use_api_key: bool,
    api_key_state: ApiKeyState,
    credentials_provider: Arc<dyn CredentialsProvider>,
    http_client: Arc<dyn HttpClient>,
    discovered_models: HashMap<OpenCodeSubscription, Vec<DiscoveredModel>>,
    fetch_models_errors: HashMap<OpenCodeSubscription, SharedString>,
    fetch_models_task: Option<Task<()>>,
    refresh_models_task: Option<Task<()>>,
    cache_path: PathBuf,
    fs: Arc<dyn Fs>,
}

impl State {
    fn is_authenticated(&self) -> bool {
        self.session.is_some() || self.api_key_state.has_key()
    }

    fn sign_in(&mut self, cx: &mut Context<Self>) {
        if self.login_task.is_some() || self.updating_credentials || self.is_authenticated() {
            return;
        }
        let client = self.http_client.clone();
        let provider = self.credentials_provider.clone();
        self.auth_error = None;
        self.login_task = Some(cx.spawn(async move |this, cx| {
            let result = async {
                let device = Device::start(client.as_ref()).await?;
                let url = device.verification_url()?;
                this.update(cx, |state, cx| {
                    cx.open_url(&url);
                    state.challenge = Some((device.user_code.clone(), url));
                    cx.notify();
                })?;
                let session = device.wait(client.as_ref(), cx).await?;
                this.update(cx, |state, cx| {
                    state.challenge = None;
                    cx.notify();
                })?;
                session.save(provider.as_ref(), cx).await?;
                anyhow::Ok(session)
            }
            .await;
            this.update(cx, |state, cx| {
                state.login_task = None;
                state.challenge = None;
                match result {
                    Ok(session) => {
                        state.session = Some(session);
                        state.restart_fetch_models_task(cx);
                    }
                    Err(error) => state.auth_error = Some(format!("{error:#}").into()),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn sign_out(&mut self, cx: &mut Context<Self>) -> Task<Result<()>> {
        if self.updating_credentials {
            return Task::ready(Ok(()));
        }
        self.updating_credentials = true;
        let provider = self.credentials_provider.clone();
        let refresh = self.refresh_task.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            // A rotating refresh may still be writing the next credential.
            if let Some(refresh) = refresh {
                refresh.await.log_err();
            }
            let result = provider.delete_credentials(CREDENTIALS_KEY, cx).await;
            this.update(cx, |state, cx| {
                state.updating_credentials = false;
                if let Err(error) = &result {
                    state.auth_error = Some(format!("无法退出 OpenCode：{error}").into());
                } else {
                    state.session = None;
                    state.auth_error = None;
                    state.clear_models();
                }
                cx.notify();
            })?;
            result
        })
    }

    fn access_token(&mut self, cx: &mut Context<Self>) -> Task<Result<Arc<str>>> {
        if self.updating_credentials {
            return Task::ready(Err(anyhow!("正在更新 OpenCode 凭据")));
        }
        let Some(session) = &self.session else {
            return Task::ready(Err(anyhow!("请重新登录 OpenCode")));
        };
        if let Some(token) = session.access_token() {
            return Task::ready(Ok(token));
        }
        // Console refresh tokens are single-use. Every concurrent model request must await the same rotation.
        let task = if let Some(task) = &self.refresh_task {
            task.clone()
        } else {
            let refresh = session.refresh(self.http_client.clone());
            let provider = self.credentials_provider.clone();
            let task = cx
                .spawn(async move |this, cx| {
                    let result = async {
                        let session = refresh.await?;
                        let saved = session.save(provider.as_ref(), cx).await;
                        let token = session.access_token();
                        this.update(cx, |state, _| state.session = Some(session))?;
                        saved?;
                        token.context("OpenCode 登录凭据已过期")
                    }
                    .await;
                    this.update(cx, |state, cx| {
                        state.refresh_task = None;
                        state.auth_error = result
                            .as_ref()
                            .err()
                            .map(|error| format!("{error:#}").into());
                        cx.notify();
                    })
                    .log_err();
                    result.map_err(Arc::new)
                })
                .shared();
            self.refresh_task = Some(task.clone());
            task
        };
        cx.spawn(async move |_, _| task.await.map_err(|error| anyhow!("{error:#}")))
    }

    fn clear_models(&mut self) {
        self.fetch_models_task = None;
        self.refresh_models_task = None;
        self.discovered_models.clear();
        self.fetch_models_errors.clear();
    }

    fn set_api_key(&mut self, api_key: Option<String>, cx: &mut Context<Self>) -> Task<Result<()>> {
        let credentials_provider = self.credentials_provider.clone();
        let api_url = OpenCodeLanguageModelProvider::api_url(cx);
        self.clear_models();
        self.auth_error = None;
        self.use_api_key = api_key.is_some();
        self.updating_credentials = true;
        let task = self.api_key_state.store(
            api_url,
            api_key,
            |this| &mut this.api_key_state,
            credentials_provider,
            cx,
        );
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |state, cx| {
                state.updating_credentials = false;
                state.restart_fetch_models_task(cx);
                cx.notify();
            })?;
            result
        })
    }

    fn authenticate(&mut self, cx: &mut Context<Self>) -> Task<Result<(), AuthenticateError>> {
        if self.session.is_some() || self.login_task.is_some() || self.updating_credentials {
            return Task::ready(Ok(()));
        }
        self.updating_credentials = true;
        let provider = self.credentials_provider.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = async {
                if let Some(session) = Session::load(provider.as_ref(), cx).await? {
                    this.update(cx, |state, _| state.session = Some(session))?;
                } else {
                    this.update(cx, |state, cx| {
                        state.api_key_state.load_if_needed(
                            OpenCodeLanguageModelProvider::api_url(cx),
                            |state| &mut state.api_key_state,
                            provider,
                            cx,
                        )
                    })?
                    .await?;
                }
                Ok::<_, AuthenticateError>(())
            }
            .await;
            this.update(cx, |state, cx| {
                state.updating_credentials = false;
                state.auth_error = result.as_ref().err().map(|error| error.to_string().into());
                state.restart_fetch_models_task(cx);
                cx.notify();
            })?;
            result
        })
    }

    fn restart_fetch_models_task(&mut self, cx: &mut Context<Self>) {
        self.fetch_models_task = None;
        self.refresh_models_task = None;
        if !self.is_authenticated() {
            cx.notify();
            return;
        }
        let http_client = self.http_client.clone();
        let fs = self.fs.clone();
        let cache_path = self.cache_path.clone();
        let executor = cx.background_executor().clone();
        self.fetch_models_task = Some(cx.spawn(async move |this, cx| {
            let cached_catalog = load_cached_catalog(fs.as_ref(), &cache_path).await;
            if let Ok(Some((catalog, _))) = &cached_catalog {
                let results = catalog_results(Ok(catalog));
                this.update(cx, |this, cx| {
                    apply_discovery_results(
                        &mut this.discovered_models,
                        &mut this.fetch_models_errors,
                        results,
                    );
                    cx.notify();
                })
                .ok();
            }

            if cached_catalog
                .as_ref()
                .ok()
                .and_then(|catalog| catalog.as_ref())
                .is_some_and(|(_, is_fresh)| *is_fresh)
            {
                this.update(cx, |this, _| this.fetch_models_task = None)
                    .ok();
                return;
            }

            let catalog = fetch_model_catalog(http_client, executor).await;
            let results = catalog_results(catalog.as_ref().map(String::as_str));
            if results.iter().all(|(_, result)| result.is_ok())
                && let Ok(catalog) = catalog
                && let Err(error) = store_cached_catalog(fs.as_ref(), cache_path, catalog).await
            {
                log::warn!("缓存 OpenCode 模型目录失败: {error:#}");
            }
            this.update(cx, |this, cx| {
                apply_discovery_results(
                    &mut this.discovered_models,
                    &mut this.fetch_models_errors,
                    results,
                );
                this.fetch_models_task = None;
                cx.notify();
            })
            .ok();
        }));

        let http_client = self.http_client.clone();
        let fs = self.fs.clone();
        let cache_path = self.cache_path.clone();
        let executor = cx.background_executor().clone();
        self.refresh_models_task = Some(cx.spawn(async move |this, cx| {
            loop {
                executor.timer(MODEL_CATALOG_REFRESH_INTERVAL).await;
                let catalog = fetch_model_catalog(http_client.clone(), executor.clone()).await;
                let results = catalog_results(catalog.as_ref().map(String::as_str));
                if results.iter().all(|(_, result)| result.is_ok())
                    && let Ok(catalog) = catalog
                    && let Err(error) =
                        store_cached_catalog(fs.as_ref(), cache_path.clone(), catalog).await
                {
                    log::warn!("缓存 OpenCode 模型目录失败: {error:#}");
                }
                if this
                    .update(cx, |this, cx| {
                        apply_discovery_results(
                            &mut this.discovered_models,
                            &mut this.fetch_models_errors,
                            results,
                        );
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
    }
}

fn catalog_results(
    catalog: Result<&str, &anyhow::Error>,
) -> [(OpenCodeSubscription, Result<Vec<DiscoveredModel>>); 2] {
    [OpenCodeSubscription::Zen, OpenCodeSubscription::Go].map(|subscription| {
        let result = catalog
            .map_err(|error| anyhow!("{error:#}"))
            .and_then(|catalog| parse_discovered_models(catalog, subscription));
        if let Err(error) = &result {
            log::warn!(
                "获取 OpenCode {} 模型失败:{error:#}",
                subscription.display_name()
            );
        }
        (subscription, result)
    })
}

async fn load_cached_catalog(fs: &dyn Fs, path: &Path) -> Result<Option<(String, bool)>> {
    let Some(metadata) = fs.metadata(path).await? else {
        return Ok(None);
    };
    let catalog = fs.load(path).await?;
    for subscription in [OpenCodeSubscription::Zen, OpenCodeSubscription::Go] {
        parse_discovered_models(&catalog, subscription)?;
    }
    let is_fresh = SystemTime::now()
        .duration_since(metadata.mtime.timestamp_for_user())
        .is_ok_and(|age| age < MODEL_CATALOG_DISK_FRESHNESS);
    Ok(Some((catalog, is_fresh)))
}

async fn store_cached_catalog(fs: &dyn Fs, path: PathBuf, catalog: String) -> Result<()> {
    let mut catalog = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&catalog)?;
    catalog.retain(|provider, _| matches!(provider.as_str(), "opencode" | "opencode-go"));
    if let Some(parent) = path.parent() {
        fs.create_dir(parent).await?;
    }
    fs.atomic_write(path, serde_json::to_string(&catalog)?)
        .await
}

fn apply_discovery_results(
    discovered_models: &mut HashMap<OpenCodeSubscription, Vec<DiscoveredModel>>,
    fetch_models_errors: &mut HashMap<OpenCodeSubscription, SharedString>,
    results: [(OpenCodeSubscription, Result<Vec<DiscoveredModel>>); 2],
) {
    for (subscription, result) in results {
        match result {
            Ok(models) => {
                discovered_models.insert(subscription, models);
                fetch_models_errors.remove(&subscription);
            }
            Err(error) => {
                fetch_models_errors.insert(subscription, format!("{error:#}").into());
            }
        }
    }
}

impl OpenCodeLanguageModelProvider {
    pub fn new(
        http_client: Arc<dyn HttpClient>,
        credentials_provider: Arc<dyn CredentialsProvider>,
        cx: &mut App,
    ) -> Self {
        Self::new_with_cache(
            http_client,
            credentials_provider,
            <dyn Fs>::global(cx),
            paths::temp_dir().join("opencode").join("models.json"),
            cx,
        )
    }

    fn new_with_cache(
        http_client: Arc<dyn HttpClient>,
        credentials_provider: Arc<dyn CredentialsProvider>,
        fs: Arc<dyn Fs>,
        cache_path: PathBuf,
        cx: &mut App,
    ) -> Self {
        let state = cx.new(|cx| {
            cx.observe_global::<SettingsStore>({
                let mut last_api_url = Self::api_url(cx);
                move |this: &mut State, cx| {
                    let api_url = Self::api_url(cx);
                    if api_url != last_api_url && this.session.is_none() {
                        last_api_url = api_url;
                        this.clear_models();
                        this.authenticate(cx).detach();
                    }
                    cx.notify();
                }
            })
            .detach();
            State {
                session: None,
                refresh_task: None,
                login_task: None,
                challenge: None,
                auth_error: None,
                updating_credentials: false,
                use_api_key: false,
                api_key_state: ApiKeyState::new(Self::api_url(cx), (*API_KEY_ENV_VAR).clone()),
                credentials_provider,
                http_client: http_client.clone(),
                discovered_models: HashMap::default(),
                fetch_models_errors: HashMap::default(),
                fetch_models_task: None,
                refresh_models_task: None,
                cache_path,
                fs,
            }
        });

        Self {
            // Only completion requests may be recorded; OAuth request bodies contain credentials.
            http_client: ObservedHttpClient::new(http_client),
            state,
            request_limiters: ModelRateLimiters::default(),
        }
    }

    /// Every model this provider offers, keyed by id: discovered models of
    /// enabled subscriptions, with settings entries added or overriding them.
    fn opencode_models(
        &self,
        cx: &App,
    ) -> BTreeMap<String, (DiscoveredModel, OpenCodeSubscription)> {
        let mut models: BTreeMap<String, (DiscoveredModel, OpenCodeSubscription)> =
            BTreeMap::default();
        let settings = Self::settings(cx);

        let discovered_models = &self.state.read(cx).discovered_models;
        for subscription in [OpenCodeSubscription::Zen, OpenCodeSubscription::Go] {
            if Self::subscription_enabled(subscription, cx) {
                if let Some(discovered) = discovered_models.get(&subscription) {
                    for model in discovered {
                        let key = model_id(&model.model, subscription);
                        models.insert(key, (model.clone(), subscription));
                    }
                }
            }
        }

        for model in &settings.available_models {
            let protocol = match model.protocol {
                Some(OpenCodeApiProtocol::Anthropic) => ApiProtocol::Anthropic,
                Some(OpenCodeApiProtocol::OpenAiResponses) => ApiProtocol::OpenAiResponses,
                Some(OpenCodeApiProtocol::OpenAiChat) => ApiProtocol::OpenAiChat,
                Some(OpenCodeApiProtocol::Google) => ApiProtocol::Google,
                None => ApiProtocol::OpenAiChat, // default fallback
            };
            let subscription = match model.subscription {
                Some(settings::OpenCodeModelSubscription::Go) => OpenCodeSubscription::Go,
                Some(settings::OpenCodeModelSubscription::Zen) | None => OpenCodeSubscription::Zen,
            };
            if !Self::subscription_enabled(subscription, cx) {
                continue;
            }
            let custom_model = opencode::Model::new(
                model.name.clone(),
                model.display_name.clone(),
                model.max_tokens,
                model.max_output_tokens,
                protocol,
                model.reasoning_effort_levels.clone(),
                model.custom_model_api_url.clone(),
                model.interleaved_reasoning,
            );
            let key = model_id(&custom_model, subscription);
            models.insert(
                key,
                (
                    DiscoveredModel {
                        supports_images: true,
                        supports_thinking: model_supports_thinking(&custom_model),
                        model: custom_model,
                    },
                    subscription,
                ),
            );
        }

        models
    }

    /// The current configuration of `model` and the subscription serving it,
    /// if this provider still offers it.
    fn config(
        &self,
        model: &LanguageModel,
        cx: &App,
    ) -> Result<(DiscoveredModel, OpenCodeSubscription), LanguageModelCompletionError> {
        self.opencode_models(cx)
            .remove(model.id.0.as_ref())
            .ok_or_else(|| unavailable_error(model))
    }

    fn base_api_url(
        &self,
        config: &DiscoveredModel,
        subscription: OpenCodeSubscription,
        cx: &AsyncApp,
    ) -> SharedString {
        if let Some(url) = config.model.custom_model_api_url() {
            if !url.is_empty() {
                return url.to_string().into();
            }
        }

        // Combine base URL with subscription path suffix
        let base = self
            .state
            .read_with(cx, |_, cx| OpenCodeLanguageModelProvider::api_url(cx));

        let suffix = subscription.api_path_suffix();
        let base_str = base.as_ref().trim_end_matches('/');
        format!("{}{}", base_str, suffix).into()
    }

    fn custom_headers(&self, cx: &AsyncApp) -> CustomHeaders {
        self.state.read_with(cx, |_, cx| {
            OpenCodeLanguageModelProvider::settings(cx)
                .custom_headers
                .clone()
        })
    }

    pub fn settings(cx: &App) -> &OpenCodeSettings {
        &crate::AllLanguageModelSettings::get_global(cx).opencode
    }

    fn subscription_enabled(subscription: OpenCodeSubscription, cx: &App) -> bool {
        let settings = Self::settings(cx);
        match subscription {
            OpenCodeSubscription::Zen => settings.show_zen_models,
            OpenCodeSubscription::Go => settings.show_go_models,
        }
    }

    fn api_url(cx: &App) -> SharedString {
        let api_url = &Self::settings(cx).api_url;
        if api_url.is_empty() {
            OPENCODE_API_URL.into()
        } else {
            SharedString::new(api_url.as_str())
        }
    }
}

impl LanguageModelProviderState for OpenCodeLanguageModelProvider {
    type ObservableEntity = State;

    fn observable_entity(&self) -> Option<Entity<Self::ObservableEntity>> {
        Some(self.state.clone())
    }
}

impl LanguageModelProvider for OpenCodeLanguageModelProvider {
    fn id(&self) -> LanguageModelProviderId {
        PROVIDER_ID
    }

    fn name(&self) -> LanguageModelProviderName {
        PROVIDER_NAME
    }

    fn icon(&self) -> IconOrSvg {
        IconOrSvg::Icon(IconName::AiOpenCode)
    }

    fn default_model(&self, _cx: &App) -> Option<LanguageModel> {
        None
    }

    fn default_fast_model(&self, _cx: &App) -> Option<LanguageModel> {
        None
    }

    fn provided_models(&self, cx: &App) -> Vec<LanguageModel> {
        if !self.is_added(cx) {
            return Vec::new();
        }
        self.opencode_models(cx)
            .values()
            .map(|(model, subscription)| language_model(model, *subscription))
            .collect()
    }

    fn is_authenticated(&self, cx: &App) -> bool {
        self.state.read(cx).is_authenticated()
    }

    fn authenticate(&self, cx: &mut App) -> Task<Result<(), AuthenticateError>> {
        self.state.update(cx, |state, cx| state.authenticate(cx))
    }

    fn refresh_models(&self, cx: &mut App) {
        self.state
            .update(cx, |state, cx| state.restart_fetch_models_task(cx));
    }

    fn is_added(&self, cx: &App) -> bool {
        self.is_authenticated(cx)
    }

    fn remove(&self, cx: &mut App) -> Task<Result<()>> {
        self.state.update(cx, |state, cx| {
            if state.session.is_some() {
                state.sign_out(cx)
            } else {
                state.set_api_key(None, cx)
            }
        })
    }

    fn authentication_error_message(&self) -> SharedString {
        "OpenCode 授权无效或已过期，请在模型配置中重新登录或更新 API 密钥。".into()
    }

    fn missing_credentials_error_message(&self) -> SharedString {
        "请在模型配置中登录 OpenCode 或设置 API 密钥。".into()
    }

    fn set_api_key(&self, api_key: Option<String>, cx: &mut App) -> Task<Result<()>> {
        self.state
            .update(cx, |state, cx| state.set_api_key(api_key, cx))
    }

    fn settings_view(&self, cx: &mut App) -> Option<ProviderSettingsView> {
        let state = self.state.clone();
        let settings = SubPageProviderSettings::new(move |_, cx| {
            cx.new(|cx| {
                cx.observe(&state, |_, _, cx| cx.notify()).detach();
                ConfigurationView {
                    state: state.clone(),
                }
            })
            .into()
        });
        let state = self.state.read(cx);
        let key = &state.api_key_state;
        if state.session.is_some()
            || state.updating_credentials
            || (!state.use_api_key && !key.has_key())
        {
            return Some(ProviderSettingsView::SubPage(settings));
        }
        let mut config = ApiKeyConfiguration::new(
            key.has_key(),
            key.is_from_env_var(),
            key.env_var_name().clone(),
            "https://opencode.ai/console".into(),
        );
        config.additional_settings = Some(settings.create_view);
        Some(ProviderSettingsView::ApiKey(config))
    }
}

impl LanguageModelClient for OpenCodeLanguageModelProvider {
    fn stream_completion(
        &self,
        model: &LanguageModel,
        request: LanguageModelRequest,
        cx: &AsyncApp,
    ) -> BoxFuture<'static, Result<LanguageModelCompletionStream, LanguageModelCompletionError>>
    {
        let (config, subscription) = match cx.update(|cx| self.config(model, cx)) {
            Ok(config) => config,
            Err(error) => return async move { Err(error) }.boxed(),
        };
        let request_limiter = self.request_limiters.for_model(&model.id);
        let browser_login = self.state.read_with(cx, |state, _| state.session.is_some());
        let http_client: Arc<dyn HttpClient> = Arc::new(InjectHeaderClient {
            inner: self.http_client.clone(),
            browser_login,
            name: http::HeaderName::from_static(OPENCODE_SESSION_HEADER_NAME),
            value: opencode_session_header_value(request.thread_id.as_deref()),
        });
        // Browser credentials are scoped to Console, never a custom provider or model URL.
        let (api_url, extra_headers, token) = if browser_login {
            let url = format!("{INFERENCE_URL}{}", subscription.api_path_suffix());
            let token = cx.update(|cx| self.state.update(cx, State::access_token));
            (SharedString::from(url), CustomHeaders::default(), token)
        } else {
            let key = self
                .state
                .read_with(cx, |state, cx| state.api_key_state.key(&Self::api_url(cx)));
            (
                self.base_api_url(&config, subscription, cx),
                self.custom_headers(cx),
                Task::ready(key.context("请登录 OpenCode 或设置 API 密钥")),
            )
        };
        let executor = cx.background_executor().clone();
        let stream_in_background = config.model.protocol() != ApiProtocol::Google;
        async move {
            let api_key = token.await?;
            let stream = request_limiter
                .stream(async move {
                    opencode::completion::stream_completion(
                        http_client.as_ref(),
                        opencode::completion::CompletionConfig {
                            model: &config,
                            api_url: &api_url,
                            api_key: &api_key,
                            provider_id: PROVIDER_ID,
                            provider_name: PROVIDER_NAME,
                            custom_headers: &extra_headers,
                        },
                        request,
                    )
                    .await
                })
                .await?;
            Ok(if stream_in_background {
                language_model::stream_in_background(stream.boxed(), executor)
            } else {
                stream.boxed()
            })
        }
        .boxed()
    }
}

struct InjectHeaderClient {
    inner: Arc<dyn HttpClient>,
    browser_login: bool,
    name: http::HeaderName,
    value: http::HeaderValue,
}

impl HttpClient for InjectHeaderClient {
    fn user_agent(&self) -> Option<&http::HeaderValue> {
        self.inner.user_agent()
    }

    fn proxy(&self) -> Option<&http_client::Url> {
        self.inner.proxy()
    }

    fn send(
        &self,
        mut req: http::Request<AsyncBody>,
    ) -> futures::future::BoxFuture<'static, anyhow::Result<http::Response<AsyncBody>>> {
        if self.browser_login {
            req.headers_mut().insert(
                http::header::USER_AGENT,
                http::HeaderValue::from_static("Weft"),
            );
            // The Anthropic transport sets X-Api-Key, but Console expects a bearer token.
            if let Some(key) = req.headers_mut().remove("x-api-key") {
                let bearer = key
                    .to_str()
                    .ok()
                    .and_then(|key| http::HeaderValue::from_str(&format!("Bearer {key}")).ok());
                let Some(bearer) = bearer else {
                    return async { Err(anyhow!("OpenCode 登录令牌无效")) }.boxed();
                };
                req.headers_mut()
                    .insert(http::header::AUTHORIZATION, bearer);
            }
        }
        req.headers_mut()
            .insert(self.name.clone(), self.value.clone());
        self.inner.send(req)
    }
}

// Standalone requests do not have a conversation ID, but OpenCode requires a
// non-empty session header.
fn opencode_session_header_value(thread_id: Option<&str>) -> http::HeaderValue {
    thread_id
        .filter(|thread_id| !thread_id.is_empty())
        .and_then(|thread_id| http::HeaderValue::from_str(thread_id).ok())
        .unwrap_or_else(|| http::HeaderValue::from(rand::random::<u64>()))
}

fn model_id(model: &opencode::Model, subscription: OpenCodeSubscription) -> String {
    format!("{}/{}", subscription.id_prefix(), model.id())
}

fn language_model(model: &DiscoveredModel, subscription: OpenCodeSubscription) -> LanguageModel {
    let DiscoveredModel {
        model,
        supports_images,
        supports_thinking,
    } = model;
    let supported_effort_levels = model
        .supported_reasoning_effort_levels()
        .map(|levels| {
            let levels = levels
                .iter()
                .copied()
                .filter(|effort| *effort != ReasoningEffort::None)
                .collect::<Vec<_>>();
            if levels.is_empty() {
                return Vec::new();
            }
            let default_index = if levels.contains(&ReasoningEffort::Max) {
                [
                    ReasoningEffort::High,
                    ReasoningEffort::Medium,
                    ReasoningEffort::Low,
                    ReasoningEffort::Minimal,
                ]
                .into_iter()
                .find_map(|effort| levels.iter().position(|level| *level == effort))
                .unwrap_or(levels.len() - 1)
            } else {
                levels.len() - 1
            };
            levels
                .into_iter()
                .enumerate()
                .map(|(i, effort)| {
                    let (name, value) = reasoning_effort_display(effort);
                    LanguageModelEffortLevel {
                        name: name.into(),
                        value: value.into(),
                        is_default: i == default_index,
                        supports_disabling_thinking: None,
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    LanguageModel {
        supports_tools: model.supports_tools(),
        supports_images: *supports_images,
        supports_thinking: *supports_thinking,
        supports_disabling_thinking: model
            .supported_reasoning_effort_levels()
            .is_some_and(|levels| levels.contains(&ReasoningEffort::None)),
        supported_effort_levels: supported_effort_levels.into(),
        tool_choice_support: LanguageModelToolChoiceSupport {
            auto: true,
            any: true,
            // Google models don't support None tool choice
            none: model.protocol() != ApiProtocol::Google,
        },
        max_output_tokens: model.max_output_tokens(),
        ..LanguageModel::new(
            LanguageModelId::from(model_id(model, subscription)),
            LanguageModelName::from(format!(
                "{}: {}",
                subscription.display_name(),
                model.display_name()
            )),
            PROVIDER_ID,
            PROVIDER_NAME,
            model.max_token_count(),
        )
    }
}

fn parse_discovered_models(
    rich_catalog: &str,
    subscription: OpenCodeSubscription,
) -> Result<Vec<DiscoveredModel>> {
    opencode::catalog::parse_model_catalog(rich_catalog, subscription, None)
}

async fn fetch_model_catalog(
    client: Arc<dyn HttpClient>,
    executor: BackgroundExecutor,
) -> Result<String> {
    let fetch = fetch_catalog_resource(client.as_ref(), RICH_MODEL_CATALOG_URL).fuse();
    let timeout = executor.timer(MODEL_CATALOG_FETCH_TIMEOUT).fuse();
    futures::pin_mut!(fetch, timeout);
    futures::select_biased! {
        result = fetch => result,
        _ = timeout => bail!("OpenCode 模型目录请求超时"),
    }
}

async fn fetch_catalog_resource(client: &dyn HttpClient, url: &str) -> Result<String> {
    // Catalogs are public; completion credentials and custom headers must not be sent here.
    let request = Request::builder().method(Method::GET).uri(url);
    let mut response = client
        .send(request.body(AsyncBody::empty())?)
        .await
        .with_context(|| format!("正在请求 {url} 上的 OpenCode 目录"))?;
    if !response.status().is_success() {
        bail!("对 {url} 的 OpenCode 目录请求返回 {}", response.status());
    }
    let mut body = String::new();
    response
        .body_mut()
        .take(MODEL_CATALOG_RESPONSE_LIMIT_BYTES)
        .read_to_string(&mut body)
        .await?;
    Ok(body)
}

struct ConfigurationView {
    state: Entity<State>,
}

impl Render for ConfigurationView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = OpenCodeLanguageModelProvider::settings(cx);
        let state = self.state.read(cx);
        let mut view = v_flex().gap_2();
        if state.updating_credentials {
            return view.child(Label::new("正在更新 OpenCode 凭据…"));
        }
        if let Some(error) = &state.auth_error {
            view = view.child(
                Banner::new()
                    .severity(Severity::Error)
                    .child(Label::new(error.clone())),
            );
        }
        if state.session.is_some() {
            view = view.child(
                ConfiguredApiCard::new("opencode-sign-out", "已登录 OpenCode")
                    .button_label("退出登录")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state
                            .update(cx, State::sign_out)
                            .detach_and_log_err(cx);
                    })),
            );
        } else if !state.api_key_state.has_key() {
            if let Some((code, url)) = &state.challenge {
                return view
                    .child(Label::new(format!(
                        "在浏览器中确认验证码 {code}，并选择工作空间。"
                    )))
                    .child(ButtonLink::new("重新打开 OpenCode 授权页", url.clone()))
                    .child(
                        Button::new("opencode-cancel", "取消登录").on_click(cx.listener(
                            |this, _, _, cx| {
                                this.state.update(cx, |state, cx| {
                                    state.login_task = None;
                                    state.challenge = None;
                                    cx.notify();
                                });
                            },
                        )),
                    );
            }
            if state.login_task.is_some() {
                return view.child(Label::new("正在登录 OpenCode…"));
            }
            if !state.use_api_key {
                view = view.child(
                    Button::new("opencode-sign-in", "使用浏览器登录 OpenCode")
                        .style(ButtonStyle::Outlined)
                        .on_click(
                            cx.listener(|this, _, _, cx| this.state.update(cx, State::sign_in)),
                        ),
                );
            }
            let label = if state.use_api_key {
                "改用浏览器登录"
            } else {
                "改用 API 密钥"
            };
            view = view.child(
                Button::new("opencode-switch-auth", label)
                    .style(ButtonStyle::Subtle)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.update(cx, |state, cx| {
                            state.use_api_key = !state.use_api_key;
                            state.auth_error = None;
                            cx.notify();
                        });
                    })),
            );
        }
        for subscription in [OpenCodeSubscription::Zen, OpenCodeSubscription::Go] {
            let enabled = OpenCodeLanguageModelProvider::subscription_enabled(subscription, cx);
            let name = subscription.display_name();
            view = view.child(
                Switch::new(subscription.id_prefix(), enabled.into())
                    .full_width(true)
                    .label(format!("显示 {name} 模型"))
                    .label_position(SwitchLabelPosition::Start)
                    .on_click(move |state, _, cx| {
                        let enabled = matches!(state, ToggleState::Selected);
                        update_settings_file(<dyn Fs>::global(cx), cx, move |settings, _| {
                            let opencode = settings
                                .language_models
                                .get_or_insert_default()
                                .opencode
                                .get_or_insert_default();
                            match subscription {
                                OpenCodeSubscription::Zen => {
                                    opencode.show_zen_models = Some(enabled)
                                }
                                OpenCodeSubscription::Go => opencode.show_go_models = Some(enabled),
                            }
                        });
                    }),
            );
            if enabled
                && let Some(error) = self.state.read(cx).fetch_models_errors.get(&subscription)
            {
                view = view.child(Banner::new().severity(Severity::Error).child(Label::new(
                    format!("无法加载 OpenCode {name} 模型：{error}"),
                )));
            }
        }
        if !settings.show_zen_models && !settings.show_go_models {
            view = view.child(
                Banner::new()
                    .severity(Severity::Warning)
                    .child(Label::new("请至少启用一个订阅以使用 OpenCode。")),
            );
        }
        view
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use http_client::{FakeHttpClient, Response};
    use language_model::{LanguageModelRequestMessage, MessageContent, Role};
    use parking_lot::Mutex;

    fn test_catalog() -> &'static str {
        r#"{
            "opencode": {
                "npm": "@ai-sdk/anthropic",
                "models": {
                    "zen-model": {
                        "id": "zen-model",
                        "name": "Zen Model",
                        "tool_call": true,
                        "modalities": {"input":["text"],"output":["text"]},
                        "limit": {"context": 12345}
                    }
                }
            },
            "opencode-go": {
                "npm": "@ai-sdk/openai-compatible",
                "models": {
                    "go-model": {
                        "id": "go-model",
                        "name": "Go Model",
                        "tool_call": true,
                        "modalities": {"input":["text"],"output":["text"]},
                        "limit": {"context": 12345}
                    }
                }
            }
        }"#
    }

    #[gpui::test]
    async fn test_disk_cache_and_hourly_refresh(cx: &mut gpui::TestAppContext) {
        for (cached, stale, fail, initial_requests) in [
            (Some(test_catalog()), false, false, 0),
            (Some("not json"), false, false, 1),
            (Some(test_catalog()), true, true, 1),
            (None, false, false, 1),
        ] {
            let fs = FakeFs::new(cx.background_executor.clone());
            let cache_path = PathBuf::from("/cache/opencode/models.json");
            if let Some(cached) = cached {
                fs.create_dir(Path::new("/cache/opencode")).await.unwrap();
                fs.set_next_mtime(if stale {
                    SystemTime::now() - MODEL_CATALOG_REFRESH_INTERVAL
                } else {
                    SystemTime::now() - Duration::from_secs(1)
                });
                fs.atomic_write(cache_path.clone(), cached.to_string())
                    .await
                    .unwrap();
            }
            let requests = Arc::new(Mutex::new(0));
            let fail_request = Arc::new(Mutex::new(fail));
            let client = FakeHttpClient::create({
                let requests = requests.clone();
                let fail_request = fail_request.clone();
                move |_| {
                    *requests.lock() += 1;
                    let status = if *fail_request.lock() { 503 } else { 200 };
                    async move {
                        Ok(Response::builder().status(status).body(AsyncBody::from(
                            test_catalog().replace("zen-model", "updated-model"),
                        ))?)
                    }
                }
            });
            let provider = cx.update(|cx| {
                let settings_store = SettingsStore::test(cx);
                cx.set_global(settings_store);
                OpenCodeLanguageModelProvider::new_with_cache(
                    client,
                    Arc::new(TestCredentialsProvider),
                    fs.clone(),
                    cache_path.clone(),
                    cx,
                )
            });
            provider
                .state
                .update(cx, |state, cx| {
                    state.set_api_key(Some("secret".to_string()), cx)
                })
                .await
                .unwrap();
            cx.run_until_parked();
            assert_eq!(*requests.lock(), initial_requests);
            let expected = if initial_requests == 0 || fail {
                "zen-model"
            } else {
                "updated-model"
            };
            provider.state.read_with(cx, |state, _cx| {
                assert_eq!(
                    state.discovered_models[&OpenCodeSubscription::Zen][0]
                        .model
                        .id(),
                    expected,
                );
            });
            if fail {
                assert_eq!(fs.load(&cache_path).await.unwrap(), test_catalog());
            }

            *fail_request.lock() = false;
            cx.background_executor
                .advance_clock(MODEL_CATALOG_REFRESH_INTERVAL);
            cx.run_until_parked();
            assert_eq!(*requests.lock(), initial_requests + 1);
            provider.state.read_with(cx, |state, _cx| {
                assert_eq!(
                    state.discovered_models[&OpenCodeSubscription::Zen][0]
                        .model
                        .id(),
                    "updated-model",
                );
                assert!(state.fetch_models_errors.is_empty());
            });
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&fs.load(&cache_path).await.unwrap())
                    .unwrap(),
                serde_json::from_str::<serde_json::Value>(
                    &test_catalog().replace("zen-model", "updated-model")
                )
                .unwrap(),
            );
            drop(provider);
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    async fn test_fresh_disk_catalog_is_usable(cx: &mut gpui::TestAppContext) {
        let fs = FakeFs::new(cx.background_executor.clone());
        let cache_path = PathBuf::from("/cache/models.json");
        fs.set_next_mtime(SystemTime::now());
        fs.atomic_write(cache_path.clone(), test_catalog().to_string())
            .await
            .unwrap();

        let (catalog, is_fresh) = load_cached_catalog(fs.as_ref(), &cache_path)
            .await
            .unwrap()
            .unwrap();

        assert!(is_fresh);
        assert_eq!(catalog, test_catalog());
    }

    #[gpui::test]
    async fn test_invalid_disk_catalog_falls_back_to_network(cx: &mut gpui::TestAppContext) {
        let fs = FakeFs::new(cx.background_executor.clone());
        let cache_path = PathBuf::from("/cache/models.json");
        fs.atomic_write(cache_path.clone(), "not json".to_string())
            .await
            .unwrap();

        assert!(load_cached_catalog(fs.as_ref(), &cache_path).await.is_err());
        assert_eq!(fs.load(&cache_path).await.unwrap(), "not json");
    }

    #[gpui::test]
    async fn test_credential_change_invalidates_discovery_before_storing_key(
        cx: &mut gpui::TestAppContext,
    ) {
        let provider = cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            OpenCodeLanguageModelProvider::new_with_cache(
                FakeHttpClient::with_404_response(),
                Arc::new(TestCredentialsProvider),
                FakeFs::new(cx.background_executor().clone()),
                PathBuf::from("/cache/models.json"),
                cx,
            )
        });
        provider
            .state
            .update(cx, |state, cx| {
                state.set_api_key(Some("old-key".to_string()), cx)
            })
            .await
            .unwrap();
        provider.state.update(cx, |state, _cx| {
            state.discovered_models.insert(
                OpenCodeSubscription::Zen,
                vec![DiscoveredModel {
                    model: test_model("old-model", ApiProtocol::Anthropic),
                    supports_images: true,
                    supports_thinking: false,
                }],
            );
        });

        let store_task = provider.state.update(cx, |state, cx| {
            let task = state.set_api_key(Some("new-key".to_string()), cx);
            assert!(state.fetch_models_task.is_none());
            assert!(state.discovered_models.is_empty());
            task
        });

        store_task.await.unwrap();
    }

    #[test]
    fn test_refresh_failure_preserves_last_success_per_subscription() {
        let mut discovered_models = HashMap::default();
        discovered_models.insert(
            OpenCodeSubscription::Zen,
            vec![DiscoveredModel {
                model: test_model("old-zen", ApiProtocol::Anthropic),
                supports_images: true,
                supports_thinking: false,
            }],
        );
        discovered_models.insert(
            OpenCodeSubscription::Go,
            vec![DiscoveredModel {
                model: test_model("old-go", ApiProtocol::OpenAiChat),
                supports_images: false,
                supports_thinking: false,
            }],
        );
        let mut errors = HashMap::default();
        let new_go_model = DiscoveredModel {
            model: test_model("new-go", ApiProtocol::OpenAiChat),
            supports_images: true,
            supports_thinking: true,
        };

        apply_discovery_results(
            &mut discovered_models,
            &mut errors,
            [
                (OpenCodeSubscription::Zen, Err(anyhow!("refresh failed"))),
                (OpenCodeSubscription::Go, Ok(vec![new_go_model])),
            ],
        );

        assert_eq!(
            discovered_models[&OpenCodeSubscription::Zen][0].model.id(),
            "old-zen"
        );
        assert_eq!(
            discovered_models[&OpenCodeSubscription::Go][0].model.id(),
            "new-go"
        );
        assert!(errors.contains_key(&OpenCodeSubscription::Zen));
        assert!(!errors.contains_key(&OpenCodeSubscription::Go));
    }

    #[test]
    fn test_default_reasoning_effort() {
        use ReasoningEffort::{High, Low, Max, Medium, Minimal, XHigh};

        for (levels, expected) in [
            (vec![Low, Medium, High, XHigh, Max], Some("high")),
            (vec![Max, High, Medium], Some("high")),
            (vec![Low, Medium, Max], Some("medium")),
            (vec![Minimal, Low, Max], Some("low")),
            (vec![Minimal, Max], Some("minimal")),
            (vec![Low, High, XHigh], Some("xhigh")),
            (vec![High, Low], Some("low")),
            (vec![Max], Some("max")),
            (vec![ReasoningEffort::None], None),
            (vec![], None),
        ] {
            let model = language_model(
                &DiscoveredModel {
                    model: opencode::Model::new(
                        "test-model".to_string(),
                        None,
                        1000,
                        None,
                        ApiProtocol::OpenAiChat,
                        Some(levels),
                        None,
                        false,
                    ),
                    supports_images: false,
                    supports_thinking: true,
                },
                OpenCodeSubscription::Zen,
            );
            assert_eq!(
                model
                    .default_effort_level()
                    .map(|effort| effort.value.to_string())
                    .as_deref(),
                expected,
            );
        }
    }

    #[test]
    fn test_none_only_reasoning_does_not_enable_thinking() {
        let model = opencode::Model::new(
            "none-only".to_string(),
            None,
            1000,
            None,
            ApiProtocol::OpenAiChat,
            Some(vec![ReasoningEffort::None]),
            None,
            false,
        );

        assert!(!model_supports_thinking(&model));
    }

    #[test]
    fn test_discovery_excludes_only_explicitly_free_zen_models() -> Result<()> {
        for (cost, zen_model_count) in [
            (serde_json::json!({"input": 0, "output": 0}), 0),
            (serde_json::json!({"input": 0, "output": 1}), 1),
            (serde_json::json!({"input": 1, "output": 0}), 1),
            (serde_json::json!({"input": 1, "output": 1}), 1),
            (serde_json::json!({"input": 0}), 1),
            (serde_json::json!({"output": 0}), 1),
            (serde_json::json!({}), 1),
            (serde_json::Value::Null, 1),
        ] {
            let provider = serde_json::json!({
                "npm": "@ai-sdk/openai-compatible",
                "models": {
                    "model": {
                        "id": "model",
                        "name": "Model",
                        "tool_call": true,
                        "modalities": {"output": ["text"]},
                        "limit": {"context": 1000},
                        "cost": cost,
                    },
                },
            });
            let catalog = serde_json::json!({
                "opencode": provider,
                "opencode-go": provider,
            })
            .to_string();
            for (subscription, expected_count) in [
                (OpenCodeSubscription::Zen, zen_model_count),
                (OpenCodeSubscription::Go, 1),
            ] {
                let models = parse_discovered_models(&catalog, subscription)?;
                assert_eq!(models.len(), expected_count, "{subscription:?}: {cost}");
            }
        }
        Ok(())
    }

    #[test]
    fn test_discovery_filters_deprecated_status_per_subscription() -> Result<()> {
        for (zen_status, go_status, zen_count, go_count) in [
            (Some("deprecated"), None, 0, 1),
            (None, Some("deprecated"), 1, 0),
            (Some("active"), Some("preview"), 1, 1),
            (Some("deprecated"), Some("deprecated"), 0, 0),
        ] {
            let mut catalog = serde_json::json!({});
            for (provider_key, status) in [("opencode", zen_status), ("opencode-go", go_status)] {
                let mut model = serde_json::json!({
                    "id": "model",
                    "name": "Model",
                    "tool_call": true,
                    "modalities": {"output": ["text"]},
                    "limit": {"context": 1000},
                });
                if let Some(status) = status {
                    model["status"] = status.into();
                }
                catalog[provider_key] = serde_json::json!({
                    "npm": "@ai-sdk/openai-compatible",
                    "models": {"model": model},
                });
            }
            for (subscription, expected_count) in [
                (OpenCodeSubscription::Zen, zen_count),
                (OpenCodeSubscription::Go, go_count),
            ] {
                let models = parse_discovered_models(&catalog.to_string(), subscription)?;
                assert_eq!(models.len(), expected_count, "{subscription:?}: {catalog}",);
            }
        }
        Ok(())
    }

    #[test]
    fn test_discovery_inherits_transport_unless_model_overrides_it() -> Result<()> {
        for (model_provider, expected_protocol) in [
            (serde_json::Value::Null, ApiProtocol::OpenAiChat),
            (
                serde_json::json!({"api": "https://opencode.ai/inference/openai/v1"}),
                ApiProtocol::OpenAiChat,
            ),
            (
                serde_json::json!({"npm": "@ai-sdk/anthropic"}),
                ApiProtocol::Anthropic,
            ),
        ] {
            let provider = serde_json::json!({
                "npm": "@ai-sdk/openai-compatible",
                "models": {
                    "model": {
                        "id": "model",
                        "name": "Model",
                        "tool_call": true,
                        "modalities": {"output": ["text"]},
                        "limit": {"context": 1000},
                        "provider": model_provider,
                    },
                },
            });
            let catalog = serde_json::json!({
                "opencode": provider,
                "opencode-go": provider,
            })
            .to_string();
            for subscription in [OpenCodeSubscription::Zen, OpenCodeSubscription::Go] {
                let models = parse_discovered_models(&catalog, subscription)?;
                assert_eq!(models.len(), 1, "{subscription:?}: {model_provider}");
                assert_eq!(
                    models[0].model.protocol(),
                    expected_protocol,
                    "{subscription:?}: {model_provider}",
                );
            }
        }
        Ok(())
    }

    #[test]
    fn test_parse_discovered_models_uses_catalog_entries_directly() {
        let models = parse_discovered_models(
            r#"{
                "opencode-go": {
                    "npm": "@ai-sdk/openai-compatible",
                    "models": {
                        "new-model": {
                            "id": "new-model",
                            "name": "New Model",
                            "reasoning": true,
                            "reasoning_options": [{"type":"effort","values":["low","high"]}],
                            "tool_call": true,
                            "interleaved": true,
                            "modalities": {"input":["text","image"],"output":["text"]},
                            "limit": {"context": 12345,"output": 678}
                        }
                    }
                }
            }"#,
            OpenCodeSubscription::Go,
        )
        .unwrap();

        assert_eq!(models.len(), 1);
        assert_eq!(models[0].model.id(), "new-model");
        assert_eq!(models[0].model.display_name(), "New Model");
        assert!(models[0].supports_images);
        assert!(models[0].supports_thinking);
        assert_eq!(
            models[0].model.supported_reasoning_effort_levels(),
            Some([ReasoningEffort::Low, ReasoningEffort::High].as_slice())
        );
        assert_eq!(models[0].model.max_token_count(), 12345);
        assert_eq!(models[0].model.max_output_tokens(), Some(678));
        assert_eq!(models[0].model.protocol(), ApiProtocol::OpenAiChat);
    }

    #[test]
    fn test_parse_discovered_models_rejects_catalog_without_compatible_models() {
        let result = parse_discovered_models(
            r#"{
                "opencode": {
                    "npm": "@ai-sdk/anthropic",
                    "models": {
                        "text-only": {
                            "id": "text-only",
                            "name": "Text Only",
                            "tool_call": false,
                            "modalities": {"input":["text"],"output":["text"]},
                            "limit": {"context": 1000}
                        }
                    }
                }
            }"#,
            OpenCodeSubscription::Zen,
        );

        assert!(result.is_err());
    }

    #[test]
    fn test_opencode_session_header_uses_thread_id() {
        let value = opencode_session_header_value(Some("thread-123"));

        assert_eq!(value, "thread-123");
    }

    #[test]
    fn test_opencode_session_header_without_thread_id() {
        let value = opencode_session_header_value(None);

        assert_generated_session_id(&value);
    }

    #[test]
    fn test_opencode_session_header_with_empty_thread_id() {
        let value = opencode_session_header_value(Some(""));

        assert_generated_session_id(&value);
    }

    #[test]
    fn test_opencode_session_header_with_invalid_thread_id() {
        let value = opencode_session_header_value(Some("thread\n123"));

        assert_generated_session_id(&value);
    }

    #[gpui::test]
    async fn test_stream_completion_sends_session_header_without_thread_id(
        cx: &mut gpui::TestAppContext,
    ) {
        let captured_header = Arc::new(Mutex::new(None));
        let http_client = FakeHttpClient::create({
            let captured_header = captured_header.clone();
            move |request| {
                let captured_header = captured_header.clone();
                async move {
                    *captured_header.lock() =
                        Some(request.headers().get(OPENCODE_SESSION_HEADER_NAME).cloned());
                    Ok(Response::builder().status(200).body(AsyncBody::from(
                        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                    ))?)
                }
            }
        });
        let provider = cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            OpenCodeLanguageModelProvider::new_with_cache(
                http_client,
                Arc::new(TestCredentialsProvider),
                FakeFs::new(cx.background_executor().clone()),
                PathBuf::from("/cache/models.json"),
                cx,
            )
        });
        let store_key = provider.state.update(cx, |state, cx| {
            state.set_api_key(Some("test-key".to_string()), cx)
        });
        store_key.await.unwrap();
        let model = add_discovered_model(
            &provider,
            DiscoveredModel {
                model: test_model("test-model", ApiProtocol::Anthropic),
                supports_images: true,
                supports_thinking: false,
            },
            OpenCodeSubscription::Go,
            cx,
        );
        let request = LanguageModelRequest {
            thread_id: None,
            messages: vec![LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::Text("Hello".to_string())],
                cache: false,
                reasoning_details: None,
            }],
            ..Default::default()
        };

        let stream = provider
            .stream_completion(&model, request, &cx.to_async())
            .await
            .unwrap();
        drop(stream);

        let captured_header = captured_header
            .lock()
            .take()
            .expect("请求应到达 HTTP 客户端")
            .expect("请求应携带会话头");
        assert_generated_session_id(&captured_header);
    }

    fn assert_generated_session_id(value: &http::HeaderValue) {
        value
            .to_str()
            .unwrap()
            .parse::<u64>()
            .expect("生成的会话 ID 应为 u64");
    }

    /// Adds a model to the provider's discovered list, as a successful catalog
    /// fetch would, and returns it.
    fn add_discovered_model(
        provider: &OpenCodeLanguageModelProvider,
        model: DiscoveredModel,
        subscription: OpenCodeSubscription,
        cx: &mut gpui::TestAppContext,
    ) -> LanguageModel {
        let language_model = language_model(&model, subscription);
        provider.state.update(cx, |state, _| {
            state
                .discovered_models
                .entry(subscription)
                .or_default()
                .push(model)
        });
        language_model
    }

    fn test_model(name: &str, protocol: ApiProtocol) -> opencode::Model {
        opencode::Model::new(
            name.to_string(),
            None,
            1000,
            Some(100),
            protocol,
            None,
            None,
            false,
        )
    }

    struct TestCredentialsProvider;

    impl CredentialsProvider for TestCredentialsProvider {
        fn read_credentials<'a>(
            &'a self,
            _url: &'a str,
            _cx: &'a AsyncApp,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Option<(String, Vec<u8>)>>> + 'a>,
        > {
            Box::pin(async { Ok(None) })
        }

        fn write_credentials<'a>(
            &'a self,
            _url: &'a str,
            _username: &'a str,
            _password: &'a [u8],
            _cx: &'a AsyncApp,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + 'a>> {
            Box::pin(async { Ok(()) })
        }

        fn delete_credentials<'a>(
            &'a self,
            _url: &'a str,
            _cx: &'a AsyncApp,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + 'a>> {
            Box::pin(async { Ok(()) })
        }
    }
}
