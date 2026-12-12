use anyhow::{Context as _, Result, bail, ensure};
use credentials_provider::CredentialsProvider;
use futures::AsyncReadExt;
use gpui::AsyncApp;
use http_client::{AsyncBody, HttpClient, HttpRequestExt, Request, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const CLIENT_ID: &str = "weft";
const CONSOLE: &str = "https://opencode.ai/console/";
pub(super) const CREDENTIALS_KEY: &str = "https://opencode.ai/console/auth/device";

async fn post(client: &dyn HttpClient, endpoint: &str, body: Value) -> Result<Value> {
    let request = Request::post(format!("{CONSOLE}auth/device/{endpoint}"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .header("User-Agent", "Weft")
        .timeout(Duration::from_secs(30))
        .body(AsyncBody::from(body.to_string()))?;
    let response = client
        .send(request)
        .await
        .context("无法连接 OpenCode 控制台")?;
    let status = response.status();
    let mut bytes = Vec::new();
    response
        .into_body()
        .take(64 * 1024)
        .read_to_end(&mut bytes)
        .await?;
    let value: Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("OpenCode 授权响应无效（HTTP {status}）"))?;
    match value.get("error").and_then(Value::as_str) {
        Some("authorization_pending" | "slow_down") => Ok(value),
        Some("access_denied") => bail!("已拒绝 OpenCode 登录授权。"),
        Some("expired_token") => bail!("OpenCode 验证码已过期，请重新登录。"),
        Some("invalid_grant") => bail!("OpenCode 会话已失效，请退出后重新登录。"),
        Some(_) => bail!("OpenCode 授权失败（HTTP {status}），请重新登录。"),
        None if status.is_success() => Ok(value),
        None => bail!("OpenCode 授权请求失败（HTTP {status}）"),
    }
}

#[derive(Deserialize)]
pub(super) struct Device {
    device_code: String,
    pub user_code: String,
    verification_uri_complete: String,
    expires_in: u32,
    interval: u32,
}

impl Device {
    pub async fn start(client: &dyn HttpClient) -> Result<Self> {
        let response = post(
            client,
            "code",
            json!({
                "client_id": CLIENT_ID,
                "supports_org_scope": true,
            }),
        )
        .await?;
        let device: Self = serde_json::from_value(response)
            .map_err(|_| anyhow::anyhow!("OpenCode 未返回有效的设备授权信息。"))?;
        ensure!(
            !device.device_code.is_empty() && !device.user_code.is_empty() && device.interval > 0,
            "OpenCode 设备授权信息不完整。"
        );
        Ok(device)
    }

    pub fn verification_url(&self) -> Result<String> {
        let console = Url::parse(CONSOLE)?;
        let url = console.join(&self.verification_uri_complete)?;
        ensure!(
            url.origin() == console.origin()
                && url.username().is_empty()
                && url.password().is_none(),
            "OpenCode 返回了无效的登录地址。"
        );
        Ok(url.to_string())
    }

    pub async fn wait(self, client: &dyn HttpClient, cx: &AsyncApp) -> Result<Session> {
        let deadline = Instant::now() + Duration::from_secs(self.expires_in.into());
        let mut interval = Duration::from_secs(self.interval.into());
        loop {
            cx.background_executor()
                .timer(interval.min(deadline.saturating_duration_since(Instant::now())))
                .await;
            ensure!(
                Instant::now() < deadline,
                "OpenCode 验证码已过期，请重新登录。"
            );
            let response = post(
                client,
                "token",
                json!({
                    "client_id": CLIENT_ID,
                    "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
                    "device_code": self.device_code,
                }),
            )
            .await?;
            match response.get("error").and_then(Value::as_str) {
                Some("authorization_pending") => continue,
                Some("slow_down") => interval += Duration::from_secs(5),
                _ => return Session::from_response(response),
            }
        }
    }
}

pub(super) struct Session {
    refresh_token: String,
    access: Option<(Arc<str>, Instant)>,
}

impl Session {
    fn from_response(response: Value) -> Result<Self> {
        #[derive(Deserialize)]
        struct Token {
            access_token: String,
            refresh_token: String,
            expires_in: u32,
        }
        let token: Token = serde_json::from_value(response)
            .map_err(|_| anyhow::anyhow!("OpenCode 未返回有效的登录凭据。"))?;
        ensure!(
            !token.access_token.is_empty()
                && !token.refresh_token.is_empty()
                && token.expires_in > 0,
            "OpenCode 登录凭据不完整。"
        );
        let lifetime = Duration::from_secs(token.expires_in.into());
        let expires = Instant::now() + lifetime - (lifetime / 2).min(Duration::from_secs(60));
        Ok(Self {
            refresh_token: token.refresh_token,
            access: Some((token.access_token.into(), expires)),
        })
    }

    pub fn access_token(&self) -> Option<Arc<str>> {
        self.access
            .as_ref()
            .filter(|(_, expires)| *expires > Instant::now())
            .map(|(token, _)| token.clone())
    }

    pub async fn load(provider: &dyn CredentialsProvider, cx: &AsyncApp) -> Result<Option<Self>> {
        let Some((_, bytes)) =
            language_model::read_credentials(provider, CREDENTIALS_KEY, cx).await?
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            refresh_token: String::from_utf8(bytes)?,
            access: None,
        }))
    }

    pub async fn save(&self, provider: &dyn CredentialsProvider, cx: &AsyncApp) -> Result<()> {
        // Keep short-lived access tokens in memory to stay within Windows credential size limits.
        provider
            .write_credentials(CREDENTIALS_KEY, "OAuth", self.refresh_token.as_bytes(), cx)
            .await
            .context("无法保存 OpenCode 登录凭据")
    }

    pub fn refresh(
        &self,
        client: Arc<dyn HttpClient>,
    ) -> impl Future<Output = Result<Self>> + use<> {
        let refresh_token = self.refresh_token.clone();
        async move {
            let response = post(
                client.as_ref(),
                "token",
                json!({
                    "client_id": CLIENT_ID,
                    "grant_type": "refresh_token",
                    "refresh_token": refresh_token,
                }),
            )
            .await?;
            Self::from_response(response)
        }
    }
}
