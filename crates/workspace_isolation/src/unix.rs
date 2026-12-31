use crate::{Backend, Identity, Layout, Unavailable};
#[cfg(target_os = "linux")]
use crate::OverlayDriver;
use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::CString, fs::{self, File}, io,
    os::unix::{ffi::OsStrExt, fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt}},
    path::{Path, PathBuf}, process::{Command, Stdio}, time::{Duration, Instant},
};

pub fn create_private(path: &Path) -> Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)?;
    Ok(())
}

pub fn pin(path: &Path) -> Result<File> {
    Ok(File::options().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(path)?)
}

pub(super) fn open_relative(mut parent: File, _: &Path, relative: &Path, directory: bool) -> Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};

    let mut parts = relative.iter().peekable();
    while let Some(part) = parts.next() {
        let name = CString::new(part.as_bytes())?;
        let mut flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        if directory || parts.peek().is_some() { flags |= libc::O_DIRECTORY; }
        // SAFETY: parent and name live through openat; no creation flag requires a mode.
        let descriptor = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
        if descriptor < 0 { return Err(io::Error::last_os_error().into()); }
        // SAFETY: a successful openat transfers ownership of this new descriptor.
        parent = unsafe { File::from_raw_fd(descriptor) };
    }
    Ok(parent)
}

pub fn file_identity(file: &File) -> Result<Identity> {
    let metadata = file.metadata()?;
    Ok(Identity { volume: metadata.dev(), file: u128::from(metadata.ino()).to_le_bytes() })
}

pub fn identity(path: &Path) -> Result<Identity> { file_identity(&pin(path)?) }

pub fn candidates(parent: &Path) -> Result<Vec<Backend>> {
    let mut result = Vec::new();
    #[cfg(target_os = "linux")]
    {
        let name = CString::new(parent.as_os_str().as_bytes())?;
        let mut stats = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: statfs initializes stats on success and does not retain the pointers.
        if unsafe { libc::statfs(name.as_ptr(), stats.as_mut_ptr()) } != 0 { return Err(io::Error::last_os_error().into()); }
        match unsafe { stats.assume_init() }.f_type as u32 {
            0x9123_683e => result.push(Backend::Btrfs),
            0x2fc1_2fc2 => result.push(Backend::Zfs),
            _ => {}
        }
        result.extend([Backend::Reflink, Backend::Overlay]);
    }
    #[cfg(target_os = "macos")]
    {
        let _ = parent;
        result.extend([Backend::Apfs, Backend::Zfs]);
    }
    Ok(result)
}

fn program(name: &str) -> Result<PathBuf> {
    ["/usr/sbin", "/sbin", "/usr/bin", "/bin", "/usr/local/sbin", "/usr/local/bin"]
        .into_iter().map(|dir| Path::new(dir).join(name)).find(|path| {
            fs::metadata(path).is_ok_and(|m| m.is_file() && m.uid() == 0 && m.mode() & 0o022 == 0)
        }).ok_or_else(|| Unavailable(format!("找不到受信任的 {name}")).into())
}

fn run(name: &str, args: &[&str]) -> Result<String> {
    let mut child = Command::new(program(name)?).args(args).current_dir("/")
        .env_clear().env("PATH", "/usr/sbin:/sbin:/usr/bin:/bin").env("LC_ALL", "C")
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let start = Instant::now();
    while child.try_wait()?.is_none() {
        if start.elapsed() > Duration::from_secs(10) {
            child.kill()?;
            child.wait()?;
            bail!("{name} 操作超时");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        if ["permission denied", "operation not permitted", "not supported", "device not found", "not installed", "not available", "not a btrfs"].iter()
            .any(|text| error.to_ascii_lowercase().contains(text)) {
            return Err(Unavailable(format!("{name}: {error}")).into());
        }
        bail!("{name}: {error}");
    }
    Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
}

fn text(path: &Path) -> Result<&str> { path.to_str().context("路径不是 UTF-8") }

#[cfg(target_os = "linux")]
pub fn btrfs(action: &str, path: &Path, target: Option<&Path>) -> Result<()> {
    let mut args = vec!["subvolume", action, text(path)?];
    if let Some(destination) = target { args.push(text(destination)?); }
    run("btrfs", &args)?;
    Ok(())
}

pub fn create_dataset(layout: &mut Layout) -> Result<()> {
    let datasets = run("zfs", &["list", "-H", "-o", "name,mountpoint", "-t", "filesystem"])?;
    let parent = datasets.lines().filter_map(|line| line.split_once('\t'))
        .filter(|(_, mount)| mount.starts_with('/') && layout.root.starts_with(mount))
        .max_by_key(|(_, mount)| mount.len()).map(|(name, _)| name)
        .ok_or_else(|| Unavailable("没有可用的 ZFS 数据集".into()))?;
    let dataset = format!("{parent}/weft-{}", layout.id);
    let option = format!("mountpoint={}", text(&layout.base())?);
    run("zfs", &["create", "-o", &option, &dataset])?;
    layout.dataset = Some(dataset);
    Ok(())
}

pub fn clone_dataset(layout: &Layout, index: usize) -> Result<()> {
    let dataset = layout.dataset.as_ref().context("缺少 ZFS 数据集")?;
    let snapshot = format!("{dataset}@fixed");
    if index == 0 { run("zfs", &["snapshot", &snapshot])?; }
    let option = format!("mountpoint={}", text(&layout.member(index))?);
    run("zfs", &["clone", "-o", &option, &snapshot, &format!("{dataset}-worker-{index}")])?;
    Ok(())
}

pub fn destroy_dataset(layout: &Layout, name: &str) -> Result<()> {
    let base = layout.dataset.as_ref().context("缺少 ZFS 归属记录")?;
    ensure!(base.ends_with(&format!("/weft-{}", layout.id)), "ZFS 归属不符");
    let dataset = if name == "base" { base.clone() } else { format!("{base}-{name}") };
    let actual = run("zfs", &["get", "-H", "-o", "value", "mountpoint", &dataset])?;
    ensure!(Path::new(&actual) == layout.root.join(name), "ZFS 挂载点已改变");
    if name == "base" {
        let snapshots = run("zfs", &["list", "-r", "-H", "-t", "snapshot", "-o", "name", base])?;
        let snapshot = format!("{base}@fixed");
        if snapshots.lines().any(|value| value == snapshot) { run("zfs", &["destroy", &snapshot])?; }
    } else {
        ensure!(run("zfs", &["get", "-H", "-o", "value", "origin", &dataset])? == format!("{base}@fixed"), "ZFS 来源不符");
    }
    run("zfs", &["destroy", &dataset])?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn mounts() -> Result<Vec<(PathBuf, String)>> {
    use std::os::unix::ffi::OsStringExt;
    let table = fs::read("/proc/self/mountinfo")?;
    let mut mounts = Vec::new();
    for line in table.split(|byte| *byte == b'\n').filter(|line| !line.is_empty()) {
        let mut fields = line.split(|byte| *byte == b' ');
        let id = fields.next().context("缺少挂载编号")?;
        let field = fields.nth(3).context("缺少挂载路径")?;
        let mut decoded = Vec::new();
        for (i, part) in field.split(|byte| *byte == b'\\').enumerate() {
            if i == 0 { decoded.extend_from_slice(part); } else {
                let (octal, tail) = part.split_at_checked(3).context("无效挂载路径")?;
                decoded.push(u8::from_str_radix(std::str::from_utf8(octal)?, 8)?);
                decoded.extend_from_slice(tail);
            }
        }
        mounts.push((std::ffi::OsString::from_vec(decoded).into(), std::str::from_utf8(id)?.to_owned()));
    }
    Ok(mounts)
}

#[cfg(target_os = "linux")]
pub fn mount_id(path: &Path) -> Result<Option<String>> {
    Ok(mounts()?.into_iter().find(|(point, _)| point == path).map(|(_, id)| id))
}

#[cfg(target_os = "linux")]
pub fn mount(layout: &Layout, index: usize) -> Result<OverlayDriver> {
    let target = layout.member(index);
    let root = text(&layout.root)?;
    if root.contains([',', ':', '\\']) { return Err(Unavailable("挂载路径包含不支持的分隔符".into()).into()); }
    let options = CString::new(format!("lowerdir={root}/base,upperdir={root}/upper-{index},workdir={root}/work-{index}"))?;
    let path = CString::new(target.as_os_str().as_bytes())?;
    if layout.overlay_driver != Some(OverlayDriver::Fuse) {
        // SAFETY: all paths are owned, NUL-terminated, and valid throughout mount.
        if unsafe { libc::mount(c"overlay".as_ptr(), path.as_ptr(), c"overlay".as_ptr(), libc::MS_NODEV | libc::MS_NOSUID, options.as_ptr().cast()) } == 0 {
            return Ok(OverlayDriver::Kernel);
        }
        let error = io::Error::last_os_error();
        if layout.overlay_driver.is_some()
            || !matches!(error.raw_os_error(), Some(libc::EPERM | libc::EACCES | libc::ENODEV | libc::EINVAL | libc::ENOENT))
        {
            return Err(error.into());
        }
    }
    run("fuse-overlayfs", &["-o", options.to_str()?, text(&target)?])?;
    Ok(OverlayDriver::Fuse)
}

#[cfg(target_os = "linux")]
pub fn unmount(path: &Path) -> Result<()> {
    if mount_id(path)?.is_none() { return Ok(()); }
    let name = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: name is a valid C string, the kernel retains no pointer.
    if unsafe { libc::umount(name.as_ptr()) } != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EPERM) { return Err(error.into()); }
        let helper = if program("fusermount3").is_ok() { "fusermount3" } else { "fusermount" };
        run(helper, &["-u", text(path)?])?;
    }
    ensure!(mount_id(path)?.is_none(), "未能卸载工作区");
    Ok(())
}

pub fn remove_tree(path: &Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    ensure!(!mounts()?.iter().any(|(point, _)| point.starts_with(path)), "拒绝清理挂载中的目录");
    #[cfg(target_os = "macos")]
    {
        let volume = identity(path)?.volume;
        let mut stack = vec![path.to_owned()];
        while let Some(directory) = stack.pop() {
            for entry in fs::read_dir(directory)? {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    ensure!(entry.metadata()?.dev() == volume, "拒绝清理嵌套挂载点");
                    stack.push(entry.path());
                }
            }
        }
    }
    fs::remove_dir_all(path)?;
    Ok(())
}

fn rename(source: &Path, target: &Path, swap: bool) -> Result<()> {
    let from = CString::new(source.as_os_str().as_bytes())?;
    let to = CString::new(target.as_os_str().as_bytes())?;
    // SAFETY: both pathnames are valid C strings for the duration of the syscall.
    #[cfg(target_os = "linux")]
    let result = unsafe { libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(),
        if swap { libc::RENAME_EXCHANGE } else { libc::RENAME_NOREPLACE }) };
    #[cfg(target_os = "macos")]
    let result = unsafe { libc::renameatx_np(libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(),
        if swap { libc::RENAME_SWAP } else { libc::RENAME_EXCL }) };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let result = -1;
    if result != 0 { return Err(io::Error::last_os_error().into()); }
    Ok(())
}

pub fn move_new(source: &Path, target: &Path) -> Result<()> { rename(source, target, false) }

pub fn replace(target: &Path, staged: &Path, backup: &Path) -> Result<()> {
    // Only an explicit executable-state change belongs to the candidate. In particular,
    // don't restore stale read/write bits after a chmod in the original project.
    let current = fs::symlink_metadata(target)?.mode() & 0o777;
    let replacement = File::options().read(true).custom_flags(libc::O_NOFOLLOW).open(staged)?;
    let proposed = replacement.metadata()?.mode() & 0o777;
    let mode = if (current & 0o111 == 0) == (proposed & 0o111 == 0) {
        current
    } else {
        (current & 0o666) | (proposed & 0o111)
    };
    if proposed != mode {
        replacement.set_permissions(fs::Permissions::from_mode(mode))?;
        replacement.sync_all()?;
    }
    rename(staged, target, true)?;
    move_new(staged, backup)
}
