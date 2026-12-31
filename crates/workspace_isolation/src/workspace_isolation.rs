//! Adapted from oh-my-pi/crates/iso (MIT, see LICENSE). A stopped view retains
//! its private writes until the caller has durably archived them.

mod cow;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod projfs;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs::{self, File}, path::{Path, PathBuf}};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnableProjFsOutcome {
    Enabled,
    RestartRequired,
    Cancelled,
    StillRunning,
}

pub fn enable_projfs() -> Result<EnableProjFsOutcome> {
    #[cfg(windows)]
    {
        windows::enable_projfs()
    }
    #[cfg(not(windows))]
    {
        anyhow::bail!("仅 Windows 支持启用 ProjFS")
    }
}

pub use cow::clone_file;
#[cfg(windows)]
pub use windows::projfs_disabled;
#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;
pub use platform::{file_identity, identity, move_new, replace};

/// Open beneath the selected directory without following a link at any component.
pub fn open_scoped(root: &Path, expected: Identity, relative: &Path, directory: bool) -> Result<File> {
    ensure!(relative.components().all(|part| matches!(part, std::path::Component::Normal(_))),
        "Expected a relative path beneath the workspace");
    let pinned = platform::pin(root)?;
    ensure!(ordinary(&pinned.metadata()?) && file_identity(&pinned)? == expected, "Workspace changed");
    if relative.as_os_str().is_empty() {
        ensure!(directory, "Expected a file");
        return Ok(pinned);
    }
    let file = platform::open_relative(pinned, root, relative, directory)?;
    let metadata = file.metadata()?;
    ensure!(ordinary(&metadata) && metadata.is_dir() == directory, "Unexpected workspace entry");
    Ok(file)
}

#[derive(Debug)]
pub struct Unavailable(pub String);
impl std::fmt::Display for Unavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}
impl std::error::Error for Unavailable {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Backend {
    Apfs, Btrfs, Zfs, Reflink, Overlay, BlockClone, ProjFs,
}

pub fn candidates(parent: &Path) -> Result<Vec<Backend>> {
    platform::candidates(parent)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub volume: u64,
    pub file: [u8; 16],
}

pub fn ordinary(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 { return false; }
    }
    metadata.is_dir() || metadata.is_file()
}

pub fn valid_entry(path: &Path, metadata: &fs::Metadata) -> bool {
    if ordinary(metadata) { return true; }
    #[cfg(windows)]
    { projfs::managed(path) }
    #[cfg(not(windows))]
    { let _ = path; false }
}

pub fn create_private(path: &Path) -> Result<()> {
    platform::create_private(path)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum OverlayDriver {
    Kernel,
    Fuse,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Layout {
    pub backend: Backend,
    pub root: PathBuf,
    pub id: Uuid,
    pub parent: Identity,
    directories: BTreeMap<String, Identity>,
    projections: BTreeMap<usize, Uuid>,
    mounts: BTreeMap<usize, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    overlay_driver: Option<OverlayDriver>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mount_intent: Option<(usize, Uuid)>,
    dataset: Option<String>,
}

impl Layout {
    pub fn plan(parent: &Path, backend: Backend) -> Result<Self> {
        let id = Uuid::new_v4();
        let parent = parent.canonicalize()?;
        Ok(Self {
            backend, id, root: parent.join(format!(".weft-isolation-{id}")), parent: identity(&parent)?,
            directories: BTreeMap::new(), projections: BTreeMap::new(), mounts: BTreeMap::new(),
            overlay_driver: None, mount_intent: None, dataset: None,
        })
    }

    pub fn base(&self) -> PathBuf { self.root.join("base") }
    pub fn member(&self, index: usize) -> PathBuf { self.root.join(format!("worker-{index}")) }

    fn verify_parent(&self) -> Result<()> {
        let parent = self.root.parent().context("隔离目录没有父目录")?;
        ensure!(self.root == parent.join(format!(".weft-isolation-{}", self.id)) && identity(parent)? == self.parent,
            "工作区父目录已改变");
        Ok(())
    }

    pub fn destroy_remaining(mut self) -> Result<()> {
        self.verify_parent()?;
        match fs::symlink_metadata(&self.root) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
            Ok(metadata) => ensure!(ordinary(&metadata) && metadata.is_dir(), "隔离根目录已改变"),
        }
        let root_id = identity(&self.root)?;
        ensure!(self.directories.get("") == Some(&root_id), "隔离根目录归属无法确认");
        // A previous destroy may have removed some children. Never adopt new entries on retry.
        let mut remaining = BTreeMap::from([(String::new(), root_id)]);
        for entry in fs::read_dir(&self.root)? {
            let name = entry?.file_name().into_string().map_err(|_| anyhow::anyhow!("无效的工作区目录名"))?;
            let expected = self.directories.get(&name).context("工作区有未登记的目录项，保留现场")?;
            remaining.insert(name, *expected);
        }
        self.directories = remaining;
        self.verify()?;
        self.detach_abandoned()?;
        Workspace::new(self).destroy(&|| Ok(()))
    }

    pub fn verify(&self) -> Result<()> {
        self.verify_parent()?;
        ensure!(self.directories.contains_key(""), "不存在工作区归属记录");
        for (name, expected) in &self.directories {
            let path = if name.is_empty() { self.root.clone() } else { self.root.join(name) };
            ensure!(name.is_empty() || (path.parent() == Some(self.root.as_path())
                && path.file_name() == Some(std::ffi::OsStr::new(name))), "无效的工作区子目录");
            #[cfg(windows)]
            if !ordinary(&fs::symlink_metadata(&path)?) {
                let index = name.strip_prefix("worker-").and_then(|s| s.parse::<usize>().ok());
                ensure!(index.is_some_and(|index| self.projections.contains_key(&index))
                    && windows::is_projfs_reparse_point(&path)?,
                    "隔离目录重解析标记已改变");
            }
            #[cfg(target_os = "linux")]
            if let Some(index) = name.strip_prefix("worker-").and_then(|s| s.parse::<usize>().ok())
                && let Some(mount) = self.mounts.get(&index)
                && let Some(actual) = unix::mount_id(&path)?
            {
                ensure!(actual == *mount || (mount.is_empty() && self.pending_mount_matches(index)?), "挂载身份已改变");
                continue;
            }
            ensure!(identity(&path)? == *expected, "隔离目录被替换：{}", path.display());
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn pending_mount_matches(&self, index: usize) -> Result<bool> {
        let Some((pending, token)) = self.mount_intent else { return Ok(false) };
        if pending != index { return Ok(false); }
        let upper = format!("upper-{index}");
        ensure!(self.directories.get(&upper) == Some(&identity(&self.root.join(&upper))?), "挂载写入层已改变");
        let marker = format!(".weft-isolation-{token}");
        for parent in [self.root.join(upper), self.member(index)] {
            let path = parent.join(&marker);
            let metadata = fs::symlink_metadata(path)?;
            ensure!(metadata.is_file() && metadata.len() == 0, "挂载意图与写入层不符");
        }
        Ok(true)
    }

    pub fn detach_abandoned(&self) -> Result<()> {
        #[cfg(target_os = "linux")]
        if self.backend == Backend::Overlay && !self.mounts.is_empty() && self.root.try_exists()? {
            for &index in self.mounts.keys() {
                let path = self.member(index);
                if unix::mount_id(&path)?.is_some() {
                    self.verify()?;
                    unix::unmount(&path)?;
                }
            }
            if let Some((index, token)) = self.mount_intent {
                self.verify()?;
                let upper = format!("upper-{index}");
                ensure!(self.directories.contains_key(&upper), "缺少挂载写入层归属");
                let marker = self.root.join(upper).join(format!(".weft-isolation-{token}"));
                match fs::symlink_metadata(&marker) {
                    Ok(metadata) => {
                        ensure!(metadata.is_file() && metadata.len() == 0, "挂载意图标记已改变");
                        fs::remove_file(marker)?;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Ok(())
    }

    pub fn unchanged(&self, index: usize, relative: &str, bytes: u64) -> Result<bool> {
        #[cfg(windows)]
        if self.backend == Backend::ProjFs {
            return projfs::unchanged(&self.member(index).join(relative));
        }
        #[cfg(target_os = "linux")]
        if self.backend == Backend::Overlay {
            let upper = self.root.join(format!("upper-{index}"));
            // A renamed or opaque parent may redirect an entire subtree. Only an absent
            // top-level upper entry proves that its descendants still come from lower.
            let first = relative.split('/').next().context("无效路径")?;
            return Ok(matches!(fs::symlink_metadata(upper.join(first)), Err(error) if error.kind() == std::io::ErrorKind::NotFound));
        }
        if matches!(self.backend, Backend::Btrfs | Backend::Reflink | Backend::Apfs | Backend::BlockClone) {
            let base = self.directories.get("base").context("缺少基线身份")?;
            let member = self.directories.get(&format!("worker-{index}")).context("缺少成员目录身份")?;
            // Btrfs gives each subvolume its own st_dev, even for snapshots on the same filesystem.
            if self.backend != Backend::Btrfs && base.volume != member.volume { return Ok(false); }
            return Ok(cow::shared_data(
                &self.base().join(relative), base.volume,
                &self.member(index).join(relative), member.volume, bytes,
            ));
        }
        Ok(false)
    }
}

pub struct Workspace {
    layout: Layout,
    pins: Vec<File>,
    #[cfg(windows)]
    sessions: Vec<projfs::Session>,
    #[cfg(target_os = "linux")]
    mounted: Vec<usize>,
}

impl Workspace {
    pub fn new(layout: Layout) -> Self {
        Self {
            layout, pins: Vec::new(),
            #[cfg(windows)] sessions: Vec::new(),
            #[cfg(target_os = "linux")] mounted: Vec::new(),
        }
    }

    pub fn layout(&self) -> &Layout { &self.layout }

    pub fn has_base(&self) -> bool { self.layout.directories.contains_key("base") }

    fn register(&mut self, name: &str) -> Result<()> {
        let path = if name.is_empty() { self.layout.root.clone() } else { self.layout.root.join(name) };
        let file = platform::pin(&path)?;
        self.layout.directories.insert(name.to_owned(), platform::file_identity(&file)?);
        self.pins.push(file);
        Ok(())
    }

    pub fn create(&mut self) -> Result<()> {
        let root = &self.layout.root;
        ensure!(identity(root.parent().context("无效隔离路径")?)? == self.layout.parent, "隔离父目录改变");
        create_private(root)?;
        self.register("")?;
        match self.layout.backend {
            #[cfg(target_os = "linux")]
            Backend::Btrfs => unix::btrfs("create", &self.layout.base(), None)?,
            #[cfg(unix)]
            Backend::Zfs => unix::create_dataset(&mut self.layout)?,
            _ => fs::create_dir(self.layout.base())?,
        }
        self.register("base")
    }

    pub fn start(&mut self, index: usize, check: &dyn Fn() -> Result<()>) -> Result<()> {
        check()?;
        self.layout.verify()?;
        let base = self.layout.base();
        let target = self.layout.member(index);
        let name = format!("worker-{index}");
        match self.layout.backend {
            #[cfg(target_os = "linux")]
            Backend::Btrfs => unix::btrfs("snapshot", &base, Some(&target))?,
            #[cfg(unix)]
            Backend::Zfs => unix::clone_dataset(&self.layout, index)?,
            #[cfg(target_os = "linux")]
            Backend::Overlay => {
                for directory in [format!("upper-{index}"), format!("work-{index}"), name] {
                    fs::create_dir(self.layout.root.join(&directory))?;
                    self.register(&directory)?;
                }
                return self.mount(index);
            }
            #[cfg(windows)]
            Backend::ProjFs => {
                fs::create_dir(&target)?;
                self.register(&name)?;
                let id = Uuid::new_v4();
                self.layout.projections.insert(index, id);
                self.sessions.push(projfs::Session::open(&base, &target, id, true)?);
                return Ok(());
            }
            #[cfg(target_os = "macos")]
            Backend::Apfs => clone_file(&base, &target)?,
            Backend::BlockClone | Backend::Reflink => {
                fs::create_dir(&target)?;
                self.register(&name)?;
                return cow::clone_contents(&base, &target, check);
            }
            _ => return Err(Unavailable("当前平台没有此后端".into()).into()),
        }
        self.register(&name)
    }

    #[cfg(target_os = "linux")]
    fn mount(&mut self, index: usize) -> Result<()> {
        let target = self.layout.member(index);
        if let Some(existing) = unix::mount_id(&target)? {
            ensure!(self.layout.mounts.get(&index) == Some(&existing), "拒绝接管未知挂载");
        } else {
            ensure!(fs::read_dir(&target)?.next().transpose()?.is_none(), "挂载点已被占用");
            let driver = unix::mount(&self.layout, index)?;
            self.layout.overlay_driver = Some(driver);
        }
        let id = unix::mount_id(&target)?.context("挂载未生效")?;
        self.layout.mounts.insert(index, id);
        self.mounted.push(index);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn remount(&mut self, index: usize, record: &dyn Fn(&Layout) -> Result<()>) -> Result<()> {
        let upper = format!("upper-{index}");
        ensure!(self.layout.mounts.contains_key(&index) && self.layout.directories.contains_key(&upper)
            && self.layout.directories.contains_key(&format!("work-{index}")), "挂载归属记录不完整");
        ensure!(self.layout.overlay_driver.is_some(), "旧记录缺少 OverlayFS 驱动类型，拒绝猜测写入层格式");
        let member = self.layout.member(index);
        ensure!(unix::mount_id(&member)?.is_none(), "重新挂载前必须先卸载原视图");
        // The kernel assigns an ID only after mount. A unique empty file in the upper
        // identifies the view if the process exits before that ID can be recorded.
        let token = Uuid::new_v4();
        let marker = format!(".weft-isolation-{token}");
        self.layout.mount_intent = Some((index, token));
        self.layout.mounts.insert(index, String::new());
        record(&self.layout)?;
        File::create_new(self.layout.root.join(upper).join(&marker))?.sync_all()?;
        self.mount(index)?;
        record(&self.layout)?;
        fs::remove_file(member.join(marker))?;
        self.layout.mount_intent = None;
        record(&self.layout)
    }

    pub fn reconnect(layout: Layout, count: usize, record: &dyn Fn(&Layout) -> Result<()>) -> Result<Self> {
        #[cfg(not(target_os = "linux"))]
        let _ = record;
        layout.verify()?;
        let mut workspace = Self::new(layout);
        for name in [String::new(), "base".to_owned()].into_iter().chain((0..count).map(|i| format!("worker-{i}"))) {
            ensure!(workspace.layout.directories.contains_key(&name), "隔离目录登记不完整");
            let path = if name.is_empty() { workspace.layout.root.clone() } else { workspace.layout.root.join(&name) };
            workspace.pins.push(platform::pin(&path)?);
        }
        for index in 0..count {
            match workspace.layout.backend {
                #[cfg(windows)]
                Backend::ProjFs => {
                    let id = workspace.layout.projections.get(&index).context("缺少投影实例编号")?;
                    workspace.sessions.push(projfs::Session::open(&workspace.layout.base(), &workspace.layout.member(index), *id, false)?);
                }
                #[cfg(target_os = "linux")]
                Backend::Overlay => workspace.remount(index, record)?,
                _ => { let _ = index; }
            }
        }
        workspace.verify()?;
        Ok(workspace)
    }

    pub fn verify(&self) -> Result<()> {
        self.layout.verify()?;
        #[cfg(windows)]
        for (&index, &id) in &self.layout.projections {
            ensure!(projfs::active(&self.layout.member(index), id), "投影工作区已断开");
        }
        #[cfg(target_os = "linux")]
        for &index in &self.mounted {
            ensure!(unix::mount_id(&self.layout.member(index))?.is_some(), "成员挂载已断开");
        }
        Ok(())
    }

    pub fn stop(&mut self) -> Result<()> {
        #[cfg(windows)]
        self.sessions.clear();
        self.pins.clear();
        #[cfg(target_os = "linux")]
        while let Some(&index) = self.mounted.last() {
            self.layout.verify()?;
            unix::unmount(&self.layout.member(index))?;
            self.mounted.pop();
        }
        Ok(())
    }

    pub fn destroy(mut self, check: &dyn Fn() -> Result<()>) -> Result<()> {
        self.stop()?;
        if self.layout.directories.is_empty() { return Ok(()); }
        self.layout.verify()?;
        let root = &self.layout.root;
        let mut names: Vec<_> = self.layout.directories.keys().filter(|s| !s.is_empty()).cloned().collect();
        names.sort_by_key(|name| name == "base");
        for name in names {
            check()?;
            ensure!(Some(&identity(root)?) == self.layout.directories.get(""), "工作区根已改变");
            let path = root.join(&name);
            ensure!(Some(&identity(&path)?) == self.layout.directories.get(&name), "清理目录身份已改变");
            match self.layout.backend {
                #[cfg(target_os = "linux")]
                Backend::Btrfs => unix::btrfs("delete", &path, None)?,
                #[cfg(unix)]
                Backend::Zfs => unix::destroy_dataset(&self.layout, &name)?,
                _ => platform::remove_tree(&path)?,
            }
        }
        fs::remove_dir(root)?;
        Ok(())
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        if let Err(error) = self.stop() { log::error!("停止隔离工作区失败：{error:#}"); }
    }
}
