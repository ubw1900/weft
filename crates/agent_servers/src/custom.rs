use crate::{AgentServer, AgentServerDelegate, load_proxy_env};
use acp_thread::{
    AgentConnection, AgentSessionConfigOptions, AuthRequired, ElicitationEntryId, ElicitationStatus,
    ElicitationStore,
};
use agent_client_protocol::v2::schema as acp_v2;
use anyhow::{Context as _, Result};
use collections::{HashMap, HashSet};
use db::kvp::KeyValueStore;
use fs::Fs;
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, FutureExt as _, Global, SharedString,
    Subscription, Task,
};
use language_model::quota::QUOTA_REFRESH_INTERVAL;
pub use language_model::quota::QuotaRefresh as AntigravityQuotaRefresh;
use language_model::{ApiKey, EnvVar, GOOGLE_AI_API_URL, LanguageModelCostInfo};
use language_models::model_pricing::{self, ModelPricing};
use project::{
    Project,
    agent_server_store::{AgentId, AllAgentServersSettings},
};
use settings::{AgentConfigOptionValue, SettingsStore, update_settings_file};
use std::{
    process::Stdio,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use task::{Shell, ShellBuilder};
use ui::IconName;
use util::{ResultExt as _, process::Child};

pub const GEMINI_ID: &str = "gemini";
pub const CLAUDE_AGENT_ID: &str = "claude-acp";
pub const CODEX_ID: &str = "codex-acp";
pub const CURSOR_ID: &str = "cursor";
pub const ANTIGRAVITY_ID: &str = "antigravity-acp";

pub const ANTIGRAVITY_NAME: &str = "Google Antigravity (acp)";
const ANTIGRAVITY_MODEL_CACHE_KEY: &str = "weft-antigravity-model-catalog";
const ANTIGRAVITY_LAST_MODEL_KEY: &str = "weft-chat-antigravity-model";
const ANTIGRAVITY_LOGIN_SCOPE: &str = "weft-antigravity-login-scope";
const ANTIGRAVITY_QUOTA_CACHE_KEY: &str = "weft-antigravity-quota-cache";

enum QuotaRetry {
    After(Instant),
    AfterLogin,
}

pub fn antigravity_model_id(model: &str) -> String {
    format!("{ANTIGRAVITY_ID}/{model}")
}

pub(crate) fn antigravity_price_id(model: &str) -> &str {
    match model {
        "gemini-pro-orchestrator-neon" => "gemini-4-neon",
        "gemini-pro-orchestrator" => "gemini-4-carbon",
        "gemini-4-helium" => "gemini-helium",
        "gemini-pro-orchestrator-argon" => "gemini-4-argon",
        _ => model,
    }
}

pub fn antigravity_model_cost_info(model: &str, cx: &App) -> Option<LanguageModelCostInfo> {
    cx.try_global::<ModelPricing>()?.price(antigravity_price_id(model))
}

pub fn parse_antigravity_model_id(id: &str) -> Option<&str> {
    id.strip_prefix(ANTIGRAVITY_ID)?.strip_prefix('/').filter(|model| !model.is_empty())
}

#[derive(Clone, Copy, PartialEq)]
enum CatalogAction {
    Refresh,
    SignIn,
    Reauthenticate,
}

#[derive(Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AntigravityConfigOptions {
    options: Vec<acp_v2::SessionConfigOption>,
    model_options: HashMap<String, Vec<acp_v2::SessionConfigOption>>,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum StoredAntigravityOptions {
    Config(AntigravityConfigOptions),
    LegacyModel(acp_v2::SessionConfigOption),
}

impl AntigravityConfigOptions {
    pub fn model_option(&self) -> Option<&acp_v2::SessionConfigOption> {
        self.options.iter().find(|option| {
            option.category.as_ref() == Some(&acp_v2::SessionConfigOptionCategory::Model)
        })
    }

    fn is_model_specific(option: &acp_v2::SessionConfigOption) -> bool {
        matches!(
            option.category.as_ref(),
            Some(acp_v2::SessionConfigOptionCategory::ThoughtLevel | acp_v2::SessionConfigOptionCategory::ModelConfig)
        )
    }

    pub fn options_for_model(&self, model: Option<&str>) -> Vec<acp_v2::SessionConfigOption> {
        let mut options = self.options.clone();
        if let Some(model) = model {
            options.retain(|option| !Self::is_model_specific(option));
            if let Some(model_options) = self.model_options.get(model) {
                options.extend(model_options.iter().cloned());
            }
        }
        options
    }
}

#[derive(Default)]
pub struct AntigravityModelCatalog {
    config: AntigravityConfigOptions,
    probe: Option<Task<()>>,
    error: Option<SharedString>,
    signed_out_connection: Option<Rc<dyn AgentConnection>>,
    signing_in: bool,
    signing_out: bool,
    login_requests: Option<Subscription>,
    login_url: Option<String>,
    connections: HashMap<gpui::EntityId, std::rc::Weak<dyn AgentConnection>>,
    last_chat_model: Option<String>,
    save_chat_model: Option<Task<()>>,
    quota: Option<crate::AntigravityQuotaSnapshot>,
    quota_probe: Option<Task<()>>,
    quota_error: Option<SharedString>,
    last_quota_attempt: Option<Instant>,
    quota_retry: Option<QuotaRetry>,
}

struct GlobalAntigravityModelCatalog(Entity<AntigravityModelCatalog>);
impl Global for GlobalAntigravityModelCatalog {}

impl AntigravityModelCatalog {
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(global) = cx.try_global::<GlobalAntigravityModelCatalog>() {
            return global.0.clone();
        }
        let store = KeyValueStore::global(cx);
        let last_chat_model = store.read_kvp(ANTIGRAVITY_LAST_MODEL_KEY).log_err().flatten();
        let quota = store
            .read_kvp(ANTIGRAVITY_QUOTA_CACHE_KEY)
            .log_err()
            .flatten()
            .and_then(|cached| serde_json::from_str(&cached).log_err());
        let config = store.read_kvp(ANTIGRAVITY_MODEL_CACHE_KEY)
            .log_err()
            .flatten()
            .and_then(|cached| serde_json::from_str(&cached).log_err())
            .map(|stored| match stored {
                StoredAntigravityOptions::Config(config) => config,
                StoredAntigravityOptions::LegacyModel(model) => AntigravityConfigOptions {
                    options: vec![model],
                    ..Default::default()
                },
            })
            .unwrap_or_default();
        let catalog = cx.new(|cx: &mut Context<Self>| {
            let catalog = Self {
                config,
                last_chat_model,
                quota,
                ..Self::default()
            };
            catalog.load_prices(false, cx);
            cx.observe_global::<ModelPricing>(|catalog, cx| {
                if catalog.is_added(cx) && catalog.is_authenticated() {
                    cx.notify();
                }
            })
            .detach();
            catalog
        });
        cx.set_global(GlobalAntigravityModelCatalog(catalog.clone()));
        catalog
    }

    pub fn try_global(cx: &App) -> Option<&Self> {
        Some(cx.try_global::<GlobalAntigravityModelCatalog>()?.0.read(cx))
    }

    // ACP's model list indicates authentication, not the identity of the Google account.
    pub fn login_scope(cx: &App) -> Result<String> {
        Ok(KeyValueStore::global(cx).read_kvp(ANTIGRAVITY_LOGIN_SCOPE)?.unwrap_or_default())
    }

    pub fn rotate_login_scope(cx: &mut App) -> Task<Result<()>> {
        let store = KeyValueStore::global(cx);
        cx.spawn(async move |_| {
            store.write_kvp(ANTIGRAVITY_LOGIN_SCOPE.into(), uuid::Uuid::new_v4().to_string()).await
        })
    }

    pub fn last_chat_model(&self) -> Option<&str> {
        self.last_chat_model.as_deref()
    }

    pub fn remember_chat_model(&mut self, model: Option<&str>, cx: &mut Context<Self>) {
        if self.last_chat_model() == model || self.signing_out {
            return;
        }
        self.last_chat_model = model.map(str::to_owned);
        let model = self.last_chat_model.clone();
        let previous = self.save_chat_model.take();
        let store = KeyValueStore::global(cx);
        self.save_chat_model = Some(cx.spawn(async move |_, _| {
            if let Some(previous) = previous {
                previous.await;
            }
            let key = ANTIGRAVITY_LAST_MODEL_KEY.into();
            match model {
                Some(model) => store.write_kvp(key, model).await,
                None => store.delete_kvp(key).await,
            }.log_err();
        }));
    }

    pub fn is_added(&self, cx: &App) -> bool {
        cx.global::<SettingsStore>().get::<AllAgentServersSettings>(None).contains_key(ANTIGRAVITY_ID)
    }

    pub fn is_authenticated(&self) -> bool {
        !self.needs_sign_in() && !self.models().is_empty()
    }

    pub fn thought_level_option(&self, model: &str) -> Option<&acp_v2::SessionConfigOption> {
        self.config.model_options.get(model)?.iter().find(|option| {
            option.category == Some(acp_v2::SessionConfigOptionCategory::ThoughtLevel)
        })
    }

    pub fn config(&self) -> &AntigravityConfigOptions {
        &self.config
    }

    pub fn models(&self) -> Vec<&acp_v2::SessionConfigSelectOption> {
        self.config
            .model_option()
            .map_or_else(Vec::new, Self::choices)
    }

    fn load_prices(&self, refresh: bool, cx: &mut App) {
        if self.is_added(cx) && !self.needs_sign_in() {
            for model in self.models() {
                model_pricing::load_price(antigravity_price_id(&model.value.0), refresh, cx);
            }
        }
    }

    pub fn pricing_error(&self, cx: &App) -> Option<SharedString> {
        let pricing = cx.try_global::<ModelPricing>()?;
        self.models()
            .into_iter()
            .find_map(|model| pricing.error(antigravity_price_id(&model.value.0)))
    }

    pub fn is_probing(&self) -> bool {
        self.probe.is_some() || self.signing_out
    }

    pub fn error(&self) -> Option<&SharedString> {
        self.error.as_ref()
    }

    pub fn quota(&self) -> Option<&crate::AntigravityQuotaSnapshot> {
        self.quota.as_ref()
    }

    pub fn is_refreshing_quota(&self) -> bool {
        self.quota_probe.is_some()
    }

    pub fn quota_error(&self) -> Option<&SharedString> {
        self.quota_error.as_ref()
    }

    pub(crate) async fn reset_quota_after_login(cx: &mut AsyncApp) {
        let cache = cx.update(|cx| {
            Self::global(cx).update(cx, |catalog, cx| {
                // ACP can authenticate a different account without going through the settings page.
                catalog.quota_probe = None;
                catalog.quota = None;
                catalog.quota_error = None;
                catalog.quota_retry = None;
                catalog.last_quota_attempt = None;
                cx.notify();
            });
            KeyValueStore::global(cx)
        });
        cache.delete_kvp(ANTIGRAVITY_QUOTA_CACHE_KEY.into()).await.log_err();
    }

    pub fn needs_probe(&self) -> bool {
        self.config.model_options.is_empty()
            && !self.is_probing()
            && self.error.is_none()
            && !self.needs_sign_in()
    }

    pub fn needs_sign_in(&self) -> bool {
        self.signed_out_connection.is_some()
    }

    pub fn is_signing_in(&self) -> bool {
        self.signing_in
    }

    fn google_sign_in_method(&self) -> Option<acp_v2::AuthMethodId> {
        self.signed_out_connection
            .as_ref()?
            .auth_methods()
            .iter()
            .find_map(|method| match method {
                acp_v2::AuthMethod::Agent(method) if method.method_id.0.as_ref() == "oauth-personal" => {
                    Some(method.method_id.clone())
                }
                _ => None,
            })
    }

    pub fn did_sign_in(cx: &mut App) {
        if let Some(global) = cx.try_global::<GlobalAntigravityModelCatalog>() {
            global.0.clone().update(cx, |catalog, cx| {
                if !catalog.is_probing() && catalog.signed_out_connection.take().is_some() {
                    catalog.error = None;
                    cx.notify();
                }
            });
        }
    }

    pub fn connect(
        &mut self,
        project: Entity<Project>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Rc<dyn AgentConnection>>> {
        let id = project.entity_id();
        if let Some(connection) = self.connections.get(&id).and_then(std::rc::Weak::upgrade)
            && connection.clone().downcast::<crate::AcpConnection>().is_some_and(|acp| acp.is_connected())
        {
            return Task::ready(Ok(connection));
        }
        let store = project.read(cx).agent_server_store().clone();
        let server = CustomAgentServer::new(AgentId::new(ANTIGRAVITY_ID));
        let connection = server.connect(AgentServerDelegate::new(store, None, None), project, cx);
        cx.spawn(async move |this, cx| {
            let connection = connection.await?;
            this.update(cx, |catalog, _| {
                catalog.connections.retain(|_, connection| connection.strong_count() > 0);
                catalog.connections.insert(id, Rc::downgrade(&connection));
            })?;
            Ok(connection)
        })
    }

    pub fn refresh(
        &mut self,
        project: Entity<Project>,
        connection: Option<Rc<dyn AgentConnection>>,
        cx: &mut Context<Self>,
    ) {
        self.load_models(project, connection, CatalogAction::Refresh, cx);
    }

    pub fn quota_refresh_delay(&self, reason: AntigravityQuotaRefresh) -> Option<Duration> {
        if self.quota_probe.is_some() || self.signing_out || self.signing_in {
            return None;
        }
        if reason == AntigravityQuotaRefresh::Manual {
            return Some(Duration::ZERO);
        }
        if !self.is_authenticated() {
            return None;
        }
        match self.quota_retry {
            Some(QuotaRetry::AfterLogin) => return None,
            Some(QuotaRetry::After(deadline)) => {
                return Some(deadline.saturating_duration_since(Instant::now()));
            }
            None => {}
        }

        let cache_age = self.quota.as_ref().and_then(|snapshot| {
            let updated = chrono::DateTime::parse_from_rfc3339(&snapshot.updated_at).ok()?;
            (chrono::Utc::now() - updated.with_timezone(&chrono::Utc))
                .to_std()
                .ok()
        });
        Some(reason.delay(cache_age, self.last_quota_attempt))
    }

    pub fn refresh_quota(
        &mut self,
        project: Entity<Project>,
        connection: Option<Rc<dyn AgentConnection>>,
        reason: AntigravityQuotaRefresh,
        cx: &mut Context<Self>,
    ) {
        if self.quota_refresh_delay(reason) != Some(Duration::ZERO) {
            return;
        }
        if !project.read(cx).is_local() {
            self.quota_error = Some("请先打开一个本地项目后再刷新 Antigravity 配额".into());
            cx.notify();
            return;
        }
        self.last_quota_attempt = Some(Instant::now());
        self.quota_error = None;
        let manual = reason == AntigravityQuotaRefresh::Manual;
        let project_id = project.entity_id();
        let active_acp = connection
            .and_then(|connection| connection.downcast::<crate::AcpConnection>())
            .filter(|connection| connection.is_connected())
            .or_else(|| {
                self.connections
                    .get(&project_id)
                    .and_then(std::rc::Weak::upgrade)
                    .and_then(|connection| connection.downcast::<crate::AcpConnection>())
                    .filter(|connection| connection.is_connected())
            })
            .or_else(|| {
                self.connections
                    .values()
                    .find_map(std::rc::Weak::upgrade)
                    .and_then(|connection| connection.downcast::<crate::AcpConnection>())
                    .filter(|connection| connection.is_connected())
            })
            .filter(|connection| manual || connection.can_clean_up_usage_session());
        let cache = KeyValueStore::global(cx);
        self.quota_probe = Some(cx.spawn(async move |this, cx| {
            let mut tried_acp = false;
            let mut last_error: Option<anyhow::Error> = None;
            let mut snapshot: Option<crate::AntigravityQuotaSnapshot> = None;

            if let Some(acp) = active_acp {
                tried_acp = true;
                match Self::probe_quota_via_acp(acp, cx).await {
                    Ok(Some(parsed)) => snapshot = Some(parsed),
                    Ok(None) => {}
                    Err(error) => {
                        if AuthRequired::from_error(&error).is_some() {
                            last_error = Some(error);
                        } else {
                            log::warn!("Antigravity ACP /usage 查询失败，将尝试 CLI 回退: {error:#}");
                            last_error = Some(error);
                        }
                    }
                }
            }

            let auth_required = last_error
                .as_ref()
                .is_some_and(|error| AuthRequired::from_error(error).is_some());

            if snapshot.is_none() && !auth_required {
                match Self::probe_quota_via_cli(project.clone(), cx).await {
                    Ok(parsed) => snapshot = Some(parsed),
                    Err(error) => {
                        log::warn!("Antigravity CLI usage --json 查询失败: {error:#}");
                        last_error = Some(error);
                    }
                }
            }

            if manual && snapshot.is_none() && !tried_acp && !auth_required {
                let connect_result = this
                    .update(cx, |catalog, cx| catalog.connect(project.clone(), cx))
                    .ok();
                if let Some(connect_task) = connect_result {
                    match connect_task.await {
                        Ok(connection) => {
                            if let Some(acp) = connection.downcast::<crate::AcpConnection>() {
                                match Self::probe_quota_via_acp(acp, cx).await {
                                    Ok(Some(parsed)) => snapshot = Some(parsed),
                                    Ok(None) => {}
                                    Err(error) => last_error = Some(error),
                                }
                            }
                        }
                        Err(error) => {
                            if last_error.is_none() || AuthRequired::from_error(&error).is_some() {
                                last_error = Some(error);
                            }
                        }
                    }
                }
            }

            let result = match snapshot {
                Some(snapshot) => {
                    if let Some(encoded) = serde_json::to_string(&snapshot).log_err() {
                        cache
                            .write_kvp(ANTIGRAVITY_QUOTA_CACHE_KEY.into(), encoded)
                            .await
                            .log_err();
                    }
                    Ok(snapshot)
                }
                None => Err(last_error
                    .unwrap_or_else(|| anyhow::anyhow!("Antigravity 未返回 5 小时或 7 天配额数据"))),
            };

            if let Err(error) = &result
                && AuthRequired::from_error(error).is_some()
            {
                cache
                    .delete_kvp(ANTIGRAVITY_QUOTA_CACHE_KEY.into())
                    .await
                    .log_err();
            }

            this.update(cx, |catalog, cx| {
                catalog.quota_probe = None;
                match result {
                    Ok(snapshot) => {
                        catalog.quota = Some(snapshot);
                        catalog.quota_error = None;
                        catalog.quota_retry = None;
                    }
                    Err(error) => {
                        if AuthRequired::from_error(&error).is_some() {
                            catalog.quota = None;
                            catalog.quota_retry = Some(QuotaRetry::AfterLogin);
                        } else {
                            catalog.quota_retry =
                                Some(QuotaRetry::After(Instant::now() + QUOTA_REFRESH_INTERVAL));
                        }
                        catalog.quota_error = Some(format!("{error:#}").into());
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    async fn probe_quota_via_acp(
        connection: Rc<crate::AcpConnection>,
        cx: &mut AsyncApp,
    ) -> Result<Option<crate::AntigravityQuotaSnapshot>> {
        let markdown = cx
            .update(|cx| connection.probe_antigravity_usage(cx))
            .await?;
        Ok(crate::antigravity::parse_acp_usage_markdown(
            &markdown,
            chrono::Utc::now(),
        ))
    }

    async fn probe_quota_via_cli(
        project: Entity<Project>,
        cx: &mut AsyncApp,
    ) -> Result<crate::AntigravityQuotaSnapshot> {
        let extra_env = cx.update(load_proxy_env);
        let store = project.read_with(cx, |project, _| project.agent_server_store().clone());
        let mut command = store
            .update(cx, |store, cx| {
                let agent = store
                    .get_external_agent(&AgentId::new(ANTIGRAVITY_ID))
                    .context("未注册 Google Antigravity (acp)")?;
                anyhow::Ok(agent.get_command(vec![], extra_env, &mut cx.to_async()))
            })?
            .await?;
        cx.background_spawn(async { crate::antigravity::prepare_home() })
            .await?;
        crate::antigravity::configure_usage_cli_command(&mut command.command)?;

        let path = command.command.path.display().to_string();
        let arguments = command.command.args;
        let environment = command.command.env.unwrap_or_default();
        let workspace = crate::antigravity::workspace();
        let background = cx.background_executor().clone();
        let background_timeout = background.clone();

        let (stdout, stderr, status) = background
            .spawn(async move {
                use futures::AsyncReadExt as _;

                let builder = ShellBuilder::new(&Shell::System, cfg!(windows))
                    .non_interactive()
                    .literal_args();
                let mut std_command = builder.build_std_command(Some(path), &arguments);
                std_command.envs(environment);
                std_command.current_dir(workspace);
                let mut child = Child::spawn(
                    std_command,
                    Stdio::null(),
                    Stdio::piped(),
                    Stdio::piped(),
                )?;
                let mut stdout_pipe = child.stdout.take().context("无法获取 usage stdout")?;
                let mut stderr_pipe = child.stderr.take().context("无法获取 usage stderr")?;

                let run = async {
                    let read_stdout = async {
                        let mut buffer = Vec::new();
                        stdout_pipe.read_to_end(&mut buffer).await?;
                        anyhow::Ok(buffer)
                    };
                    let read_stderr = async {
                        let mut buffer = Vec::new();
                        stderr_pipe.read_to_end(&mut buffer).await?;
                        anyhow::Ok(buffer)
                    };
                    let (stdout, stderr) = futures::future::try_join(read_stdout, read_stderr).await?;
                    let status = child.status().await?;
                    anyhow::Ok((stdout, stderr, status))
                };

                match run
                    .with_timeout(Duration::from_secs(15), &background_timeout)
                    .await
                {
                    Ok(output) => output,
                    Err(_) => {
                        child.kill().log_err();
                        anyhow::bail!("执行 agy usage --json 超时（15 秒）");
                    }
                }
            })
            .await?;

        if !status.success() {
            let stderr_text = String::from_utf8_lossy(&stderr).trim().to_owned();
            let stdout_text = String::from_utf8_lossy(&stdout).trim().to_owned();
            let detail = if !stderr_text.is_empty() {
                stderr_text
            } else {
                stdout_text
            };
            if detail.is_empty() {
                anyhow::bail!("执行 agy usage --json 失败（退出码：{status}）");
            } else {
                anyhow::bail!("执行 agy usage --json 失败：{detail}");
            }
        }

        crate::antigravity::parse_cli_usage_json(&stdout, chrono::Utc::now())
    }

    pub fn begin_sign_in(
        &mut self,
        project: Entity<Project>,
        connection: Option<Rc<dyn AgentConnection>>,
        force_oauth: bool,
        cx: &mut Context<Self>,
    ) {
        let action = if force_oauth || self.needs_sign_in() {
            CatalogAction::Reauthenticate
        } else {
            CatalogAction::SignIn
        };
        self.load_models(project, connection, action, cx);
    }

    pub fn sign_out(
        &mut self,
        project: Option<Entity<Project>>,
        connection: Option<Rc<dyn AgentConnection>>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if self.signing_out {
            return Task::ready(Err(anyhow::anyhow!("正在退出 Antigravity 登录")));
        }
        self.probe = None;
        let connection = connection.or_else(|| self.connections.values().find_map(std::rc::Weak::upgrade));
        let connection = match (connection, project) {
            (Some(connection), _) => Some(Task::ready(Ok(connection))),
            (None, Some(project)) if self.is_authenticated() => Some(self.connect(project, cx)),
            _ => None,
        };
        let previous = self.save_chat_model.take();
        let invalidate_sessions = Self::rotate_login_scope(cx);
        *self = Self { signing_out: true, ..Self::default() };
        cx.notify();
        let cache = KeyValueStore::global(cx);
        cx.spawn(async move |this, cx| {
            let result = async {
                invalidate_sessions.await?;
                if let Some(previous) = previous {
                    previous.await;
                }
                cache.delete_kvp(ANTIGRAVITY_MODEL_CACHE_KEY.into()).await?;
                cache.delete_kvp(ANTIGRAVITY_LAST_MODEL_KEY.into()).await?;
                cache.delete_kvp(ANTIGRAVITY_QUOTA_CACHE_KEY.into()).await?;
                if let Some(connection) = connection {
                    let connection = connection.await?;
                    if connection.supports_logout() {
                        cx.update(|cx| connection.logout(cx)).await?;
                    }
                }
                anyhow::Ok(())
            }.await;
            this.update(cx, |catalog, cx| {
                catalog.connections.clear();
                catalog.signing_out = false;
                catalog.error = result.as_ref().err().map(|error| format!("退出登录失败：{error:#}").into());
                cx.notify();
            })?;
            result
        })
    }

    pub fn stop_waiting_for_login(&mut self, cx: &mut Context<Self>) {
        if !self.signing_in {
            return;
        }
        self.probe = None;
        self.signing_in = false;
        self.login_requests = None;
        self.login_url = None;
        self.signed_out_connection = None;
        cx.notify();
    }

    fn pending_login_request(
        &self,
        cx: &App,
    ) -> Option<(Entity<ElicitationStore>, ElicitationEntryId, String)> {
        if !self.signing_in {
            return None;
        }
        let store = self.signed_out_connection.as_ref()?.request_elicitations()?;
        let (id, url) = store.read(cx).elicitations().iter().find_map(|entry| {
            if matches!(entry.status, ElicitationStatus::Pending { .. })
                && let acp_v2::ElicitationMode::Url(mode) = &entry.request.mode
            {
                Some((entry.id.clone(), mode.url.to_string()))
            } else {
                None
            }
        })?;
        Some((store, id, url))
    }

    pub fn has_login_url(&self, cx: &App) -> bool {
        self.login_url.is_some() || self.pending_login_request(cx).is_some()
    }

    pub fn open_login_url(&mut self, cx: &mut App) {
        if let Some((store, id, url)) = self.pending_login_request(cx) {
            if !url.starts_with("https://") {
                self.error = Some("Google 登录链接必须使用 HTTPS".into());
                return;
            }
            cx.open_url(&url);
            self.login_url = Some(url);
            store.update(cx, |store, cx| {
                store.respond_to_elicitation(
                    &id,
                    acp_v2::CreateElicitationResponse::new(acp_v2::ElicitationAction::Accept(
                        acp_v2::ElicitationAcceptAction::new(),
                    )),
                    cx,
                );
            });
        } else if let Some(url) = &self.login_url {
            cx.open_url(url);
        }
    }

    fn load_models(
        &mut self,
        project: Entity<Project>,
        connection: Option<Rc<dyn AgentConnection>>,
        action: CatalogAction,
        cx: &mut Context<Self>,
    ) {
        if self.is_probing() {
            return;
        }
        let connection = match connection.or_else(|| self.signed_out_connection.take()) {
            Some(connection) => Task::ready(Ok(connection)),
            None => self.connect(project.clone(), cx),
        };
        self.error = None;
        self.signing_in = action != CatalogAction::Refresh;
        let cache = KeyValueStore::global(cx);
        self.probe = Some(cx.spawn(async move |this, cx| {
            let mut attempted_connection = None;
            let mut authenticating = false;
            let result = async {
                let connection = connection.await?;
                attempted_connection = Some(connection.clone());
                let probe = if action == CatalogAction::Reauthenticate {
                    None
                } else {
                    match Self::probe_models(connection.clone(), project.clone(), cx).await {
                        Err(error) if action == CatalogAction::SignIn && AuthRequired::from_error(&error).is_some() => None,
                        result => Some(result?),
                    }
                };
                let config = if let Some(config) = probe {
                    config
                } else {
                    authenticating = true;
                    let method = this.update(cx, |catalog, cx| {
                        catalog.signed_out_connection = Some(connection.clone());
                        catalog.login_requests = connection.request_elicitations().map(|store| {
                            cx.observe(&store, |catalog, _, cx| {
                                // A custom ACP command can also use this server ID. Only auto-open Google's own login host.
                                if catalog.login_url.is_none()
                                    && catalog.pending_login_request(cx).is_some_and(|(_, _, url)| {
                                        url.starts_with("https://accounts.google.com/")
                                    })
                                {
                                    catalog.open_login_url(cx);
                                }
                                cx.notify();
                            })
                        });
                        catalog.google_sign_in_method()
                    })?.context("Antigravity 未提供 Google 登录方式")?;
                    cx.update(|cx| connection.authenticate(method, cx)).await.context("Antigravity 登录未完成")?;
                    authenticating = false;
                    cx.update(|cx| connection.refresh_auth_status(cx));
                    Self::probe_models(connection, project, cx).await?
                };
                anyhow::ensure!(config.model_option().is_some_and(|model| !Self::choices(model).is_empty()), "Antigravity 未返回可用模型");
                cache
                    .write_kvp(ANTIGRAVITY_MODEL_CACHE_KEY.into(), serde_json::to_string(&config)?)
                    .await?;
                anyhow::Ok(config)
            }
            .await;
            if let Err(error) = &result && AuthRequired::from_error(error).is_some() {
                cache.delete_kvp(ANTIGRAVITY_MODEL_CACHE_KEY.into()).await.log_err();
            }
            this.update(cx, |this, cx| {
                this.probe = None;
                this.signing_in = false;
                this.login_requests = None;
                this.login_url = None;
                this.signed_out_connection = None;
                match result {
                    Ok(config) => {
                        this.config = config;
                        this.load_prices(action == CatalogAction::Refresh, cx);
                        if action != CatalogAction::Refresh
                            && matches!(this.quota_retry, Some(QuotaRetry::AfterLogin))
                        {
                            this.quota_retry = None;
                            this.quota_error = None;
                            this.last_quota_attempt = None;
                        }
                    }
                    Err(error)
                        if attempted_connection.is_some() && AuthRequired::from_error(&error).is_some() =>
                    {
                        this.config = AntigravityConfigOptions::default();
                        this.signed_out_connection = attempted_connection;
                        if action != CatalogAction::Refresh {
                            this.error = Some(format!("{error:#}").into());
                        }
                    }
                    Err(error) => {
                        if authenticating {
                            this.signed_out_connection = attempted_connection;
                        }
                        this.error = Some(format!("{error:#}").into());
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    pub fn choices(option: &acp_v2::SessionConfigOption) -> Vec<&acp_v2::SessionConfigSelectOption> {
        let acp_v2::SessionConfigKind::Select(select) = &option.kind else {
            return Vec::new();
        };
        match &select.options {
            acp_v2::SessionConfigSelectOptions::Ungrouped(options) => options.iter().collect(),
            acp_v2::SessionConfigSelectOptions::Grouped(groups) => {
                groups.iter().flat_map(|group| &group.options).collect()
            }
            _ => Vec::new(),
        }
    }

    pub(crate) async fn probe_models(
        connection: Rc<dyn AgentConnection>,
        project: Entity<Project>,
        cx: &mut AsyncApp,
    ) -> Result<AntigravityConfigOptions> {
        let connection = connection
            .downcast::<crate::AcpConnection>()
            .context("无法连接 Antigravity ACP")?;
        // Session setup can use cached credentials even when the connection reports no active account.
        let thread = cx
            .update(|cx| {
                let work_dirs = project.read(cx).default_path_list(cx);
                connection.clone().start_session(project, work_dirs, true, cx)
            })
            .with_timeout(Duration::from_secs(15), cx.background_executor())
            .await
            .context("Antigravity ACP 模型探测超时")??;
        let (session_id, options) = cx.update(|cx| {
            let session_id = thread.read(cx).session_id().clone();
            let options = connection.session_config_options(&session_id, cx);
            (session_id, options)
        });
        let config = async {
            let options = options.context("Antigravity ACP 未返回模型列表")?;
            let initial = Self::read_probe_options(options.as_ref(), cx)
                .with_timeout(Duration::from_secs(2), cx.background_executor())
                .await
                .context("Antigravity ACP 未返回模型列表")??;
            Self::read_model_specific_options(initial, options.as_ref(), cx).await
        }
        .await;
        cx.update(|cx| connection.finish_model_probe(session_id, cx))
            .with_timeout(Duration::from_secs(2), cx.background_executor())
            .await
            .context("Antigravity ACP 探测会话清理超时")
            .and_then(|result| result)
            .log_err();
        config
    }

    pub(crate) async fn read_probe_options(
        options: &dyn AgentSessionConfigOptions,
        cx: &AsyncApp,
    ) -> Result<AntigravityConfigOptions> {
        let mut updates = cx.update(|cx| options.watch(cx));
        loop {
            let config = AntigravityConfigOptions {
                options: options.config_options(),
                ..Default::default()
            };
            if config
                .model_option()
                .is_some_and(|model| !Self::choices(model).is_empty())
            {
                return Ok(config);
            }
            updates
                .as_mut()
                .context("Antigravity ACP 未返回模型列表")?
                .changed()
                .await?;
        }
    }

    async fn read_model_specific_options(
        mut config: AntigravityConfigOptions,
        options: &dyn AgentSessionConfigOptions,
        cx: &AsyncApp,
    ) -> Result<AntigravityConfigOptions> {
        let model = config
            .model_option()
            .context("Antigravity ACP 未返回模型列表")?;
        let acp_v2::SessionConfigKind::Select(select) = &model.kind else {
            anyhow::bail!("Antigravity ACP 未返回可选模型");
        };
        let model_id = model.config_id.clone();
        let original = select.current_value.clone();
        let choices: Vec<_> = Self::choices(model)
            .into_iter()
            .map(|choice| choice.value.clone())
            .collect();
        let mut switched_model = false;
        let select_model = |value| {
            cx.update(|cx| {
                options.set_config_option(model_id.clone(), acp_v2::SessionConfigOptionValue::id(value), cx)
            })
        };
        let reports_model = |options: &[acp_v2::SessionConfigOption], model: &acp_v2::SessionConfigValueId| {
            options.iter().any(|option| {
                option.config_id == model_id
                    && matches!(&option.kind, acp_v2::SessionConfigKind::Select(select)
                        if &select.current_value == model)
            })
        };
        for choice in choices.into_iter().filter(|choice| choice != &original) {
            switched_model = true;
            let updated = select_model(choice.clone())
                .with_timeout(Duration::from_secs(5), cx.background_executor())
                .await
                .context("Antigravity ACP 探测模型选项超时")
                .and_then(|result| result)
                .log_err();
            if let Some(updated) = updated
                && reports_model(&updated, &choice)
            {
                config.model_options.insert(
                    choice.0.to_string(),
                    updated.into_iter()
                        .filter(AntigravityConfigOptions::is_model_specific)
                        .collect(),
                );
            }
        }
        if switched_model {
            // Some agents persist model changes even when a session has no messages.
            let restored = select_model(original.clone())
                .with_timeout(Duration::from_secs(5), cx.background_executor())
                .await
                .context("Antigravity ACP 恢复探测前的模型超时")??;
            anyhow::ensure!(
                reports_model(&restored, &original),
                "Antigravity ACP 未恢复探测前的模型",
            );
            config.options = restored;
        }
        config.model_options.insert(
            original.0.to_string(),
            config
                .options
                .iter()
                .filter(|option| AntigravityConfigOptions::is_model_specific(option))
                .cloned()
                .collect(),
        );
        Ok(config)
    }
}

/// A generic agent server implementation for custom user-defined agents
pub struct CustomAgentServer {
    agent_id: AgentId,
    tools: Option<crate::AntigravityToolFactory>,
}

impl CustomAgentServer {
    pub fn new(agent_id: AgentId) -> Self {
        Self { agent_id, tools: None }
    }

    pub fn with_antigravity_tools(mut self, tools: crate::AntigravityToolFactory) -> Self {
        self.tools = Some(tools);
        self
    }
}

impl AgentServer for CustomAgentServer {
    fn agent_id(&self) -> AgentId {
        self.agent_id.clone()
    }

    fn logo(&self) -> IconName {
        IconName::Terminal
    }

    fn default_mode(&self, cx: &App) -> Option<acp_v2::SessionConfigValueId> {
        let settings = cx.read_global(|settings: &SettingsStore, _| {
            settings
                .get::<AllAgentServersSettings>(None)
                .get(self.agent_id().0.as_ref())
                .cloned()
        });

        settings
            .as_ref()
            .and_then(|s| s.default_mode().map(acp_v2::SessionConfigValueId::new))
    }

    fn favorite_config_option_value_ids(
        &self,
        config_id: &acp_v2::SessionConfigId,
        cx: &mut App,
    ) -> HashSet<acp_v2::SessionConfigValueId> {
        let settings = cx.read_global(|settings: &SettingsStore, _| {
            settings
                .get::<AllAgentServersSettings>(None)
                .get(self.agent_id().0.as_ref())
                .cloned()
        });

        settings
            .as_ref()
            .and_then(|s| s.favorite_config_option_values(config_id.0.as_ref()))
            .map(|values| {
                values
                    .iter()
                    .cloned()
                    .map(acp_v2::SessionConfigValueId::new)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn toggle_favorite_config_option_value(
        &self,
        config_id: acp_v2::SessionConfigId,
        value_id: acp_v2::SessionConfigValueId,
        should_be_favorite: bool,
        fs: Arc<dyn Fs>,
        cx: &App,
    ) {
        let agent_id = self.agent_id();
        let config_id = config_id.to_string();
        let value_id = value_id.to_string();

        update_settings_file(fs, cx, move |settings, _cx| {
            let settings = settings
                .agent_servers
                .get_or_insert_default()
                .entry(agent_id.0.to_string())
                .or_insert_with(default_settings_for_agent);

            match settings {
                settings::CustomAgentServerSettings::Custom {
                    favorite_config_option_values,
                    ..
                }
                | settings::CustomAgentServerSettings::Registry {
                    favorite_config_option_values,
                    ..
                } => {
                    let entry = favorite_config_option_values
                        .entry(config_id.clone())
                        .or_insert_with(Vec::new);

                    if should_be_favorite {
                        if !entry.iter().any(|v| v == &value_id) {
                            entry.push(value_id.clone());
                        }
                    } else {
                        entry.retain(|v| v != &value_id);
                        if entry.is_empty() {
                            favorite_config_option_values.remove(&config_id);
                        }
                    }
                }
            }
        });
    }

    fn set_default_mode(
        &self,
        mode_id: Option<acp_v2::SessionConfigValueId>,
        fs: Arc<dyn Fs>,
        cx: &mut App,
    ) {
        let agent_id = self.agent_id();
        update_settings_file(fs, cx, move |settings, _cx| {
            let settings = settings
                .agent_servers
                .get_or_insert_default()
                .entry(agent_id.0.to_string())
                .or_insert_with(default_settings_for_agent);

            match settings {
                settings::CustomAgentServerSettings::Custom { default_mode, .. }
                | settings::CustomAgentServerSettings::Registry { default_mode, .. } => {
                    *default_mode = mode_id.map(|m| m.to_string());
                }
            }
        });
    }

    fn default_config_option(&self, config_id: &str, cx: &App) -> Option<AgentConfigOptionValue> {
        let settings = cx.read_global(|settings: &SettingsStore, _| {
            settings
                .get::<AllAgentServersSettings>(None)
                .get(self.agent_id().as_ref())
                .cloned()
        });

        settings
            .as_ref()
            .and_then(|s| s.default_config_option(config_id).cloned())
    }

    fn set_default_config_option(
        &self,
        config_id: &str,
        value: Option<AgentConfigOptionValue>,
        fs: Arc<dyn Fs>,
        cx: &mut App,
    ) {
        let agent_id = self.agent_id();
        let config_id = config_id.to_string();
        update_settings_file(fs, cx, move |settings, _cx| {
            let settings = settings
                .agent_servers
                .get_or_insert_default()
                .entry(agent_id.0.to_string())
                .or_insert_with(default_settings_for_agent);

            match settings {
                settings::CustomAgentServerSettings::Custom {
                    default_config_options,
                    ..
                }
                | settings::CustomAgentServerSettings::Registry {
                    default_config_options,
                    ..
                } => {
                    if let Some(value) = value {
                        default_config_options.insert(config_id.clone(), value);
                    } else {
                        default_config_options.remove(&config_id);
                    }
                }
            }
        });
    }

    fn connect(
        &self,
        delegate: AgentServerDelegate,
        project: Entity<Project>,
        cx: &mut App,
    ) -> Task<Result<Rc<dyn AgentConnection>>> {
        let agent_id = self.agent_id();
        if agent_id.as_ref() == ANTIGRAVITY_ID && !project.read(cx).is_local() {
            return Task::ready(Err(anyhow::anyhow!("Antigravity 纯净模式暂不支持远程项目，请打开本地项目")));
        }
        let default_mode = self.default_mode(cx);
        let is_registry_agent = is_registry_agent(agent_id.clone(), cx);
        let default_config_options = cx.read_global(|settings: &SettingsStore, _| {
            settings
                .get::<AllAgentServersSettings>(None)
                .get(self.agent_id().as_ref())
                .map(|s| match s {
                    project::agent_server_store::CustomAgentServerSettings::Custom {
                        default_config_options,
                        ..
                    }
                    | project::agent_server_store::CustomAgentServerSettings::Registry {
                        default_config_options,
                        ..
                    } => default_config_options.clone(),
                })
                .unwrap_or_default()
        });

        if is_registry_agent {
            if let Some(registry_store) = project::AgentRegistryStore::try_global(cx) {
                registry_store.update(cx, |store, cx| store.refresh_if_stale(cx));
            }
        }

        let mut extra_env = load_proxy_env(cx);
        if delegate.store.read(cx).no_browser() {
            extra_env.insert("NO_BROWSER".to_owned(), "1".to_owned());
        }
        if is_registry_agent {
            match agent_id.as_ref() {
                CLAUDE_AGENT_ID => {
                    extra_env.insert("ANTHROPIC_API_KEY".into(), "".into());
                }
                CODEX_ID => {
                    if let Ok(api_key) = std::env::var("CODEX_API_KEY") {
                        extra_env.insert("CODEX_API_KEY".into(), api_key);
                    }
                    if let Ok(api_key) = std::env::var("OPEN_AI_API_KEY") {
                        extra_env.insert("OPEN_AI_API_KEY".into(), api_key);
                    }
                }
                GEMINI_ID => {
                    extra_env.insert("SURFACE".to_owned(), "zed".to_owned());
                }
                _ => {}
            }
        }
        let tools = self.tools.clone();
        let store = delegate.store.downgrade();
        cx.spawn(async move |cx| {
            if is_registry_agent && agent_id.as_ref() == GEMINI_ID {
                if let Some(api_key) = cx.update(api_key_for_gemini_cli).await.ok() {
                    extra_env.insert("GEMINI_API_KEY".into(), api_key);
                }
            }
            let mut command = store
                .update(cx, |store, cx| {
                    let agent = store.get_external_agent(&agent_id).with_context(|| {
                        format!("Custom agent server `{}` is not registered", agent_id)
                    })?;
                    if let Some(new_version_available_tx) = delegate.new_version_available {
                        agent.set_new_version_available_tx(new_version_available_tx);
                    }
                    if let Some(loading_status_tx) = delegate.loading_status {
                        agent.set_loading_status_tx(loading_status_tx);
                    }
                    anyhow::Ok(agent.get_command(vec![], extra_env, &mut cx.to_async()))
                })??
                .await?;
            if agent_id.as_ref() == ANTIGRAVITY_ID {
                cx.background_spawn(async { crate::antigravity::prepare_home() }).await?;
                crate::antigravity::configure_command(&mut command.command, false)?;
            }
            let connection = crate::acp::connect(
                agent_id,
                project,
                command,
                store.clone(),
                default_mode,
                default_config_options,
                cx,
            )
            .await?;
            if let Some(factory) = tools {
                let acp = connection.clone().downcast::<crate::AcpConnection>()
                    .context("Antigravity 需要 ACP v1 连接")?;
                acp.tool_factory.set(factory).map_err(|_| anyhow::anyhow!("重复配置 Weft 工具"))?;
            }
            Ok(connection)
        })
    }

    fn into_any(self: Rc<Self>) -> Rc<dyn std::any::Any> {
        self
    }
}

fn api_key_for_gemini_cli(cx: &mut App) -> Task<Result<String>> {
    let env_var = EnvVar::new("GEMINI_API_KEY".into()).or(EnvVar::new("GOOGLE_AI_API_KEY".into()));
    if let Some(key) = env_var.value {
        return Task::ready(Ok(key));
    }
    let credentials_provider = zed_credentials_provider::global(cx);
    let api_url = GOOGLE_AI_API_URL.to_string();
    cx.spawn(async move |cx| {
        Ok(
            ApiKey::load_from_system_keychain(&api_url, credentials_provider.as_ref(), cx)
                .await?
                .key()
                .to_string(),
        )
    })
}

fn is_registry_agent(agent_id: impl Into<AgentId>, cx: &App) -> bool {
    let agent_id = agent_id.into();
    let is_in_registry = project::AgentRegistryStore::try_global(cx)
        .map(|store| store.read(cx).agent(&agent_id).is_some())
        .unwrap_or(false);
    let is_settings_registry = cx.read_global(|settings: &SettingsStore, _| {
        settings
            .get::<AllAgentServersSettings>(None)
            .get(agent_id.as_ref())
            .is_some_and(|s| {
                matches!(
                    s,
                    project::agent_server_store::CustomAgentServerSettings::Registry { .. }
                )
            })
    });
    is_in_registry || is_settings_registry
}

pub fn default_settings_for_agent() -> settings::CustomAgentServerSettings {
    settings::CustomAgentServerSettings::Registry {
        default_mode: None,
        env: Default::default(),
        default_config_options: Default::default(),
        favorite_config_option_values: Default::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use collections::HashMap;
    use gpui::TestAppContext;
    use project::agent_registry_store::{
        AgentRegistryStore, RegistryAgent, RegistryAgentMetadata, RegistryNpxAgent,
    };
    use settings::Settings as _;
    use ui::SharedString;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
    }

    fn init_registry_with_agents(cx: &mut TestAppContext, agent_ids: &[&str]) {
        let agents: Vec<RegistryAgent> = agent_ids
            .iter()
            .map(|id| {
                let id = SharedString::from(id.to_string());
                RegistryAgent::Npx(RegistryNpxAgent {
                    metadata: RegistryAgentMetadata {
                        id: AgentId::new(id.clone()),
                        name: id.clone(),
                        description: SharedString::from(""),
                        version: SharedString::from("1.0.0"),
                        repository: None,
                        website: None,
                        license_url: None,
                        icon_path: None,
                    },
                    package: id,
                    args: Vec::new(),
                    env: HashMap::default(),
                })
            })
            .collect();
        cx.update(|cx| {
            AgentRegistryStore::init_test_global(cx, agents);
        });
    }

    fn set_agent_server_settings(
        cx: &mut TestAppContext,
        entries: Vec<(&str, settings::CustomAgentServerSettings)>,
    ) {
        cx.update(|cx| {
            AllAgentServersSettings::override_global(
                project::agent_server_store::AllAgentServersSettings(
                    entries
                        .into_iter()
                        .map(|(name, settings)| (name.to_string(), settings.into()))
                        .collect(),
                ),
                cx,
            );
        });
    }

    #[gpui::test]
    fn test_unknown_agent_is_not_registry(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            assert!(!is_registry_agent("my-custom-agent", cx));
        });
    }

    #[gpui::test]
    fn test_agent_in_registry_store_is_registry(cx: &mut TestAppContext) {
        init_test(cx);
        init_registry_with_agents(cx, &["some-new-registry-agent"]);
        cx.update(|cx| {
            assert!(is_registry_agent("some-new-registry-agent", cx));
            assert!(!is_registry_agent("not-in-registry", cx));
        });
    }

    #[gpui::test]
    fn test_agent_with_registry_settings_type_is_registry(cx: &mut TestAppContext) {
        init_test(cx);
        set_agent_server_settings(
            cx,
            vec![(
                "agent-from-settings",
                settings::CustomAgentServerSettings::Registry {
                    env: HashMap::default(),
                    default_mode: None,
                    default_config_options: HashMap::default(),
                    favorite_config_option_values: HashMap::default(),
                },
            )],
        );
        cx.update(|cx| {
            assert!(is_registry_agent("agent-from-settings", cx));
        });
    }
}
