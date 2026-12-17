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
use language_model::{ApiKey, EnvVar, GOOGLE_AI_API_URL};
use project::{
    Project,
    agent_server_store::{AgentId, AllAgentServersSettings},
};
use settings::{AgentConfigOptionValue, SettingsStore, update_settings_file};
use std::{rc::Rc, sync::Arc, time::Duration};
use ui::IconName;
use util::ResultExt as _;

pub const GEMINI_ID: &str = "gemini";
pub const CLAUDE_AGENT_ID: &str = "claude-acp";
pub const CODEX_ID: &str = "codex-acp";
pub const CURSOR_ID: &str = "cursor";
pub const ANTIGRAVITY_ID: &str = "antigravity-acp";

const ANTIGRAVITY_MODEL_CACHE_KEY: &str = "antigravity-acp-model-catalog";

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
    login_requests: Option<Subscription>,
}

struct GlobalAntigravityModelCatalog(Entity<AntigravityModelCatalog>);
impl Global for GlobalAntigravityModelCatalog {}

impl AntigravityModelCatalog {
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(global) = cx.try_global::<GlobalAntigravityModelCatalog>() {
            return global.0.clone();
        }
        let config = KeyValueStore::global(cx)
            .read_kvp(ANTIGRAVITY_MODEL_CACHE_KEY)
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
        let catalog = cx.new(|_| Self {
            config,
            ..Self::default()
        });
        cx.set_global(GlobalAntigravityModelCatalog(catalog.clone()));
        catalog
    }

    pub fn config(&self) -> &AntigravityConfigOptions {
        &self.config
    }

    pub fn models(&self) -> Vec<&acp_v2::SessionConfigSelectOption> {
        self.config
            .model_option()
            .map_or_else(Vec::new, Self::choices)
    }

    pub fn is_probing(&self) -> bool {
        self.probe.is_some()
    }

    pub fn error(&self) -> Option<&SharedString> {
        self.error.as_ref()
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

    pub fn can_sign_in(&self) -> bool {
        self.google_sign_in_method().is_some()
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

    pub fn refresh(
        &mut self,
        project: Entity<Project>,
        connection: Option<Rc<dyn AgentConnection>>,
        cx: &mut Context<Self>,
    ) {
        if self.is_probing() {
            return;
        }
        let connection = match connection {
            Some(connection) => Task::ready(Ok(connection)),
            None => {
                let store = project.read(cx).agent_server_store().clone();
                let server = CustomAgentServer::new(AgentId::new(ANTIGRAVITY_ID));
                server.connect(AgentServerDelegate::new(store, None, None), project.clone(), cx)
            }
        };
        self.signed_out_connection = None;
        self.load_models(project, connection, None, cx);
    }

    pub fn sign_in(&mut self, project: Entity<Project>, cx: &mut Context<Self>) {
        if self.is_probing() {
            return;
        }
        let (Some(connection), Some(method)) = (
            self.signed_out_connection.clone(),
            self.google_sign_in_method(),
        ) else {
            return;
        };
        self.login_requests = connection
            .request_elicitations()
            .map(|store| cx.observe(&store, |_, _, cx| cx.notify()));
        self.load_models(project, Task::ready(Ok(connection)), Some(method), cx);
    }

    pub fn stop_waiting_for_login(&mut self, cx: &mut Context<Self>) {
        if !self.signing_in {
            return;
        }
        self.probe = None;
        self.signing_in = false;
        self.login_requests = None;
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
        self.pending_login_request(cx).is_some()
    }

    pub fn open_login_url(&self, cx: &mut App) {
        if let Some((store, id, url)) = self.pending_login_request(cx) {
            cx.open_url(&url);
            store.update(cx, |store, cx| {
                store.respond_to_elicitation(
                    &id,
                    acp_v2::CreateElicitationResponse::new(acp_v2::ElicitationAction::Accept(
                        acp_v2::ElicitationAcceptAction::new(),
                    )),
                    cx,
                );
            });
        }
    }

    fn load_models(
        &mut self,
        project: Entity<Project>,
        connection: Task<Result<Rc<dyn AgentConnection>>>,
        sign_in_method: Option<acp_v2::AuthMethodId>,
        cx: &mut Context<Self>,
    ) {
        self.error = None;
        self.signing_in = sign_in_method.is_some();
        let cache = KeyValueStore::global(cx);
        self.probe = Some(cx.spawn(async move |this, cx| {
            let mut attempted_connection = None;
            let mut authenticating = sign_in_method.is_some();
            let result = async {
                let connection = connection.await?;
                attempted_connection = Some(connection.clone());
                if let Some(method) = sign_in_method {
                    cx.update(|cx| connection.authenticate(method, cx))
                        .await
                        .context("Antigravity 登录未完成")?;
                    authenticating = false;
                    cx.update(|cx| connection.refresh_auth_status(cx));
                }
                let config = Self::probe_models(connection, project, cx).await?;
                cache
                    .write_kvp(ANTIGRAVITY_MODEL_CACHE_KEY.into(), serde_json::to_string(&config)?)
                    .await?;
                anyhow::Ok(config)
            }
            .await;
            this.update(cx, |this, cx| {
                this.probe = None;
                this.signing_in = false;
                this.login_requests = None;
                this.signed_out_connection = None;
                match result {
                    Ok(config) => this.config = config,
                    Err(error)
                        if attempted_connection.is_some() && AuthRequired::from_error(&error).is_some() =>
                    {
                        this.signed_out_connection = attempted_connection;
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

    fn choices(option: &acp_v2::SessionConfigOption) -> Vec<&acp_v2::SessionConfigSelectOption> {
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

    async fn probe_models(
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

    async fn read_probe_options(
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
}

impl CustomAgentServer {
    pub fn new(agent_id: AgentId) -> Self {
        Self { agent_id }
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
        let store = delegate.store.downgrade();
        cx.spawn(async move |cx| {
            if is_registry_agent && agent_id.as_ref() == GEMINI_ID {
                if let Some(api_key) = cx.update(api_key_for_gemini_cli).await.ok() {
                    extra_env.insert("GEMINI_API_KEY".into(), api_key);
                }
            }
            let command = store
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

fn default_settings_for_agent() -> settings::CustomAgentServerSettings {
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
