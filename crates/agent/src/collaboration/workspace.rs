use super::*;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use project::{Project, WorktreeSettings};
use settings::{Settings as _, SettingsLocation, SettingsStore};
use std::io::{Read, Write};
use util::{paths::SanitizedPath, rel_path::RelPath};
use workspace_isolation::{Identity, Unavailable, clone_file, identity, ordinary, valid_entry};

const LIMIT: u64 = 10_000_000_000;
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const CHUNK_BYTES: usize = 64 * 1024;

pub(crate) fn validate_relative(path: &str) -> Result<()> {
    for part in path.split('/') {
        let lower = part.to_ascii_lowercase();
        let stem = lower.split('.').next().unwrap_or_default().trim_end();
        ensure!(!part.is_empty() && !part.ends_with(['.', ' ']) && !part.contains('~')
            && !part.contains(['\\', ':', '\0', '<', '>', '"', '|', '?', '*'])
            && !part.chars().any(char::is_control) && lower != ".git"
            && !matches!(stem, "con" | "prn" | "aux" | "nul" | "conin$" | "conout$")
            && !((stem.starts_with("com") || stem.starts_with("lpt")) && stem.len() == 4
                && stem.ends_with(|character: char| character.is_ascii_digit()))
            && !matches!(stem.strip_prefix("com").or_else(|| stem.strip_prefix("lpt")), Some("¹" | "²" | "³")),
            "不安全的项目相对路径：{path}");
    }
    Ok(())
}

pub(super) fn confined(root: &Path, relative: &str) -> Result<PathBuf> {
    validate_relative(relative)?;
    resolve_components(root, relative)
}

fn resolve_components(root: &Path, relative: &str) -> Result<PathBuf> {
    ensure!(valid_entry(root, &fs::symlink_metadata(root)?), "不可信的工作区根");
    let mut path = root.to_owned();
    for part in relative.split_terminator('/') {
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(meta) => ensure!(valid_entry(&path, &meta), "不能访问链接、联接或特殊文件：{relative}"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(path)
}

pub(super) fn write_path(root: &Path, relative: &str) -> Result<PathBuf> {
    ensure!(!protected_path(relative), "禁止修改私有配置、技能或凭据");
    confined(root, relative)
}

fn protected_path(path: &str) -> bool {
    path.split('/').any(private_name) || agent_skills::is_agents_skills_path(Path::new(path))
}

fn private_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == paths::local_settings_folder_name() || name.starts_with(".weft-isolation-")
        || (name.starts_with(".weft-") && (name.ends_with(".staged") || name.ends_with(".original")))
        || matches!(name.as_str(), ".zed" | ".env" | ".npmrc" | ".netrc" | ".ssh" | ".aws" | ".pypirc" | "credentials" | "credentials.json" | "id_rsa" | "id_ed25519")
        || name.starts_with(".env.") || name.ends_with(".pem") || name.ends_with(".key") || name.ends_with(".pfx")
}

#[derive(Clone)]
pub struct FilePolicy {
    pub(super) worktree_id: Option<project::WorktreeId>,
    pub(super) mode: CollaborationMode,
    pub(super) source_id: Option<Identity>,
    root_name: String,
    pub(super) roots: Vec<PathBuf>,
    pub(super) selection: Option<Selection>,
    settings: Vec<(Arc<RelPath>, WorktreeSettings)>,
    pub(super) fs: Arc<dyn ::fs::Fs>,
}

impl FilePolicy {
    pub fn for_project(project: &Project, root: &Path, cx: &gpui::App) -> Result<Self> {
        let tree = project.visible_worktrees(cx)
            .find(|tree| SanitizedPath::new(&tree.read(cx).abs_path()) == SanitizedPath::new(root))
            .context("目标根目录已变化")?;
        let worktree_id = tree.read(cx).id();
        let mut settings = vec![(RelPath::empty_arc(), WorktreeSettings::get_global(cx).clone())];
        for (path, _) in cx.global::<SettingsStore>().local_settings(worktree_id) {
            let location = SettingsLocation { worktree_id, path: &path };
            settings.push((path.clone(), WorktreeSettings::get(Some(location), cx).clone()));
        }
        let root_name = tree.read(cx).root_name().as_unix_str().to_owned();
        let roots = project.visible_worktrees(cx).map(|tree| tree.read(cx).abs_path().to_path_buf()).collect();
        Ok(Self { worktree_id: Some(worktree_id), root_name, roots, selection: None,
            mode: CollaborationMode::Deliver, source_id: None, settings, fs: project.fs().clone() })
    }

    pub fn for_analysis(project: &Project, root: &Path, cx: &gpui::App) -> Result<Self> {
        if locations::is_input_root(root) {
            return Ok(Self {
                worktree_id: None, root_name: "仅本轮输入".into(), roots: Vec::new(),
                selection: None, mode: CollaborationMode::Investigate, source_id: None,
                settings: Vec::new(), fs: project.fs().clone(),
            });
        }
        ensure!(root.is_dir(), "请选择本地目录作为分析工作区");
        let mut files = Self::for_project(project, root, cx)?;
        files.mode = CollaborationMode::Investigate;
        files.source_id = Some(identity(root)?);
        Ok(files)
    }

    pub fn mode(&self) -> CollaborationMode { self.mode }

    pub fn root_id(&self) -> Option<Identity> {
        self.selection.as_ref().map(|selection| selection.root_id).or(self.source_id)
    }

    pub fn root_name(&self) -> &str {
        &self.root_name
    }

    pub fn with_selection(mut self, selection: Selection) -> Self {
        self.selection = Some(selection);
        self
    }

    pub fn ensure_current(&self, project: &Project, root: &Path, cx: &gpui::App) -> Result<()> {
        if self.worktree_id.is_none() {
            ensure!(self.mode == CollaborationMode::Investigate && locations::is_input_root(root), "无效的纯输入协作范围");
            return Ok(());
        }
        if let Some(expected) = self.source_id {
            ensure!(identity(root)? == expected, "分析资料目录已被替换");
        }
        let current = Self::for_project(project, root, cx)?;
        ensure!(current.worktree_id == self.worktree_id && current.settings == self.settings && current.roots == self.roots,
            "项目根或文件规则已变更，请重新启动协作");
        Ok(())
    }

    pub fn allows_attachment(&self, worktree_id: project::WorktreeId, path: &RelPath) -> bool {
        Some(worktree_id) == self.worktree_id && path.ancestors().filter(|path| !path.is_empty())
            .all(|path| self.check(path.as_unix_str()).is_ok())
    }

    pub fn check_material(&self, path: &Path, project: &Project, cx: &gpui::App) -> Result<()> {
        ensure!(self.mode == CollaborationMode::Investigate, "仅分析模式支持资料引用");
        let project_path = project.project_path_for_absolute_path(path, cx).context("资料不属于当前项目")?;
        let entry = project.entry_for_path(&project_path, cx).context("资料不可用或已排除")?;
        ensure!(entry.is_file() && !entry.is_private && !entry.is_external, "不能共享私有、链接或被排除的资料");
        let tree = project.worktree_for_id(project_path.worktree_id, cx).context("资料所在的工作树已关闭")?;
        let tree = tree.read(cx);
        let relative = if project_path.path.is_empty() { tree.root_name() } else { &project_path.path };
        let name = relative.as_unix_str();
        let local = WorktreeSettings::get(Some((&project_path).into()), cx);
        ensure!(!protected_path(name) && [WorktreeSettings::get_global(cx), local].iter().all(|settings| {
            !settings.is_path_private(relative) && !settings.is_path_excluded(relative)
        }), "不能共享私有或被排除的资料");
        let checked = resolve_components(&tree.abs_path(), project_path.path.as_unix_str())?;
        ensure!(SanitizedPath::new(&checked) == SanitizedPath::new(path) && checked.is_file(), "资料路径或文件已改变");
        let settings = agent_settings::AgentSettings::get_global(cx);
        let paths = [name.to_owned(), tree.full_path(&project_path.path).to_string_lossy().into_owned(),
            checked.to_string_lossy().into_owned()];
        ensure!(settings.profiles.iter().any(|(id, profile)| id.as_str() == agent_settings::builtin_profiles::WRITE && profile.is_tool_enabled("read_file"))
            && matches!(crate::decide_permission_for_paths("read_file", &paths, settings), crate::ToolPermissionDecision::Allow), "当前文件读取规则不允许共享这份资料");
        Ok(())
    }

    pub(super) fn permission_paths(&self, name: &str) -> [String; 2] {
        [name.to_owned(), format!("{}/{name}", self.root_name)]
    }

    pub(super) fn excluded(&self, name: &str) -> bool {
        let Ok(path) = RelPath::from_unix_str(name) else { return true };
        protected_path(name) || self.settings.iter().any(|(directory, settings)| {
            path.starts_with(directory) && (settings.is_path_private(path) || settings.is_path_excluded(path))
        })
    }

    pub(super) fn in_nested_root(&self, root: &Path, name: &str) -> bool {
        let absolute = root.join(name);
        let root = SanitizedPath::new(root);
        self.roots.iter().any(|other| {
            let other = SanitizedPath::new(other);
            other != root && other.starts_with(root) && SanitizedPath::new(&absolute).starts_with(other)
        })
    }

    pub(crate) fn allows_review_path(&self, root: &Path, name: &str, tool: &str,
        permissions: &agent_settings::ToolPermissions) -> bool {
        if (!name.is_empty() && self.check(name).is_err()) || self.in_nested_root(root, name) { return false; }
        let rules = permissions.tools.get(tool);
        if rules.is_none_or(|rules| rules.always_deny.is_empty() && rules.always_confirm.is_empty()
            && rules.always_allow.is_empty() && rules.invalid_patterns.is_empty())
        {
            return matches!(rules.and_then(|rules| rules.default).unwrap_or(permissions.default), settings::ToolPermissionMode::Allow);
        }
        let mut names = self.permission_paths(name).to_vec();
        names.push(root.join(name).to_string_lossy().into_owned());
        matches!(crate::tool_permissions::path_permission(tool, &names, permissions), crate::ToolPermissionDecision::Allow)
    }

    pub(super) fn checked_path(&self, root: &Path, name: &str) -> Result<PathBuf> {
        self.check(name)?;
        resolve_components(root, name)
    }

    pub(super) fn check(&self, name: &str) -> Result<()> {
        validate_relative(name)?;
        // WorktreeSettings already matches every ancestor, and protected_path checks every component.
        ensure!(!self.excluded(name), "协作不能访问私有、敏感或排除的路径：{name}");
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, Eq, PartialEq)]
pub(super) struct Version {
    pub hash: String,
    pub bytes: u64,
    pub executable: bool,
}

impl Version {
    pub(super) fn object_name(&self) -> String {
        if self.executable { format!("{}-x", self.hash) } else { self.hash.clone() }
    }
}

pub(super) fn version(path: &Path) -> Result<Option<Version>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => ensure!(valid_entry(path, &metadata), "不安全的文件类型：{}", path.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    read_version(path, None, false, &|| Ok(())).map(Some)
}

fn executable(metadata: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    { let _ = metadata; false }
}

pub(super) fn unchanged_member(
    layout: Option<&Layout>, index: usize, name: &str, path: &Path, original: &Version,
) -> Result<bool> {
    let Some(layout) = layout else { return Ok(false) };
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_file() || metadata.len() != original.bytes || executable(&metadata) != original.executable {
        return Ok(false);
    }
    Ok(original.bytes == 0 || layout.unchanged(index, name, original.bytes)?)
}

fn read_version(path: &Path, target: Option<&Path>, durable: bool, check: &dyn Fn() -> Result<()>) -> Result<Version> {
    let mut file = File::open(path)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file() && meta.len() <= MAX_FILE_BYTES, "文件过大或不是常规文件");
    let mut output = target.map(File::create_new).transpose()?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0u8; CHUNK_BYTES];
    let mut bytes = 0u64;
    loop {
        check()?;
        let count = file.read(&mut buffer)?;
        if count == 0 { break; }
        if bytes == 0 { check_header(&buffer[..count])?; }
        bytes += count as u64;
        ensure!(bytes <= meta.len(), "捕获期间文件增长");
        hash.update(&buffer[..count]);
        if let Some(output) = output.as_mut() { output.write_all(&buffer[..count])?; }
    }
    ensure!(bytes == meta.len(), "采集期间文件大小已改变");
    verify_read(&file, &meta)?;
    if let Some(output) = output {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            output.set_permissions(fs::Permissions::from_mode(meta.permissions().mode() & 0o777))?;
        }
        if durable { output.sync_all()?; }
    }
    Ok(Version { hash: format!("{:x}", hash.finalize()), bytes, executable: executable(&meta) })
}

fn check_header(chunk: &[u8]) -> Result<()> {
    let prefix = String::from_utf8_lossy(&chunk[..chunk.len().min(8192)]);
    ensure!(!prefix.starts_with("SQLite format 3") && !prefix.starts_with("version https://git-lfs.github.com/spec/v1"), "不支持活动数据库或未解析的 LFS 指针");
    ensure!(!prefix.contains("PRIVATE KEY-----") && !prefix.contains(":_authToken="), "检测到凭据，拒绝传输");
    Ok(())
}

fn verify_read(file: &File, before: &fs::Metadata) -> Result<()> {
    let after = file.metadata()?;
    ensure!(after.len() == before.len() && after.modified()? == before.modified()?
        && executable(&after) == executable(before), "采集期间文件发生变化");
    Ok(())
}

pub(super) fn compare_members(
    paths: &[(usize, PathBuf)], original: &Version, check: &dyn Fn() -> Result<()>,
    mut changed: impl FnMut(usize, Option<Version>),
) -> Result<()> {
    struct Peer {
        index: usize,
        file: File,
        metadata: fs::Metadata,
        chunk: Vec<u8>,
    }

    let mut by_size = BTreeMap::<u64, Vec<Peer>>::new();
    for (index, path) in paths {
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => { changed(*index, None); continue; }
            Err(error) => return Err(error.into()),
            Ok(metadata) => ensure!(valid_entry(path, &metadata) && metadata.is_file(), "成员文件类型已改变：{}", path.display()),
        }
        let file = File::open(path)?;
        let metadata = file.metadata()?;
        ensure!(metadata.is_file() && metadata.len() <= MAX_FILE_BYTES, "文件过大或不是常规文件");
        by_size.entry(metadata.len()).or_default().push(Peer {
            index: *index, file, metadata, chunk: Vec::new(),
        });
    }
    // Without a native sharing proof, at most four readers advance together. Only
    // identical prefixes share hash state; streams never rejoin after a mismatch.
    for (bytes, peers) in by_size {
        let mut groups = vec![(Sha256::new(), peers)];
        let mut remaining = bytes;
        while remaining > 0 {
            check()?;
            let count = remaining.min(CHUNK_BYTES as u64) as usize;
            let mut next = Vec::new();
            for (mut hash, mut group) in groups {
                for peer in &mut group {
                    peer.chunk.resize(count, 0);
                    peer.file.read_exact(&mut peer.chunk)?;
                }
                if let Some(first) = group.first()
                    && group.iter().skip(1).all(|peer| peer.chunk == first.chunk)
                {
                    if remaining == bytes { check_header(&first.chunk)?; }
                    hash.update(&first.chunk);
                    next.push((hash, group));
                    continue;
                }
                while let Some(first) = group.pop() {
                    if remaining == bytes { check_header(&first.chunk)?; }
                    let mut digest = hash.clone();
                    digest.update(&first.chunk);
                    let mut equal = group.extract_if(.., |other| other.chunk == first.chunk).collect::<Vec<_>>();
                    equal.push(first);
                    next.push((digest, equal));
                }
            }
            groups = next;
            remaining -= count as u64;
        }
        for (digest, group) in groups {
            let hash = format!("{:x}", digest.finalize());
            for peer in group {
                verify_read(&peer.file, &peer.metadata)?;
                let executable = executable(&peer.metadata);
                if hash != original.hash || bytes != original.bytes || executable != original.executable {
                    changed(peer.index, Some(Version { hash: hash.clone(), bytes, executable }));
                }
            }
        }
    }
    Ok(())
}

pub(super) fn copy_verified(from: &Path, to: &Path, expected: &Version) -> Result<()> {
    let actual = read_version(from, Some(to), true, &|| Ok(()))?;
    ensure!(actual == *expected, "文件复制期间发生变化");
    ensure!(version(to)?.as_ref() == Some(expected), "文件复制校验失败");
    Ok(())
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, Eq, PartialEq)]
pub(super) struct Baseline {
    pub files: BTreeMap<String, Version>,
    pub directories: BTreeSet<String>,
    pub excluded: BTreeSet<String>,
    #[serde(default)]
    pub nested_repositories: BTreeSet<String>,
    #[serde(default)]
    pub root_id: Option<Identity>,
    #[serde(default)]
    pub rules: BTreeMap<String, String>,
}

fn contains_path(roots: &BTreeSet<String>, name: &str) -> bool {
    roots.contains(name) || name.match_indices('/').any(|(end, _)| roots.contains(&name[..end]))
}

pub(super) fn check_nested_write(repositories: &BTreeSet<String>, name: &str) -> Result<()> {
    if repositories.is_empty() { return Ok(()); }
    let name = name.to_lowercase();
    let prefix = format!("{name}/");
    ensure!(!contains_path(repositories, &name) && !repositories.range(prefix.clone()..).next().is_some_and(|path| path.starts_with(&prefix)),
        "嵌套项目及其内容在协作中只读：{name}");
    Ok(())
}

fn matcher(directory: &Path, content: &str) -> Result<Gitignore> {
    let mut builder = GitignoreBuilder::new(directory);
    builder.case_insensitive(cfg!(windows))?;
    for line in content.lines() { builder.add_line(None, line)?; }
    Ok(builder.build()?)
}

fn ignored(rules: &[Arc<Gitignore>], path: &Path, directory: bool) -> bool {
    rules.iter().rev().map(|rule| rule.matched(path, directory)).find(|m| !m.is_none()).is_some_and(|m| m.is_ignore())
}

pub(super) fn dependency_directory(leaf: &str) -> bool {
    matches!(leaf.to_ascii_lowercase().as_str(), "node_modules" | ".venv" | "__pycache__")
}

fn cache_directory(leaf: &str) -> bool {
    dependency_directory(leaf) || leaf.eq_ignore_ascii_case("target")
}

impl Baseline {
    pub(super) fn excludes(&self, name: &str) -> bool {
        contains_path(&self.excluded, &name.to_lowercase())
    }

    pub(super) fn verify_root(&self, root: &Path) -> Result<()> {
        if let Some(expected) = self.root_id { ensure!(identity(root)? == expected, "项目根身份已改变"); }
        Ok(())
    }

    pub(super) fn includes(&self, name: &str, is_directory: bool) -> Result<bool> {
        if self.excludes(name) { return Ok(false); }
        if self.files.contains_key(name) || self.directories.contains(name) { return Ok(true); }
        let mut rules = Vec::new();
        let mut directory = PathBuf::new();
        for part in name.split('/') {
            let file = directory.join(".gitignore").to_string_lossy().replace('\\', "/");
            if let Some(content) = self.rules.get(&file) { rules.push(Arc::new(matcher(&directory, content)?)); }
            directory.push(part);
            let is_dir = is_directory || directory != Path::new(name);
            if (is_dir && cache_directory(part)) || ignored(&rules, &directory, is_dir) { return Ok(false); }
        }
        Ok(true)
    }

    pub(super) fn check_target(
        &self, root: &Path, name: &str, policy: &FilePolicy, artifact: bool, mut checked: Option<&mut BTreeSet<PathBuf>>,
    ) -> Result<PathBuf> {
        self.verify_root(root)?;
        let path = policy.checked_path(root, name)?;
        // An existing ignored directory can receive a new declared artifact, but its
        // original files were never captured and must not be replaced.
        ensure!(!self.excludes(name) || (artifact && !path.try_exists()?), "排除项不能被覆盖：{name}");
        check_nested_write(&self.nested_repositories, name)?;
        for directory in path.ancestors().skip(1).take_while(|directory| directory.starts_with(root)) {
            // A batch may reuse a checked parent and its ancestors. Writes never use this cache.
            if let Some(checked) = checked.as_deref_mut() && !checked.insert(directory.to_owned()) { break; }
            if directory != root && directory.try_exists()? {
                // Match the capture's ASCII case folding even on case-sensitive volumes.
                // Look up the names without following links or opening repository contents.
                for marker in [".git", ".giT", ".gIt", ".gIT", ".Git", ".GiT", ".GIt", ".GIT"] {
                    match fs::symlink_metadata(directory.join(marker)) {
                        Ok(_) => bail!("目标已变成嵌套项目：{name}"),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                        Err(error) => return Err(error.into()),
                    }
                }
            }
            let file = directory.join(".gitignore");
            let relative = file.strip_prefix(root)?.to_str().context("无效规则路径")?.replace('\\', "/");
            if policy.excluded(&relative) { continue; }
            let current = match fs::symlink_metadata(&file) {
                Ok(metadata) => {
                    ensure!(ordinary(&metadata) && metadata.is_file() && metadata.len() <= 1024 * 1024, "无效的排除规则文件：{relative}");
                    Some(fs::read_to_string(file)?)
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            };
            ensure!(current.as_ref() == self.rules.get(&relative), "目标的排除规则已改变：{name}");
        }
        Ok(path)
    }

    #[cfg(test)]
    pub async fn read(root: &Path, policy: &FilePolicy, deadline: Instant, control: &Control) -> Result<Self> {
        Self::capture(root, policy, None, &|| control.check(deadline))
    }

    fn capture(root: &Path, policy: &FilePolicy, destination: Option<&Path>, check: &dyn Fn() -> Result<()>) -> Result<Self> {
        let mut result = Self { root_id: Some(identity(root)?), ..Default::default() };
        let mut clone_supported = destination.map(identity).transpose()?.is_some_and(|target| {
            result.root_id.is_some_and(|source| source.volume == target.volume)
                && policy.selection.as_ref().is_none_or(|s| !matches!(s.backend, workspace_isolation::Backend::ProjFs | workspace_isolation::Backend::Overlay))
        });
        let mut total = 0u64;
        let mut stack = vec![(root.to_owned(), Vec::new())];
        let mut unique = BTreeSet::new();
        while let Some((directory, mut rules)) = stack.pop() {
            check()?;
            let relative = |path: &Path| -> Result<String> {
                Ok(path.strip_prefix(root)?.to_str().context("文件名无法编码")?.replace(std::path::MAIN_SEPARATOR, "/"))
            };
            let rule_name = relative(&directory.join(".gitignore"))?;
            if !policy.excluded(&rule_name) {
                let path = confined(root, &rule_name)?;
                if path.try_exists()? {
                    ensure!(fs::metadata(&path)?.len() <= 1024 * 1024, "排除规则过大");
                    let content = fs::read_to_string(&path)?;
                    rules.push(Arc::new(matcher(&directory, &content)?));
                    result.rules.insert(rule_name, content);
                }
            }
            for entry in fs::read_dir(&directory)? {
                check()?;
                let entry = entry?;
                let path = entry.path();
                let name = relative(&path)?;
                if entry.file_name().eq_ignore_ascii_case(std::ffi::OsStr::new(".git")) {
                    if directory != root { result.nested_repositories.insert(relative(&directory)?.to_lowercase()); }
                    continue;
                }
                let is_directory = entry.file_type()?.is_dir();
                if policy.excluded(&name)
                    || (is_directory && cache_directory(&entry.file_name().to_string_lossy()))
                    || ignored(&rules, &path, is_directory)
                {
                    result.excluded.insert(name.to_lowercase());
                    continue;
                }
                validate_relative(&name)?;
                ensure!(unique.insert(name.to_lowercase()), "大小写路径冲突：{name}");
                let metadata = fs::symlink_metadata(&path)?;
                ensure!(ordinary(&metadata), "不能捕获链接或特殊文件：{name}");
                total = total.saturating_add(metadata.len());
                ensure!(total < LIMIT, "项目逻辑大小必须小于 100 亿字节");
                let target = destination.map(|base| base.join(&name));
                if metadata.is_dir() {
                    if let Some(path) = target { fs::create_dir(path)?; }
                    result.directories.insert(name);
                    stack.push((path, rules.clone()));
                } else {
                    let file = if clone_supported && let Some(target) = &target {
                        match clone_file(&path, target) {
                            Ok(()) => read_version(target, None, false, check)?,
                            Err(error) if error.is::<Unavailable>() => {
                                clone_supported = false;
                                read_version(&path, Some(target), false, check)?
                            }
                            Err(error) => return Err(error),
                        }
                    } else { read_version(&path, target.as_deref(), false, check)? };
                    result.files.insert(name, file);
                }
            }
        }
        result.verify_root(root)?;
        Ok(result)
    }
}

impl Run {
    pub fn analysis_worktree_path(&self) -> PathBuf {
        if locations::is_input_root(&self.root) {
            self.directory.join("scratch")
        } else {
            self.root.clone()
        }
    }

    pub fn member_path(&self, index: usize) -> PathBuf {
        self.snapshot().isolation.as_ref().map(|layout| layout.member(index))
            .unwrap_or_else(|| self.directory.join(format!("worker-{index}")))
    }

    pub(super) fn base_path(&self) -> PathBuf {
        self.snapshot().isolation.as_ref().map(Layout::base).unwrap_or_else(|| self.directory.join("base"))
    }

    pub(super) fn verified_baseline(&self) -> Result<Arc<Baseline>> {
        let active = self.private_workspace.lock();
        let active = active.as_ref().context("隔离视图已关闭")?;
        active.isolation.verify()?;
        Ok(active.baseline.clone())
    }

    fn record_layout(&self, layout: &Layout) -> Result<()> {
        self.change(|state| {
            ensure!(state.phase == Phase::Preparing, "准备已中断");
            state.isolation = Some(layout.clone());
            Ok(())
        })
    }

    pub async fn prepare(&self) -> Result<()> {
        let deadline = *self.deadline.lock();
        let check = || self.control.check(deadline);
        if self.mode() == CollaborationMode::Investigate {
            check()?;
            if locations::is_input_root(&self.root) {
                locations::ensure_private(&self.analysis_worktree_path())?;
            }
            self.change(|state| {
                ensure!(state.phase == Phase::Preparing && state.isolation.is_none(), "分析准备状态已改变");
                state.phase = Phase::Running;
                state.detail = "成员共享工作目录，工具修改直接生效。协作结束时仅保存分析报告，不自动合并代码。".into();
                Ok(())
            })?;
            *self.deadline.lock() = Instant::now() + Duration::from_secs(1800);
            return Ok(());
        }
        let count = self.snapshot().members.len();
        self.check_delivery_target(&self.root).await?;
        let mut errors = Vec::new();
        let mut candidates = locations::locations(&self.root, &self.files.roots)?;
        if let Some(selected) = &self.files.selection {
            ensure!(identity(&self.root)? == selected.root_id && identity(&selected.parent)? == selected.parent_id,
                "项目或隔离目录已被替换");
            let start = candidates.iter().position(|(path, kind)| *path == selected.parent && *kind == selected.backend)
                .context("可用隔离卷已变化，请重新检测")?;
            candidates.drain(..start);
        }
        for (parent, backend) in candidates {
            for attempt in 0..3 {
                check()?;
                let layout = Layout::plan(&parent, backend)?;
                self.record_layout(&layout)?;
                let mut workspace = PrivateWorkspace::new(layout);
                let result = (|| -> Result<Option<Baseline>> {
                    workspace.create()?;
                    self.record_layout(workspace.layout())?;
                    let destination = workspace.layout().base();
                    let base = Baseline::capture(&self.root, &self.files, Some(&destination), &check)?;
                    if base != Baseline::capture(&self.root, &self.files, None, &check)? { return Ok(None); }
                    let bytes = base.files.values().map(|file| file.bytes).sum::<u64>();
                    ensure!(fs2::available_space(&parent)? > bytes / 10 && fs2::available_space(&self.directory)? > bytes / 10,
                        "协作写入增量或恢复区可用空间不足");
                    for index in 0..count {
                        workspace.start(index, &check)?;
                        self.record_layout(workspace.layout())?;
                    }
                    workspace.verify()?;
                    check()?;
                    Ok(Some(base))
                })();
                let base = match result {
                    Ok(Some(base)) => base,
                    failure => {
                        let created = workspace.has_base();
                        workspace.destroy(&|| Ok(()))?;
                        match failure {
                            Ok(_) if attempt < 2 => continue,
                            Ok(_) => bail!("项目持续变化，无法取得稳定基线"),
                            Err(error) if error.is::<Unavailable>() || (!created && locations::unavailable(&error)) => {
                                errors.push(format!("{backend:?}: {error:#}"));
                                break;
                            }
                            Err(error) => return Err(error),
                        }
                    }
                };
                let manifest = serde_json::to_vec(&base)?;
                let publish = (|| {
                    let mut file = File::create_new(self.directory.join("baseline.json"))?;
                    file.write_all(&manifest)?;
                    file.sync_all()?;
                    check()?;
                    self.change(|state| {
                        ensure!(state.phase == Phase::Preparing, "协作准备已中断");
                        state.baseline_digest = Some(digest(&manifest));
                        state.nested_repositories = base.nested_repositories.clone();
                        state.phase = Phase::Running;
                        state.detail = format!("基线：固定磁盘快照，隔离后端：{backend:?}");
                        Ok(())
                    })
                })();
                if let Err(error) = publish {
                    workspace.destroy(&|| Ok(()))?;
                    return Err(error);
                }
                *self.private_workspace.lock() = Some(ActiveWorkspace {
                    isolation: workspace,
                    baseline: Arc::new(base),
                });
                *self.deadline.lock() = Instant::now() + Duration::from_secs(1800);
                return Ok(());
            }
        }
        bail!("没有可用的文件系统隔离后端：{}", errors.join("；"))
    }
}
