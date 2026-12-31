use super::{grep_tool::CancelOnDrop, read_file_tool::read_line_range_from_reader};
use crate::{AgentTool, GrepTool, ReadFileTool, collaboration::FilePolicy};
use agent_settings::{AgentProfileId, AgentSettings, ToolPermissions};
use anyhow::{Context as _, Result, ensure};
use gpui::{App, AppContext as _, AsyncApp};
use project::{Project, ProjectPath, WorktreeId, trusted_worktrees::TrustedWorktrees};
use settings::Settings as _;
use std::{
    collections::BTreeMap,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, atomic::{AtomicBool, Ordering}},
    time::SystemTime,
};
use util::rel_path::RelPath;
use workspace_isolation::Identity;

const MAX_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone)]
pub(crate) struct Root {
    directory: PathBuf,
    id: WorktreeId,
    files: Arc<FilePolicy>,
    identity: Option<Identity>,
}

#[derive(Clone, PartialEq)]
pub(crate) struct Version {
    identity: Identity,
    modified: SystemTime,
    length: u64,
}

impl Version {
    fn of(file: &File) -> Result<Self> {
        let metadata = file.metadata()?;
        ensure!(metadata.is_file() && metadata.len() <= MAX_BYTES, "不是普通文件或超过 64 MiB");
        Ok(Self {
            identity: workspace_isolation::file_identity(file)?,
            modified: metadata.modified()?,
            length: metadata.len(),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AccessKind {
    File,
    Directory,
    Deleted,
    Search,
    Hit,
}

impl AccessKind {
    fn directory(self) -> bool { matches!(self, Self::Directory | Self::Search) }
    fn search(self) -> bool { matches!(self, Self::Search | Self::Hit) }
}

#[derive(Clone)]
pub(crate) struct Access {
    root: Root,
    relative: String,
    kind: AccessKind,
    version: Option<Version>,
    pub dirty: bool,
}

pub(crate) fn is_workspace_trusted(project: &Project, cx: &App) -> bool {
    !TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx)
}

fn trusted(project: &Project, cx: &App) -> bool {
    project.is_local() && is_workspace_trusted(project, cx)
}

impl Root {
    pub fn available(project: &Project, cx: &App) -> Result<Vec<Self>> {
        if !trusted(project, cx) { return Ok(Vec::new()); }
        project.visible_worktrees(cx).filter_map(|tree| {
            let tree = tree.read(cx);
            if tree.is_single_file() { return None; }
            let directory = tree.abs_path().to_path_buf();
            Some(FilePolicy::for_project(project, &directory, cx).map(|files| Self {
                directory, files: Arc::new(files), id: tree.id(), identity: None,
            }))
        }).collect()
    }

    pub async fn bind(roots: &mut [Self], cx: &mut AsyncApp) {
        let paths = roots.iter().map(|root| root.directory.clone()).collect::<Vec<_>>();
        let identities = cx.background_spawn(async move {
            paths.iter().map(|path| workspace_isolation::identity(path)).collect::<Vec<_>>()
        }).await;
        for (root, identity) in roots.iter_mut().zip(identities) {
            match identity {
                Ok(identity) => root.identity = Some(identity),
                Err(error) => log::debug!("审查工作树暂不可用：{error:#}"),
            }
        }
    }

    pub fn available_name(&self) -> Option<&str> { self.identity.map(|_| self.name()) }

    pub fn name(&self) -> &str { self.files.root_name() }

    pub fn review_path(roots: &[Self], path: &ProjectPath) -> Option<String> {
        let root = roots.iter().find(|root| root.id == path.worktree_id)?;
        Some(if path.path.is_empty() {
            root.name().to_owned()
        } else {
            format!("{}/{}", root.name(), path.path.as_unix_str())
        })
    }

    fn handle(&self, relative: &str, directory: bool) -> Result<File> {
        let identity = self.identity.context("审查根目录尚未验证")?;
        workspace_isolation::open_scoped(&self.directory, identity, Path::new(relative), directory)
    }

    fn allowed(&self, name: &str, search: bool, permissions: &ToolPermissions) -> bool {
        self.files.allows_review_path(&self.directory, name, ReadFileTool::NAME, permissions)
            && (!search || self.files.allows_review_path(&self.directory, name, GrepTool::NAME, permissions))
    }
}

pub(crate) struct Hit {
    pub path: String,
    pub version: Version,
    pub lines: Vec<(usize, usize, String)>,
}

#[derive(Clone, Copy)]
pub(crate) struct SearchBudget {
    files: usize,
    bytes: u64,
}

impl SearchBudget {
    pub const ROUND: Self = Self { files: 4096, bytes: 128 * 1024 * 1024 };

    pub fn exhausted(self) -> bool { self.files == 0 || self.bytes == 0 }
}

impl Access {
    pub fn open(roots: &[Root], path: &str, kind: AccessKind,
        project: &Project, profile: &AgentProfileId, cx: &App) -> Result<Self> {
        crate::collaboration::validate_relative(path)?;
        let (name, relative) = path.split_once('/').unwrap_or((path, ""));
        let mut matches = roots.iter().filter(|root| root.name() == name);
        let root = matches.next().context("审查路径不属于本地可见工作树")?.clone();
        ensure!(matches.next().is_none(), "工作树名称不唯一");
        ensure!(root.identity.is_some(), "审查工作树当前不可用");
        let mut access = Self { root, relative: relative.to_owned(), kind, version: None, dirty: false };
        access.dirty = access.check(project, profile, cx)?;
        Ok(access)
    }

    pub fn scope(&self) -> Result<ProjectPath> {
        let path = if self.kind.directory() { RelPath::empty_arc() } else { RelPath::from_unix_str(&self.relative)?.into() };
        Ok(ProjectPath { worktree_id: self.root.id, path })
    }

    fn check(&self, project: &Project, profile: &AgentProfileId, cx: &App) -> Result<bool> {
        ensure!(trusted(project, cx), "审查工作区不可信");
        let settings = AgentSettings::get_global(cx);
        let profile = settings.profiles.get(profile).context("审查配置已停用")?;
        ensure!(profile.is_tool_enabled(ReadFileTool::NAME)
            && (!self.kind.search() || profile.is_tool_enabled(GrepTool::NAME))
            && self.root.allowed(&self.relative, self.kind.search(), &settings.tool_permissions), "审查读取未获授权");
        if self.relative.is_empty() {
            ensure!(self.kind.directory(), "不能读取整个工作树");
            return Ok(false);
        }
        let path = ProjectPath { worktree_id: self.root.id, path: RelPath::from_unix_str(&self.relative)?.into() };
        if self.kind == AccessKind::Deleted {
            ensure!(project.entry_for_path(&path, cx).is_none(), "目标仍存在或尚未刷新");
            return Ok(false);
        }
        let entry = project.entry_for_path(&path, cx).context("审查路径不可见")?;
        ensure!(!entry.is_private && !entry.is_external && !entry.is_ignored && !entry.is_fifo
            && entry.is_dir() == self.kind.directory(), "审查路径不可用");
        Ok(!self.kind.directory() && project.get_open_buffer(&path, cx).is_some_and(|buffer| buffer.read(cx).is_dirty()))
    }

    pub fn remember(mut self, accesses: &mut BTreeMap<String, Self>, path: &str, version: Option<Version>) -> Result<()> {
        if let Some(previous) = accesses.get(path) {
            ensure!(previous.kind.directory() == self.kind.directory()
                && (previous.kind == AccessKind::Deleted) == (self.kind == AccessKind::Deleted)
                && previous.dirty == self.dirty, "审查路径已变化");
            if previous.kind.search() { self.kind = previous.kind; }
            self.version.clone_from(&previous.version);
        }
        if let Some(version) = version { self.accept_version(version)?; }
        accesses.insert(path.to_owned(), self);
        Ok(())
    }

    fn accept_version(&mut self, version: Version) -> Result<()> {
        ensure!(self.version.as_ref().is_none_or(|expected| *expected == version), "已读取的文件发生变化，请重新评估");
        self.version = Some(version);
        Ok(())
    }

    pub fn recheck(accesses: &BTreeMap<String, Self>, project: &Project, profile: &AgentProfileId, cx: &App) -> Result<()> {
        let mut checked = collections::HashSet::<WorktreeId>::default();
        for access in accesses.values() {
            if checked.insert(access.root.id) {
                access.root.files.ensure_current(project, &access.root.directory, cx)?;
            }
            ensure!(access.check(project, profile, cx)? == access.dirty, "文件缓冲区状态已变化");
        }
        Ok(())
    }

    pub async fn verify_disk(accesses: &mut BTreeMap<String, Self>, cx: &mut AsyncApp) -> Result<()> {
        if accesses.is_empty() { return Ok(()); }
        let paths = accesses.values().cloned().collect::<Vec<_>>();
        let versions = cx.background_spawn(async move {
            paths.iter().map(|access| {
                if access.kind == AccessKind::Deleted {
                    let parent = access.relative.rsplit_once('/').map_or("", |(parent, _)| parent);
                    access.root.handle(parent, true)?;
                    match access.root.handle(&access.relative, false) {
                        Err(error) if error.downcast_ref::<std::io::Error>()
                            .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) => return Ok(None),
                        Err(error) => return Err(error),
                        Ok(_) => anyhow::bail!("已删除的目标重新出现"),
                    }
                }
                let handle = access.root.handle(&access.relative, access.kind.directory())?;
                if access.kind.directory() { Ok(None) } else { Version::of(&handle).map(Some) }
            }).collect::<Result<Vec<_>>>()
        }).await?;
        for (access, version) in accesses.values_mut().zip(versions) {
            if let Some(version) = version { access.accept_version(version)?; }
        }
        Ok(())
    }

    pub async fn read(&self, start: u32, end: u32, cx: &mut AsyncApp) -> Result<(String, Version)> {
        ensure!(start > 0 && end >= start, "审查文件行号范围无效");
        let root = self.root.clone();
        let relative = self.relative.clone();
        cx.background_spawn(async move {
            let mut file = root.handle(&relative, false)?;
            let version = Version::of(&file)?;
            let text = read_line_range_from_reader((&mut file).take(MAX_BYTES), Some(start), Some(end), &[])?;
            ensure!(!text.contains('\0') && Version::of(&file)? == version, "文件不是文本或读取时已发生变化");
            Ok((text, version))
        }).await
    }

    pub fn search(&self, patterns: Vec<String>, mut budget: SearchBudget, project: &Project, cx: &App)
        -> Result<impl Future<Output = Result<(Vec<Hit>, SearchBudget)>> + use<>>
    {
        ensure!(patterns.iter().all(|pattern| !pattern.trim().is_empty() && pattern.len() <= 256
            && !pattern.contains(['\n', '\r'])), "无效的审查搜索词");
        let tree = project.worktree_for_id(self.root.id, cx).context("审查工作树已关闭")?;
        let snapshot = tree.read(cx).snapshot();
        let permissions = AgentSettings::get_global(cx).tool_permissions.clone();
        let root = self.root.clone();
        let directory: Arc<RelPath> = RelPath::from_unix_str(&self.relative)?.into();
        let cancel = CancelOnDrop(Arc::new(AtomicBool::new(false)));
        let flag = cancel.0.clone();
        let task = cx.background_executor().spawn(async move {
            let mut hits = Vec::new();
            let mut remaining = vec![20usize; patterns.len()];
            let mut chunk = vec![0u8; 32 * 1024];
            let mut line = Vec::new();
            // Use the worktree's existing inventory. A path-only search backend would reopen
            // each candidate after validation, losing the identity of the file we approved.
            for entry in snapshot.traverse_from_path(true, false, false, &directory) {
                ensure!(!flag.load(Ordering::Relaxed), "审查搜索已取消");
                if budget.exhausted() || remaining.iter().all(|count| *count == 0)
                    || !entry.path.starts_with(&directory) { break; }
                budget.files -= 1;
                let name = entry.path.as_unix_str();
                if entry.is_ignored || entry.is_external || entry.is_private || entry.is_fifo
                    || entry.size > MAX_BYTES || !root.allowed(name, true, &permissions) { continue; }
                let mut file = match root.handle(name, false) {
                    Ok(file) => file,
                    Err(error) => { log::debug!("跳过无法安全打开的审查候选：{error}"); continue; }
                };
                let version = Version::of(&file)?;
                let mut lines = Vec::new();
                let mut available = remaining.clone();
                let mut number = 1;
                let mut oversized = false;
                line.clear();
                let partial_file = version.length > budget.bytes;
                let mut reader = (&mut file).take(version.length.min(budget.bytes));
                'scan: loop {
                    ensure!(!flag.load(Ordering::Relaxed), "审查搜索已取消");
                    let size = reader.read(&mut chunk)?;
                    budget.bytes -= size as u64;
                    if size == 0 && partial_file { break; }
                    let bytes = &chunk[..size];
                    if bytes.contains(&0) { lines.clear(); break; }
                    for fragment in bytes.split_inclusive(|byte| *byte == b'\n').chain((size == 0).then_some(&[][..])) {
                        oversized |= line.len() + fragment.len() > 64 * 1024;
                        if !oversized { line.extend_from_slice(fragment); }
                        if size != 0 && !fragment.ends_with(b"\n") { continue; }
                        if !oversized {
                            let Ok(text) = std::str::from_utf8(&line) else {
                                lines.clear();
                                break 'scan;
                            };
                            for (index, (pattern, left)) in patterns.iter().zip(&mut available).enumerate() {
                                if *left > 0 && let Some(offset) = text.find(pattern) {
                                    let excerpt = text[offset..].trim_end().chars().take(100).collect();
                                    lines.push((index, number, excerpt));
                                    *left -= 1;
                                }
                            }
                            if available.iter().all(|count| *count == 0) { break 'scan; }
                        }
                        number += 1;
                        oversized = false;
                        line.clear();
                    }
                    if size == 0 { break; }
                }
                if !lines.is_empty() {
                    ensure!(Version::of(&file)? == version, "搜索时文件已变化");
                    remaining = available;
                    hits.push(Hit { path: format!("{}/{}", root.name(), name), version, lines });
                }
            }
            anyhow::Ok((hits, budget))
        });
        Ok(async move {
            let result = task.await;
            drop(cancel);
            result
        })
    }
}
