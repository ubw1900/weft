use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use collections::{HashMap, HashSet};
use fs::Fs;
use futures::{AsyncReadExt, future::join_all};
use gpui::{
    App, AppContext as _, BackgroundExecutor, Context, Entity, FutureExt as _, Global,
    SharedString, Task,
};
use http_client::{AsyncBody, HttpClient, StatusCode};
use semver::Version;
use serde::{Deserialize, Serialize};
use settings::{RegisterSetting, Settings, SettingsStore};
use util::ResultExt;

use crate::agent_server_store::{AgentServerStore, AllAgentServersSettings, CustomAgentServerSettings};
use crate::{AgentId, DisableAiSettings};

const REGISTRY_URL: &str = "https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json";
const REFRESH_THROTTLE_DURATION: Duration = Duration::from_secs(60 * 60);
// Bound the full request lifecycle, including response body reads; the shared
// HTTP client only has a connect timeout.
const REGISTRY_FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const REGISTRY_ICON_FETCH_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
pub struct RegistryAgentMetadata {
    pub id: AgentId,
    pub name: SharedString,
    pub description: SharedString,
    pub version: SharedString,
    pub repository: Option<SharedString>,
    pub website: Option<SharedString>,
    pub license_url: Option<SharedString>,
    pub icon_path: Option<SharedString>,
}

#[derive(Clone, Debug)]
pub struct RegistryBinaryAgent {
    pub metadata: RegistryAgentMetadata,
    pub targets: HashMap<String, RegistryTargetConfig>,
    pub supports_current_platform: bool,
}

#[derive(Clone, Debug)]
pub struct RegistryNpxAgent {
    pub metadata: RegistryAgentMetadata,
    pub package: SharedString,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
}

#[derive(Clone, Debug)]
pub enum RegistryAgent {
    Binary(RegistryBinaryAgent),
    Npx(RegistryNpxAgent),
}

impl RegistryAgent {
    pub fn metadata(&self) -> &RegistryAgentMetadata {
        match self {
            RegistryAgent::Binary(agent) => &agent.metadata,
            RegistryAgent::Npx(agent) => &agent.metadata,
        }
    }

    pub fn id(&self) -> &AgentId {
        &self.metadata().id
    }

    pub fn name(&self) -> &SharedString {
        &self.metadata().name
    }

    pub fn description(&self) -> &SharedString {
        &self.metadata().description
    }

    pub fn version(&self) -> &SharedString {
        &self.metadata().version
    }

    pub fn repository(&self) -> Option<&SharedString> {
        self.metadata().repository.as_ref()
    }

    pub fn website(&self) -> Option<&SharedString> {
        self.metadata().website.as_ref()
    }

    pub fn license_url(&self) -> Option<&SharedString> {
        self.metadata().license_url.as_ref()
    }

    pub fn icon_path(&self) -> Option<&SharedString> {
        self.metadata().icon_path.as_ref()
    }

    pub fn supports_current_platform(&self) -> bool {
        match self {
            RegistryAgent::Binary(agent) => agent.supports_current_platform,
            RegistryAgent::Npx(_) => true,
        }
    }
}

#[derive(Clone, Debug)]
pub struct RegistryTargetConfig {
    pub archive: String,
    pub cmd: String,
    pub args: Vec<String>,
    pub sha256: Option<String>,
    pub env: HashMap<String, String>,
}

#[derive(RegisterSetting)]
pub struct AgentRegistrySettings {
    pub auto_update: bool,
}

impl Settings for AgentRegistrySettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self {
            auto_update: content
                .agent
                .as_ref()
                .and_then(|agent| agent.auto_update_external_agents)
                .unwrap_or(false),
        }
    }
}

struct GlobalAgentRegistryStore(Entity<AgentRegistryStore>);

impl Global for GlobalAgentRegistryStore {}

pub struct AgentRegistryStore {
    fs: Arc<dyn Fs>,
    http_client: Arc<dyn HttpClient>,
    agents: Vec<RegistryAgent>,
    index: RegistryIndex,
    updates: HashMap<AgentId, (RegistryAgent, RegistryEntry)>,
    installing: HashSet<AgentId>,
    pending_save: Option<Task<()>>,
    fetch_error: Option<SharedString>,
    pending_refresh: Option<Task<()>>,
    last_refresh: Option<Instant>,
}

impl AgentRegistryStore {
    /// Initialize the global AgentRegistryStore.
    ///
    /// Load the approved versions before checking the network for updates.
    pub fn init_global(
        cx: &mut App,
        fs: Arc<dyn Fs>,
        http_client: Arc<dyn HttpClient>,
    ) -> Entity<Self> {
        if let Some(store) = Self::try_global(cx) {
            return store;
        }

        let store = cx.new(|cx| Self::new(fs, http_client, cx));
        cx.set_global(GlobalAgentRegistryStore(store.clone()));

        store
    }

    pub fn global(cx: &App) -> Entity<Self> {
        cx.global::<GlobalAgentRegistryStore>().0.clone()
    }

    pub fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalAgentRegistryStore>()
            .map(|store| store.0.clone())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn init_test_global(cx: &mut App, agents: Vec<RegistryAgent>) -> Entity<Self> {
        let fs: Arc<dyn Fs> = fs::FakeFs::new(cx.background_executor().clone());
        let store = cx.new(|_cx| Self {
            fs,
            http_client: http_client::FakeHttpClient::with_404_response(),
            agents,
            index: RegistryIndex::default(),
            updates: HashMap::default(),
            installing: HashSet::default(),
            pending_save: None,
            fetch_error: None,
            pending_refresh: None,
            last_refresh: None,
        });
        cx.set_global(GlobalAgentRegistryStore(store.clone()));
        store
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_agents(&mut self, agents: Vec<RegistryAgent>, cx: &mut Context<Self>) {
        self.agents = agents;
        cx.notify();
    }

    pub fn agents(&self) -> &[RegistryAgent] {
        &self.agents
    }

    pub fn agent(&self, id: &AgentId) -> Option<&RegistryAgent> {
        self.agents.iter().find(|agent| agent.id() == id)
    }

    pub fn is_fetching(&self) -> bool {
        self.pending_refresh.is_some()
    }

    pub fn fetch_error(&self) -> Option<SharedString> {
        self.fetch_error.clone()
    }

    pub fn pending_updates(&self) -> impl Iterator<Item = &RegistryAgent> {
        self.updates.values().map(|(agent, _)| agent)
    }

    fn apply_registry(
        &mut self,
        mut index: RegistryIndex,
        mut agents: Vec<RegistryAgent>,
        cx: &mut Context<Self>,
    ) {
        self.updates.clear();
        if !AgentRegistrySettings::get_global(cx).auto_update {
            // The cached entries also contain the executable URLs, checksums, and launch
            // arguments. Keeping only the old version string would still install new code.
            for current in &self.agents {
                let id = current.id();
                if !is_installed(id, cx) {
                    continue;
                }
                let Some(previous) = self.index.agents.iter().find(|entry| entry.id == id.as_ref())
                else {
                    continue;
                };
                let candidate = agents.iter_mut().find(|agent| agent.id() == id);
                let entry = index.agents.iter_mut().find(|entry| entry.id == id.as_ref());
                if let (Some(candidate), Some(entry)) = (candidate, entry) {
                    let candidate = std::mem::replace(candidate, current.clone());
                    let entry = std::mem::replace(entry, previous.clone());
                    if !self.installing.contains(id)
                        && candidate.supports_current_platform()
                        && is_new_version(current.version(), candidate.version())
                    {
                        self.updates.insert(id.clone(), (candidate, entry));
                    }
                } else {
                    index.agents.retain(|entry| entry.id != id.as_ref());
                    index.agents.push(previous.clone());
                    agents.push(current.clone());
                }
            }
        }
        self.index = index;
        self.agents = agents;
        self.save_registry(cx);
    }

    fn save_registry(&mut self, cx: &mut Context<Self>) {
        let Some(content) = serde_json::to_string(&self.index).log_err() else {
            return;
        };
        let fs = self.fs.clone();
        // Concurrent confirmations must not let an earlier snapshot overwrite a later one.
        let previous = self.pending_save.take();
        self.pending_save = Some(cx.background_spawn(async move {
            if let Some(previous) = previous {
                previous.await;
            }
            fs.atomic_write(registry_cache_path(), content).await.log_err();
        }));
    }

    pub fn confirm_update(
        &mut self,
        id: &AgentId,
        version: &str,
        servers: Entity<AgentServerStore>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some((agent, entry)) = self
            .updates
            .get(id)
            .filter(|(agent, _)| agent.version().as_ref() == version && is_installed(id, cx))
            .cloned()
        else {
            return Task::ready(Err(anyhow!("此更新已失效，请重新打开 ACP 注册表检查更新")));
        };
        let install = servers.update(cx, |servers, cx| servers.install_registry_update(&agent, cx));
        let id = id.clone();
        self.updates.remove(&id);
        self.installing.insert(id.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = install.await;
            this.update(cx, |this, cx| {
                this.installing.remove(&id);
                result?;
                let current = this.agents.iter_mut().find(|agent| agent.id() == &id);
                let cached = this.index.agents.iter_mut().find(|entry| entry.id == id.as_ref());
                let (Some(current), Some(cached)) = (current, cached) else {
                    bail!("ACP 注册表中已找不到 {id}");
                };
                *current = agent;
                *cached = entry;
                this.save_registry(cx);
                cx.notify();
                Ok(())
            })?
        })
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.pending_refresh.is_some() || DisableAiSettings::get_global(cx).disable_ai {
            return;
        }

        self.fetch_error = None;
        self.last_refresh = Some(Instant::now());
        cx.notify();

        let fs = self.fs.clone();
        let http_client = self.http_client.clone();
        let executor = cx.background_executor().clone();

        self.pending_refresh = Some(cx.spawn(async move |this, cx| {
            let result = match fetch_registry_index(http_client.clone(), &executor).await {
                Ok(index) => build_registry_agents(fs, http_client, index, true, &executor).await,
                Err(error) => {
                    log::error!("AgentRegistryStore::refresh: 获取失败: {error:#}");
                    Err(error)
                }
            };

            this.update(cx, |this, cx| {
                this.pending_refresh = None;
                match result {
                    Ok((index, agents)) => {
                        this.apply_registry(index, agents, cx);
                        this.fetch_error = None;
                    }
                    Err(error) => {
                        this.fetch_error = Some(SharedString::from(format!("{error:#}")));
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Refresh the registry if it hasn't been refreshed recently.
    ///
    /// This is useful to call when using a registry-based agent to check for
    /// updates without making too many network requests. The refresh is
    /// throttled to at most once per hour.
    pub fn refresh_if_stale(&mut self, cx: &mut Context<Self>) {
        let should_refresh = self
            .last_refresh
            .map(|last| last.elapsed() >= REFRESH_THROTTLE_DURATION)
            .unwrap_or(true);

        if should_refresh {
            self.refresh(cx);
        }
    }

    fn new(fs: Arc<dyn Fs>, http_client: Arc<dyn HttpClient>, cx: &mut Context<Self>) -> Self {
        let mut store = Self {
            fs: fs.clone(),
            http_client: http_client.clone(),
            agents: Vec::new(),
            index: RegistryIndex::default(),
            updates: HashMap::default(),
            installing: HashSet::default(),
            pending_save: None,
            fetch_error: None,
            pending_refresh: None,
            last_refresh: None,
        };
        if DisableAiSettings::get_global(cx).disable_ai {
            return store;
        }

        let mut auto_update = AgentRegistrySettings::get_global(cx).auto_update;
        cx.observe_global::<SettingsStore>(move |this, cx| {
            let enabled = AgentRegistrySettings::get_global(cx).auto_update;
            let previous_count = this.updates.len();
            this.updates.retain(|id, _| !enabled && is_installed(id, cx));
            if previous_count != this.updates.len() {
                cx.notify();
            }
            if enabled && !auto_update {
                this.refresh(cx);
            }
            auto_update = enabled;
        })
        .detach();

        store.pending_refresh = Some(cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            let (index, agents) = load_cached_registry(fs, http_client, &executor)
                .await
                .log_err()
                .unwrap_or_default();
            this.update(cx, |this, cx| {
                this.pending_refresh = None;
                this.index = index;
                this.agents = agents;
                this.refresh(cx);
                cx.notify();
            })
            .ok();
        }));
        store
    }
}

fn is_installed(id: &AgentId, cx: &App) -> bool {
    matches!(
        AllAgentServersSettings::get_global(cx).get(id.as_ref()),
        Some(CustomAgentServerSettings::Registry { .. })
    )
}

fn is_new_version(current: &str, candidate: &str) -> bool {
    let parse = |version: &str| Version::parse(version.trim_start_matches('v'));
    match (parse(current), parse(candidate)) {
        (Ok(current), Ok(candidate)) => candidate > current,
        _ => candidate != current,
    }
}

async fn load_cached_registry(
    fs: Arc<dyn Fs>,
    http_client: Arc<dyn HttpClient>,
    executor: &BackgroundExecutor,
) -> Result<(RegistryIndex, Vec<RegistryAgent>)> {
    let cache_path = registry_cache_path();
    if !fs.is_file(&cache_path).await {
        return Ok(Default::default());
    }

    let bytes = fs
        .load_bytes(&cache_path)
        .await
        .context("reading cached registry")?;
    let index = serde_json::from_slice(&bytes).context("parsing cached registry")?;
    build_registry_agents(fs, http_client, index, false, executor).await
}

async fn fetch_registry_index(
    http_client: Arc<dyn HttpClient>,
    executor: &BackgroundExecutor,
) -> Result<RegistryIndex> {
    let (status, body) =
        fetch_url_body(http_client, REGISTRY_URL, REGISTRY_FETCH_TIMEOUT, executor)
            .await
            .context("获取 ACP 注册表")?;

    if status.is_client_error() {
        let text = String::from_utf8_lossy(body.as_slice());
        bail!(
            "注册表状态错误 {}, 响应: {text:?}",
            status.as_u16()
        );
    }

    serde_json::from_slice(&body).context("parsing ACP registry")
}

async fn build_registry_agents(
    fs: Arc<dyn Fs>,
    http_client: Arc<dyn HttpClient>,
    index: RegistryIndex,
    update_cache: bool,
    executor: &BackgroundExecutor,
) -> Result<(RegistryIndex, Vec<RegistryAgent>)> {
    let cache_dir = registry_cache_dir();
    fs.create_dir(&cache_dir).await?;

    let icons_dir = cache_dir.join("icons");
    if update_cache {
        fs.create_dir(&icons_dir).await?;
    }

    let current_platform_keys = current_platform_keys().await;
    let icon_paths = resolve_icon_paths(
        &index.agents,
        &icons_dir,
        update_cache,
        fs.clone(),
        http_client.clone(),
        executor,
    )
    .await;

    let mut agents = Vec::new();
    for (entry, icon_path) in index.agents.iter().cloned().zip(icon_paths) {
        let metadata = RegistryAgentMetadata {
            id: AgentId::new(entry.id),
            name: entry.name.into(),
            description: entry.description.into(),
            version: entry.version.into(),
            repository: entry.repository.map(Into::into),
            website: entry.website.map(Into::into),
            license_url: entry.license_url.map(Into::into),
            icon_path,
        };

        let binary_agent = entry.distribution.binary.as_ref().and_then(|binary| {
            if binary.is_empty() {
                return None;
            }

            let mut targets = HashMap::default();
            for (platform, target) in binary.iter() {
                targets.insert(
                    platform.clone(),
                    RegistryTargetConfig {
                        archive: target.archive.clone(),
                        cmd: target.cmd.clone(),
                        args: target.args.clone(),
                        sha256: target.sha256.clone(),
                        env: target.env.clone(),
                    },
                );
            }

            let supports_current_platform = current_platform_keys
                .iter()
                .any(|platform_key| targets.contains_key(*platform_key));

            Some(RegistryBinaryAgent {
                metadata: metadata.clone(),
                targets,
                supports_current_platform,
            })
        });

        let npx_agent = entry.distribution.npx.as_ref().map(|npx| RegistryNpxAgent {
            metadata: metadata.clone(),
            package: npx.package.clone().into(),
            args: npx.args.clone(),
            env: npx.env.clone(),
        });

        let agent = match (binary_agent, npx_agent) {
            (Some(binary_agent), Some(npx_agent)) => {
                if binary_agent.supports_current_platform {
                    RegistryAgent::Binary(binary_agent)
                } else {
                    RegistryAgent::Npx(npx_agent)
                }
            }
            (Some(binary_agent), None) => RegistryAgent::Binary(binary_agent),
            (None, Some(npx_agent)) => RegistryAgent::Npx(npx_agent),
            (None, None) => continue,
        };

        agents.push(agent);
    }

    Ok((index, agents))
}

async fn resolve_icon_paths(
    entries: &[RegistryEntry],
    icons_dir: &Path,
    update_cache: bool,
    fs: Arc<dyn Fs>,
    http_client: Arc<dyn HttpClient>,
    executor: &BackgroundExecutor,
) -> Vec<Option<SharedString>> {
    join_all(entries.iter().map(|entry| {
        let fs = fs.clone();
        let http_client = http_client.clone();
        async move {
            resolve_icon_path(entry, icons_dir, update_cache, fs, http_client, executor)
                .await
                .log_err()
                .flatten()
        }
    }))
    .await
}

async fn resolve_icon_path(
    entry: &RegistryEntry,
    icons_dir: &Path,
    update_cache: bool,
    fs: Arc<dyn Fs>,
    http_client: Arc<dyn HttpClient>,
    executor: &BackgroundExecutor,
) -> Result<Option<SharedString>> {
    let icon_url = resolve_icon_url(entry);
    let Some(icon_url) = icon_url else {
        return Ok(None);
    };

    let icon_path = icons_dir.join(format!("{}.svg", entry.id));
    if update_cache && !fs.is_file(&icon_path).await {
        if let Err(error) = download_icon(fs.clone(), http_client, &icon_url, entry, executor).await
        {
            log::warn!(
                "下载 {} 的 ACP 注册表图标失败: {error:#}",
                entry.id
            );
        }
    }

    if fs.is_file(&icon_path).await {
        Ok(Some(SharedString::from(
            icon_path.to_string_lossy().into_owned(),
        )))
    } else {
        Ok(None)
    }
}

async fn download_icon(
    fs: Arc<dyn Fs>,
    http_client: Arc<dyn HttpClient>,
    icon_url: &str,
    entry: &RegistryEntry,
    executor: &BackgroundExecutor,
) -> Result<()> {
    let (status, body) =
        fetch_url_body(http_client, icon_url, REGISTRY_ICON_FETCH_TIMEOUT, executor)
            .await
            .with_context(|| format!("获取 {} 的图标", entry.id))?;

    if status.is_client_error() {
        let text = String::from_utf8_lossy(body.as_slice());
        bail!("图标状态错误 {}, 响应: {text:?}", status.as_u16());
    }

    let icon_path = registry_cache_dir()
        .join("icons")
        .join(format!("{}.svg", entry.id));
    fs.write(&icon_path, &body).await?;
    Ok(())
}

async fn fetch_url_body(
    http_client: Arc<dyn HttpClient>,
    url: &str,
    timeout: Duration,
    executor: &BackgroundExecutor,
) -> Result<(StatusCode, Vec<u8>)> {
    async {
        let mut response = http_client
            .get(url, AsyncBody::default(), true)
            .await
            .with_context(|| format!("请求 {url}"))?;

        let status = response.status();
        let mut body = Vec::new();
        response
            .body_mut()
            .read_to_end(&mut body)
            .await
            .with_context(|| format!("读取来自 {url} 的响应"))?;

        Ok((status, body))
    }
    .with_timeout(timeout, executor)
    .await
    .map_err(|_| {
        anyhow!(
            "获取 {url} 时在 {} 秒后超时",
            timeout.as_secs()
        )
    })?
}

fn resolve_icon_url(entry: &RegistryEntry) -> Option<String> {
    let icon = entry.icon.as_ref()?;
    if icon.starts_with("https://") || icon.starts_with("http://") {
        return Some(icon.to_string());
    }

    let relative_icon = icon.trim_start_matches("./");
    Some(format!(
        "https://raw.githubusercontent.com/agentclientprotocol/registry/main/{}/{relative_icon}",
        entry.id
    ))
}

/// Registry platform keys for the current host, in order of preference.
pub(crate) async fn current_platform_keys() -> &'static [&'static str] {
    // The probe spawns a process and reads the real filesystem, which the
    // deterministic test scheduler can't drive, so tests assume glibc.
    let prefers_musl = cfg_select! {
        all(target_os = "linux", not(any(test, feature = "test-support"))) => {
            util::libc_type::host_libc_type().await == util::libc_type::LibcType::Musl
        }
        _ => false,
    };

    platform_keys(std::env::consts::OS, std::env::consts::ARCH, prefers_musl)
}

fn platform_keys(os: &str, arch: &str, prefers_musl: bool) -> &'static [&'static str] {
    match (os, arch, prefers_musl) {
        ("macos", "aarch64", _) => &["darwin-aarch64"],
        ("macos", "x86_64", _) => &["darwin-x86_64"],
        ("windows", "aarch64", _) => &["windows-aarch64"],
        ("windows", "x86_64", _) => &["windows-x86_64"],
        ("linux", "aarch64", false) => &["linux-aarch64"],
        ("linux", "x86_64", false) => &["linux-x86_64"],
        // Not every agent publishes a musl build, and the glibc one may still
        // run through a compatibility layer, so keep it as a fallback.
        ("linux", "aarch64", true) => &["linux-aarch64-musl", "linux-aarch64"],
        ("linux", "x86_64", true) => &["linux-x86_64-musl", "linux-x86_64"],
        _ => &[],
    }
}

fn registry_cache_dir() -> PathBuf {
    paths::external_agents_dir().join("registry")
}

fn registry_cache_path() -> PathBuf {
    registry_cache_dir().join("registry.json")
}

#[derive(Default, Deserialize, Serialize)]
struct RegistryIndex {
    #[serde(rename = "version")]
    _version: String,
    agents: Vec<RegistryEntry>,
}

#[derive(Clone, Deserialize, Serialize)]
struct RegistryEntry {
    id: String,
    name: String,
    version: String,
    description: String,
    #[serde(default)]
    repository: Option<String>,
    #[serde(default)]
    website: Option<String>,
    #[serde(default)]
    license_url: Option<String>,
    #[serde(default)]
    icon: Option<String>,
    distribution: RegistryDistribution,
}

#[derive(Clone, Deserialize, Serialize)]
struct RegistryDistribution {
    #[serde(default)]
    binary: Option<HashMap<String, RegistryBinaryTarget>>,
    #[serde(default)]
    npx: Option<RegistryNpxDistribution>,
}

#[derive(Clone, Deserialize, Serialize)]
struct RegistryBinaryTarget {
    archive: String,
    cmd: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    env: HashMap<String, String>,
}

#[derive(Clone, Deserialize, Serialize)]
struct RegistryNpxDistribution {
    package: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: HashMap<String, String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_platform_keys() {
        assert_eq!(platform_keys("macos", "aarch64", false), ["darwin-aarch64"]);
        assert_eq!(
            platform_keys("windows", "x86_64", false),
            ["windows-x86_64"]
        );
        assert_eq!(platform_keys("linux", "x86_64", false), ["linux-x86_64"]);
        assert_eq!(
            platform_keys("linux", "aarch64", true),
            ["linux-aarch64-musl", "linux-aarch64"]
        );
        assert_eq!(platform_keys("macos", "aarch64", true), ["darwin-aarch64"]);
        assert!(platform_keys("freebsd", "x86_64", false).is_empty());
        assert!(platform_keys("linux", "riscv64", false).is_empty());
    }
}
