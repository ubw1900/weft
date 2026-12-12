//! HTTP client shared by Zed's local services.

use gpui::{App, Global};
use http_client::{HttpClientWithUrl, read_proxy_from_env};
use serde::Deserialize;
use settings::{RegisterSetting, Settings};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};
use url::Url;

pub use rpc::*;
pub mod zed_urls;

pub const ZED_URL_SCHEME: &str = "weft";
pub static ZED_APP_PATH: LazyLock<Option<PathBuf>> =
    LazyLock::new(|| std::env::var("ZED_APP_PATH").ok().map(PathBuf::from));

#[derive(Deserialize, RegisterSetting)]
pub struct ClientSettings {
    pub server_url: String,
}

impl Settings for ClientSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self {
            server_url: content.server_url.clone().unwrap(),
        }
    }
}

#[derive(Deserialize, Default, RegisterSetting)]
pub struct ProxySettings {
    pub proxy: Option<String>,
}

impl ProxySettings {
    pub fn proxy_url(&self) -> Option<Url> {
        self.proxy
            .as_deref()
            .map(str::trim)
            .filter(|input| !input.is_empty())
            .and_then(|input| {
                input
                    .parse::<Url>()
                    .inspect_err(|e| log::error!("Error parsing proxy settings: {}", e))
                    .ok()
            })
            .or_else(read_proxy_from_env)
    }
}

impl Settings for ProxySettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self {
            proxy: content
                .proxy
                .as_deref()
                .map(str::trim)
                .filter(|proxy| !proxy.is_empty())
                .map(ToOwned::to_owned),
        }
    }
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Clone, Copy)]
pub struct ProjectId(pub u64);

impl ProjectId {
    pub fn to_proto(self) -> u64 {
        self.0
    }
}

struct GlobalClient(Arc<Client>);
impl Global for GlobalClient {}

pub struct Client {
    http: Arc<HttpClientWithUrl>,
    credentials_provider: Arc<dyn credentials_provider::CredentialsProvider>,
}

impl Client {
    pub fn new(http: Arc<HttpClientWithUrl>) -> Arc<Self> {
        Arc::new(Self {
            http,
            credentials_provider: zed_credentials_provider::global_default(),
        })
    }

    pub fn production(cx: &mut App) -> Arc<Self> {
        let settings = ClientSettings::get_global(cx);
        let http = Arc::new(HttpClientWithUrl::new(
            cx.http_client(),
            settings.server_url.clone(),
            ProxySettings::get_global(cx).proxy.clone(),
        ));
        let client = Arc::new(Self {
            http,
            credentials_provider: zed_credentials_provider::global(cx),
        });
        Self::set_global(client.clone(), cx);
        client
    }

    pub fn global(cx: &App) -> Arc<Self> {
        cx.global::<GlobalClient>().0.clone()
    }

    pub fn set_global(client: Arc<Client>, cx: &mut App) {
        cx.set_global(GlobalClient(client));
    }

    pub fn http_client(&self) -> Arc<HttpClientWithUrl> {
        self.http.clone()
    }

    pub fn credentials_provider(&self) -> Arc<dyn credentials_provider::CredentialsProvider> {
        self.credentials_provider.clone()
    }
}
