use super::{Update, verified_file};
use anyhow::{Context as _, Result, ensure};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::TempDir;
use util::command::new_std_command;

#[cfg(target_os = "linux")]
const EDITOR: &str = "libexec/weft-editor";
#[cfg(target_os = "linux")]
const CLI: &str = "bin/weft";
#[cfg(target_os = "macos")]
const EDITOR: &str = "Contents/MacOS/weft";
#[cfg(target_os = "macos")]
const CLI: &str = "Contents/MacOS/cli";

pub(super) fn installed_bundle() -> Option<PathBuf> {
    if option_env!("ZED_BUNDLE") != Some("true")
        || option_env!("ZED_BUNDLE_TYPE").is_some()
        || std::env::var_os("ZED_BUNDLE_TYPE").is_some()
        || option_env!("ZED_UPDATE_EXPLANATION").is_some()
        || std::env::var_os("ZED_UPDATE_EXPLANATION").is_some()
    {
        return None;
    }
    let executable = std::env::current_exe().ok()?;
    #[cfg(target_os = "linux")]
    let locations = [paths::home_dir().join(".local/weft.app")];
    #[cfg(target_os = "macos")]
    let locations = [
        PathBuf::from("/Applications/Weft.app"),
        paths::home_dir().join("Applications/Weft.app"),
    ];
    locations.into_iter().find(|bundle| {
        !bundle.is_symlink() && bundle.join(EDITOR) == executable && bundle.join(CLI).is_file()
    })
}

pub(super) struct StagedBundle {
    staging: TempDir,
    incoming: PathBuf,
    installed: PathBuf,
}

impl StagedBundle {
    pub(super) fn prepare(update: Update) -> Result<Self> {
        let installed = installed_bundle().context("找不到可更新的 Weft 安装目录")?;
        let parent = installed.parent().context("找不到应用所在目录")?;
        let staging = tempfile::Builder::new()
            .prefix(".weft-update-")
            .tempdir_in(parent)
            .with_context(|| format!("无法在 {} 暂存更新，请检查写入权限", parent.display()))?;
        let incoming = staging
            .path()
            .join(installed.file_name().context("应用目录名称无效")?);

        // Unix does not lock the cache against writes while the confirmation dialog is open.
        let archive = staging.path().join(super::installer_name());
        fs::copy(&update.path, &archive).context("无法暂存安装包")?;
        verified_file(&archive, &update.digest)?.context("暂存安装包校验失败")?;
        unpack(&archive, &incoming)?;
        ensure!(
            incoming.is_dir() && !incoming.is_symlink(),
            "安装包缺少应用目录"
        );
        for relative_path in [EDITOR, CLI] {
            let metadata = fs::symlink_metadata(incoming.join(relative_path))
                .with_context(|| format!("安装包缺少 {relative_path}"))?;
            ensure!(
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
                "无效的可执行文件：{relative_path}"
            );
        }
        Ok(Self {
            staging,
            incoming,
            installed,
        })
    }

    pub(super) fn install(self) -> Result<PathBuf> {
        ensure!(
            installed_bundle().as_ref() == Some(&self.installed),
            "安装目录已改变，请重试"
        );
        // A failed exchange leaves the running installation untouched. On success the
        // old bundle belongs to the temporary directory, never the other way round.
        renameat_with(
            CWD,
            &self.incoming,
            CWD,
            &self.installed,
            RenameFlags::EXCHANGE,
        )
        .context("无法原子替换 Weft，请检查目录权限和文件系统支持")?;
        if let Err(error) = self.staging.close() {
            log::warn!("清理旧版 Weft 失败：{error}");
        }
        #[cfg(target_os = "linux")]
        return Ok(self.installed.join(EDITOR));
        #[cfg(target_os = "macos")]
        return Ok(self.installed);
    }
}

fn run(command: &mut Command) -> Result<()> {
    let program = command.get_program().to_string_lossy().into_owned();
    let output = command
        .output()
        .with_context(|| format!("无法运行 {program}"))?;
    ensure!(
        output.status.success(),
        "{program} 失败：{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn unpack(archive: &Path, incoming: &Path) -> Result<()> {
    run(new_std_command("/usr/bin/tar")
        .env_remove("TAR_OPTIONS")
        .args(["--no-same-owner", "-xzf"])
        .arg(archive)
        .arg("-C")
        .arg(incoming.parent().context("无效的暂存路径")?)
        .arg("weft.app"))
}

#[cfg(target_os = "macos")]
fn unpack(archive: &Path, incoming: &Path) -> Result<()> {
    let mount = incoming.with_file_name("mount");
    run(new_std_command("/usr/bin/hdiutil")
        .args([
            "attach",
            "-readonly",
            "-nobrowse",
            "-noautoopen",
            "-mountpoint",
        ])
        .arg(&mount)
        .arg(archive))?;
    let copied = run(new_std_command("/usr/bin/ditto")
        .arg(mount.join("Weft.app"))
        .arg(incoming));
    run(new_std_command("/usr/bin/hdiutil")
        .arg("detach")
        .arg(&mount))?;
    copied?;
    run(new_std_command("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(incoming))?;
    run(new_std_command("/usr/bin/codesign")
        .args(["--verify", "-R=identifier \"io.github.jy.Weft\""])
        .arg(incoming))
}
