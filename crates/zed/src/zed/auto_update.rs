#[cfg(unix)]
mod unix;

use anyhow::{Context as _, Result, ensure};
use futures::AsyncReadExt;
use github_releases::{GithubRelease, download_server_raw_binary};
use gpui::{App, AsyncApp, BackgroundExecutor, Global, PromptButton, PromptLevel, actions};
use http_client::{HttpClient, HttpRequestExt, Request};
use release_channel::{AppVersion, ReleaseChannel};
use semver::Version;
use settings::Settings;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use workspace::WorkspaceSettings;

const REPOSITORY: &str = "ubw1900/weft";

fn installer_name() -> String {
    let extension = match std::env::consts::OS {
        "windows" => "exe",
        "macos" => "dmg",
        _ => "tar.gz",
    };
    format!("Weft-{}.{extension}", std::env::consts::ARCH)
}

actions!(
    auto_update,
    [
        /// 检查并下载 Weft 正式版更新。
        Check,
    ]
);

#[derive(Default)]
struct Updater {
    busy: bool,
    prompted_version: Option<Version>,
}

impl Global for Updater {}

struct Update {
    version: Version,
    path: PathBuf,
    #[cfg(unix)]
    digest: String,
    // Deny writes and deletion between verification and launching Setup on Windows.
    _verified_file: File,
}

pub(super) fn init(cx: &mut App) {
    cx.on_action(|_: &Check, cx| cx.defer(|cx| check(true, cx)));
    if cfg!(debug_assertions)
        || *zed_env_vars::ZED_STATELESS
        || ReleaseChannel::try_global(cx) != Some(ReleaseChannel::Stable)
        || !matches!(std::env::consts::ARCH, "x86_64" | "aarch64")
    {
        return;
    }
    #[cfg(windows)]
    if !std::env::current_exe().is_ok_and(|exe| exe.with_file_name("unins000.exe").is_file()) {
        return;
    }
    #[cfg(unix)]
    if unix::installed_bundle().is_none() {
        return;
    }

    cx.set_global(Updater::default());
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(Duration::from_secs(15))
            .await;
        loop {
            cx.update(|cx| check(false, cx));
            cx.background_executor()
                .timer(Duration::from_secs(4 * 60 * 60))
                .await;
        }
    })
    .detach();
}

fn check(manual: bool, cx: &mut App) {
    if !cx.has_global::<Updater>() {
        crate::show_toast_in_active_workspace("仅独立安装的 Weft 正式版支持应用内更新。", cx);
        return;
    }
    if !manual && !WorkspaceSettings::get_global(cx).auto_update {
        return;
    }
    let updater = cx.global_mut::<Updater>();
    if updater.busy {
        if manual {
            crate::show_toast_in_active_workspace("正在处理 Weft 更新…", cx);
        }
        return;
    }
    updater.busy = true;
    let skipped_version = if manual {
        None
    } else {
        updater.prompted_version.clone()
    };
    if manual {
        crate::show_toast_in_active_workspace("正在检查并下载 Weft 更新…", cx);
    }
    let current = AppVersion::global(cx);
    let http = cx.http_client();
    let executor = cx.background_executor().clone();
    let download = cx
        .background_executor()
        .spawn(async move { fetch_update(current, skipped_version, http, &executor).await });
    cx.spawn(async move |cx| {
        match download.await {
            Ok(Some(update)) => {
                if (manual || cx.update(|cx| WorkspaceSettings::get_global(cx).auto_update))
                    && let Err(error) = offer_update(update, cx).await
                {
                    report_error(error, true, cx);
                }
            }
            Ok(None) if manual => {
                cx.update(|cx| crate::show_toast_in_active_workspace("Weft 已是最新版本。", cx));
            }
            Ok(None) => {}
            Err(error) => report_error(error, manual, cx),
        }
        cx.update(|cx| cx.global_mut::<Updater>().busy = false);
    })
    .detach();
}

fn report_error(error: anyhow::Error, notify: bool, cx: &AsyncApp) {
    log::warn!("Weft 更新失败：{error:#}");
    if notify {
        cx.update(|cx| crate::show_toast_in_active_workspace(&format!("更新失败：{error}"), cx));
    }
}

async fn fetch_update(
    current: Version,
    skipped_version: Option<Version>,
    http: Arc<dyn HttpClient>,
    executor: &BackgroundExecutor,
) -> Result<Option<Update>> {
    let request = Request::get(format!(
        "https://api.github.com/repos/{REPOSITORY}/releases/latest"
    ))
    .timeout(Duration::from_secs(20))
    .body(Default::default())?;
    let mut response = http.send(request).await.context("无法连接 GitHub")?;
    ensure!(
        response.status().is_success(),
        "无法读取 GitHub 正式版：{}",
        response.status()
    );
    let mut body = Vec::new();
    response.body_mut().read_to_end(&mut body).await?;
    let release: GithubRelease =
        serde_json::from_slice(&body).context("无法解析 GitHub 发行信息")?;
    let tag = &release.tag_name;
    let version = Version::parse(tag.strip_prefix('v').context("正式版标签应为 vX.Y.Z")?)?;
    ensure!(
        !release.pre_release && version.pre.is_empty() && version.build.is_empty(),
        "不是正式版标签：{tag}"
    );
    if skipped_version.as_ref() == Some(&version) {
        return Ok(None);
    }

    let installer = installer_name();
    let directory = paths::temp_dir().join(format!("weft-update-{}", std::env::consts::ARCH));
    let path = directory.join(&installer);
    if !version.cmp_precedence(&current).is_gt() {
        if let Err(error) = std::fs::remove_file(path)
            && error.kind() != io::ErrorKind::NotFound
        {
            log::warn!("无法清理 Weft 更新缓存：{error}");
        }
        return Ok(None);
    }

    let asset = release
        .assets
        .iter()
        .find(|asset| asset.name == installer)
        .with_context(|| format!("正式版缺少 {installer} 安装包"))?;
    let digest = asset
        .digest
        .as_deref()
        .context("GitHub 未提供安装包 SHA-256 摘要")?;
    let file = match verified_file(&path, digest)? {
        Some(file) => file,
        None => {
            std::fs::create_dir_all(paths::temp_dir())?;
            let url =
                format!("https://github.com/{REPOSITORY}/releases/download/{tag}/{installer}");
            let download = download_server_raw_binary(
                executor,
                http,
                &url,
                Some(digest),
                &directory,
                &installer,
            );
            smol::future::or(download, async {
                executor.timer(Duration::from_secs(30 * 60)).await;
                anyhow::bail!("下载超时")
            })
            .await
            .context("安装包下载或校验失败")?;
            verified_file(&path, digest)?.context("安装包 SHA-256 校验失败")?
        }
    };
    Ok(Some(Update {
        version,
        path,
        #[cfg(unix)]
        digest: digest.to_owned(),
        _verified_file: file,
    }))
}

fn verified_file(path: &Path, digest: &str) -> Result<Option<File>> {
    let mut options = File::options();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;
        options.share_mode(FILE_SHARE_READ.0);
    }
    let mut file = match options.read(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut hasher = Sha256::new();
    io::copy(&mut file, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize())
        .eq_ignore_ascii_case(digest)
        .then_some(file))
}

async fn offer_update(update: Update, cx: &mut AsyncApp) -> Result<()> {
    let Some(window) = cx.update(super::workspace_windows).first().copied() else {
        return Ok(());
    };
    let relaunch = cfg!(unix) || !paths::is_cli_data_dir_override();
    let prompt = window.update(cx, |_, window, cx| {
        if window.has_active_prompt() {
            return None;
        }
        Some(window.prompt(
            PromptLevel::Info,
            &format!("Weft {} 已下载，是否安装？", update.version),
            Some(if relaunch {
                "安装前会关闭所有 Weft 窗口，完成后自动重启。"
            } else {
                "安装前会关闭所有 Weft 窗口。请在安装后使用原来的数据目录参数重新启动。"
            }),
            &[
                PromptButton::cancel("取消"),
                PromptButton::new("退出并安装"),
            ],
            cx,
        ))
    })?;
    let Some(prompt) = prompt else {
        return Ok(());
    };
    if prompt.await.ok() != Some(1) {
        cx.update(|cx| cx.global_mut::<Updater>().prompted_version = Some(update.version));
        return Ok(());
    }

    #[cfg(unix)]
    let staged = cx
        .background_executor()
        .spawn(async move { unix::StagedBundle::prepare(update) })
        .await?;

    let windows = cx.update(super::workspace_windows);
    if !workspace::prepare_windows_to_quit(&windows, cx).await {
        return Ok(());
    }
    #[cfg(unix)]
    {
        let restart_path = staged.install()?;
        cx.update(|cx| {
            cx.set_restart_path(restart_path);
            cx.restart();
        });
    }
    #[cfg(windows)]
    {
        launch_installer(&update, relaunch)?;
        cx.update(|cx| cx.quit());
    }
    Ok(())
}

#[cfg(windows)]
fn launch_installer(update: &Update, relaunch: bool) -> Result<()> {
    let executable = std::env::current_exe()?;
    let directory = executable.parent().context("找不到 Weft 安装目录")?;
    let mut installer = util::command::new_std_command(&update.path);
    installer
        .current_dir(directory)
        .args([
            "/SP-",
            "/SILENT",
            "/NORESTART",
            "/NOCLOSEAPPLICATIONS",
            "/NORESTARTAPPLICATIONS",
            "/update=true",
        ])
        .arg(format!("/DIR={}", directory.display()));
    if relaunch {
        installer.arg("/relaunch=true");
    }
    installer.spawn().context("无法启动 Weft 安装程序")?;
    Ok(())
}
