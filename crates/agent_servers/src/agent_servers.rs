mod acp;
mod antigravity;
mod custom;

#[cfg(any(test, feature = "test-support"))]
pub mod e2e_tests;

use client::ProxySettings;
use collections::{HashMap, HashSet};
pub use antigravity::{
    AntigravityQuotaBucket, AntigravityQuotaGroup, AntigravityQuotaSnapshot,
    AntigravityQuotaWindow, format_quota_reset_time, format_quota_timestamp, format_quota_updated_at,
};
pub use custom::*;
use fs::Fs;
use http_client::read_no_proxy_from_env;
use project::{AgentId, Project, agent_server_store::AgentServerStore};

use acp_thread::AgentConnection;
use agent_client_protocol::v2::schema as acp_v2;
use anyhow::Result;
use gpui::{App, AppContext, Entity, Task};
use settings::{AgentConfigOptionValue, SettingsStore};
use std::{any::Any, rc::Rc, sync::Arc};

#[cfg(any(test, feature = "test-support"))]
pub use acp::test_support::{
    FakeAcpAgentServer, FakeAcpConnectionHarness, connect_fake_acp_connection,
};
pub use acp::{
    AcpConnection, AcpDebugMessage, AcpDebugMessageContent, AcpDebugMessageDirection,
    AcpDebugSubscription, AcpV2Connection, DecodedTerminalNotification, DecodedTerminalUpdate,
    AntigravityPromptUsage, AntigravityWorkspace, EmbeddedAntigravitySession, EmbeddedAntigravitySnapshot,
    GEMINI_TERMINAL_AUTH_METHOD_ID,
    v2_terminal_client_builder,
};

pub type AntigravityToolFactory = Arc<
    dyn Fn(Entity<Project>, Entity<action_log::ActionLog>, bool, &mut App)
        -> Task<Result<Rc<dyn AntigravityTools>>>
        + Send
        + Sync,
>;

pub trait AntigravityTools: Any {
    fn system_prompt(&self, model: &str, defer_system_information: bool, cx: &App) -> Result<String>;
    fn catalog(&self, cx: &mut App) -> Vec<serde_json::Value>;
    fn bind(&self, thread: &Entity<acp_thread::AcpThread>, cx: &mut App) -> Result<()>;
    fn begin(&self, content: Vec<acp_v2::ContentBlock>, cx: &mut App) -> Result<Option<String>>;
    fn history_handoff(&self, _budget: usize, _cx: &App) -> Result<Vec<acp_v2::ContentBlock>> {
        Ok(Vec::new())
    }
    fn finish(&self, cx: &mut App);
    fn history(&self, cx: &App) -> Result<serde_json::Value>;
    fn restore(&self, history: serde_json::Value, cx: &mut App) -> Result<Vec<(String, serde_json::Value)>>;
    fn replay(&self, cx: &mut App) -> Result<()>;
    fn update_tool_preview(&self, id: &str, name: &str, pending: bool, cx: &mut App);
    fn call(
        &self,
        name: &str,
        arguments: serde_json::Value,
        cancellation: watch::Receiver<bool>,
        cx: &mut App,
    ) -> Task<Result<serde_json::Value>>;
}

pub struct AgentServerDelegate {
    store: Entity<AgentServerStore>,
    new_version_available: Option<watch::Sender<Option<String>>>,
    loading_status: Option<watch::Sender<Option<String>>>,
}

impl AgentServerDelegate {
    pub fn new(
        store: Entity<AgentServerStore>,
        new_version_tx: Option<watch::Sender<Option<String>>>,
        loading_status_tx: Option<watch::Sender<Option<String>>>,
    ) -> Self {
        Self {
            store,
            new_version_available: new_version_tx,
            loading_status: loading_status_tx,
        }
    }
}

pub trait AgentServer: Send {
    fn logo(&self) -> ui::IconName;
    fn agent_id(&self) -> AgentId;
    fn connect(
        &self,
        delegate: AgentServerDelegate,
        project: Entity<Project>,
        cx: &mut App,
    ) -> Task<Result<Rc<dyn AgentConnection>>>;

    fn into_any(self: Rc<Self>) -> Rc<dyn Any>;

    fn default_mode(&self, _cx: &App) -> Option<acp_v2::SessionConfigValueId> {
        None
    }

    fn set_default_mode(
        &self,
        _mode_id: Option<acp_v2::SessionConfigValueId>,
        _fs: Arc<dyn Fs>,
        _cx: &mut App,
    ) {
    }

    fn default_config_option(&self, _config_id: &str, _cx: &App) -> Option<AgentConfigOptionValue> {
        None
    }

    fn set_default_config_option(
        &self,
        _config_id: &str,
        _value: Option<AgentConfigOptionValue>,
        _fs: Arc<dyn Fs>,
        _cx: &mut App,
    ) {
    }

    fn favorite_config_option_value_ids(
        &self,
        _config_id: &acp_v2::SessionConfigId,
        _cx: &mut App,
    ) -> HashSet<acp_v2::SessionConfigValueId> {
        HashSet::default()
    }

    fn toggle_favorite_config_option_value(
        &self,
        _config_id: acp_v2::SessionConfigId,
        _value_id: acp_v2::SessionConfigValueId,
        _should_be_favorite: bool,
        _fs: Arc<dyn Fs>,
        _cx: &App,
    ) {
    }
}

impl dyn AgentServer {
    pub fn downcast<T: 'static + AgentServer + Sized>(self: Rc<Self>) -> Option<Rc<T>> {
        self.into_any().downcast().ok()
    }
}

/// Load the default proxy environment variables to pass through to the agent
pub fn load_proxy_env(cx: &mut App) -> HashMap<String, String> {
    let proxy_url = cx
        .read_global(|settings: &SettingsStore, _| settings.get::<ProxySettings>(None).proxy_url());
    let mut env = HashMap::default();

    if let Some(proxy_url) = &proxy_url {
        let env_var = if proxy_url.scheme() == "https" {
            "HTTPS_PROXY"
        } else {
            "HTTP_PROXY"
        };
        env.insert(env_var.to_owned(), proxy_url.to_string());
    }

    if let Some(no_proxy) = read_no_proxy_from_env() {
        env.insert("NO_PROXY".to_owned(), no_proxy);
    } else if proxy_url.is_some() {
        // We sometimes need local MCP servers that we don't want to proxy
        env.insert("NO_PROXY".to_owned(), "localhost,127.0.0.1".to_owned());
    }

    env
}
