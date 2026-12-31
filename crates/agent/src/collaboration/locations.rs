use super::*;
use workspace_isolation::{Backend, Unavailable, candidates, create_private, identity, ordinary};

#[derive(Clone, Debug)]
pub struct Selection {
    pub(super) backend: Backend,
    pub(super) parent: PathBuf,
    pub(super) parent_id: workspace_isolation::Identity,
    pub(super) root_id: workspace_isolation::Identity,
}

#[derive(Clone, Debug)]
pub enum Availability {
    Ready(Selection),
    NeedsProjFs,
    Unsupported(String),
}

pub(super) fn ensure_private(path: &Path) -> Result<()> {
    if let Err(error) = create_private(path)
        && !error.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == std::io::ErrorKind::AlreadyExists)
    { return Err(error); }
    let metadata = fs::symlink_metadata(path)?;
    ensure!(metadata.is_dir() && ordinary(&metadata) && path.canonicalize()? == path, "协作存储目录被重定向");
    Ok(())
}

pub(super) fn data_root(_root: &Path) -> Result<PathBuf> {
    #[cfg(test)]
    let data = _root.parent().context("测试目录没有父目录")?.to_path_buf();
    #[cfg(not(test))]
    let data = paths::data_dir().canonicalize()?;
    Ok(data)
}

pub fn input_root(session: &str) -> PathBuf {
    paths::collaboration_dir(paths::data_dir()).join("workspace-less").join(digest(session.as_bytes()))
}

pub fn is_input_root(root: &Path) -> bool {
    let Some(parent) = root.parent() else { return false };
    #[cfg(not(test))]
    if parent != paths::collaboration_dir(paths::data_dir()).join("workspace-less") { return false; }
    #[cfg(test)]
    if !parent.ends_with("workspace-less") { return false; }
    root.file_name().and_then(|name| name.to_str()).is_some_and(|key| {
        key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

pub(super) fn resolved_root(root: &Path) -> Result<PathBuf> {
    if is_input_root(root) { Ok(root.to_owned()) } else { Ok(root.canonicalize()?) }
}

pub(super) fn input_storage(root: &Path) -> Result<PathBuf> {
    let parent = root.parent().context("缺少分析会话存储区")?;
    let history = parent.parent().context("缺少协作历史目录")?;
    let base = history.parent().context("缺少协作数据目录")?;
    let mut directory = base.parent().context("缺少数据目录")?.canonicalize()?;
    for path in [base, history, parent, root] {
        directory.push(path.file_name().context("无效的协作存储路径")?);
        ensure_private(&directory)?;
    }
    Ok(directory)
}

pub(super) fn storage_parent(root: &Path) -> Result<PathBuf> {
    let parent = paths::collaboration_dir(&data_root(root)?);
    ensure!(!parent.starts_with(root) && !root.starts_with(&parent), "项目与协作存储目录不能互相包含");
    ensure_private(parent.parent().context("协作存储目录没有父目录")?)?;
    ensure_private(&parent)?;
    Ok(parent)
}

pub(super) fn locations(root: &Path, roots: &[PathBuf]) -> Result<Vec<(PathBuf, Backend)>> {
    ensure!(!*zed_env_vars::ZED_STATELESS, "无状态模式无法保存恢复记录");
    let roots = roots.iter().map(fs::canonicalize).collect::<std::io::Result<Vec<_>>>()?;
    ensure!(roots.iter().any(|path| path == root), "目标根已变化");
    #[cfg(not(test))]
    {
        let history = paths::collaboration_dir(&data_root(root)?);
        ensure!(!roots.iter().any(|path| history.starts_with(path) || path.starts_with(&history)), "协作存储区与打开的项目重叠");
    }
    let parent = storage_parent(root)?;
    Ok(candidates(&parent)?
        .into_iter()
        .map(|backend| (parent.clone(), backend))
        .collect())
}

fn trial(layout: Layout) -> Result<()> {
    let mut workspace = PrivateWorkspace::new(layout);
    let result = (|| {
        workspace.create()?;
        let original = workspace.layout().base().join("sample");
        let contents = [7u8; 65536];
        fs::write(&original, contents)?;
        workspace.start(0, &|| Ok(()))?;
        workspace.verify()?;
        let view = workspace.layout().member(0);
        ensure!(fs::read_dir(&view)?.next().transpose()?.is_some(), "成员目录枚举失败");
        let file = view.join("sample");
        ensure!(fs::read(&file)? == contents, "后端未提供基线内容");
        fs::write(&file, b"isolated")?;
        ensure!(fs::read(&file)? == b"isolated" && fs::read(&original)? == contents, "成员写入未隔离");
        fs::remove_file(&file)?;
        ensure!(!file.try_exists()? && fs::read(&original)? == contents, "成员删除未隔离");
        Ok(())
    })();
    workspace.destroy(&|| Ok(())).map_err(|error| anyhow::anyhow!("隔离探测清理失败：{error:#}"))?;
    result
}

pub(super) fn unavailable(error: &anyhow::Error) -> bool {
    error.is::<Unavailable>() || error.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
}

pub fn probe(root: &Path, roots: &[PathBuf]) -> Availability {
    fn detect(root: &Path, roots: &[PathBuf]) -> Result<Availability> {
        let mut reasons = Vec::new();
        #[cfg(windows)]
        let mut projection = false;
        let root = root.canonicalize()?;
        let root_id = identity(&root)?;
        for (parent, backend) in locations(&root, roots)? {
            let layout = Layout::plan(&parent, backend)?;
            let parent_id = layout.parent;
            match trial(layout) {
                Ok(()) => return Ok(Availability::Ready(Selection { parent, backend, parent_id, root_id })),
                Err(error) if unavailable(&error) => {
                    #[cfg(windows)]
                    if backend == Backend::ProjFs && error.is::<Unavailable>() { projection = true; }
                    reasons.push(format!("{backend:?}: {error:#}"));
                }
                Err(error) => return Err(error),
            }
        }
        #[cfg(windows)]
        if projection && workspace_isolation::projfs_disabled()? { return Ok(Availability::NeedsProjFs); }
        Ok(Availability::Unsupported(if reasons.is_empty() { "此项目没有可用的原生文件隔离后端".into() } else { reasons.join("；") }))
    }
    detect(root, roots).unwrap_or_else(|error| Availability::Unsupported(format!("隔离探测失败：{error:#}")))
}
