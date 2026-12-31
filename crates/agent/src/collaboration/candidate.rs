use super::*;
use super::workspace::{Baseline, Version, confined, copy_verified, version};
use serde_json::json;
use std::{collections::BTreeSet, io::Read};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Change {
    pub name: String,
    pub before: Option<Version>,
    pub after: Option<Version>,
    pub artifact: bool,
    pub merged: bool,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Manifest {
    pub run: String,
    pub revision: u64,
    pub generation: u64,
    pub baseline: String,
    pub index: usize,
    pub declaration: Value,
    pub changes: Vec<Change>,
    // Keep the legacy field, including null, in the serialized manifest for recovery digest checks.
    pub commit: Option<String>,
    pub checks: Vec<Value>,
    // Older recovery records include this field in the hashed manifest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segments: Option<usize>,
    pub delivery: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub environment_directories_omitted: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undelivered_outputs: Option<bool>,
}

pub(super) struct MemberContents {
    pub names: BTreeSet<String>,
    environments: BTreeSet<String>,
    ignored: Vec<String>,
}

pub(super) fn in_environment(name: &str, directories: &BTreeSet<String>) -> bool {
    directories.contains(name) || name.match_indices('/').any(|(end, _)| directories.contains(&name[..end]))
}

pub(super) fn python_environment(root: &Path, directory: &str, base: &Baseline, policy: &FilePolicy) -> Result<bool> {
    let config = format!("{directory}/pyvenv.cfg");
    if policy.excluded(&config) || base.excludes(&config) { return Ok(false); }
    let path = confined(root, &config)?;
    if !path.try_exists()? || !path.is_file() || !base.includes(&config, false)? { return Ok(false); }
    let mut bytes = Vec::new();
    File::open(path)?.take(65537).read_to_end(&mut bytes)?;
    let Ok(text) = std::str::from_utf8(&bytes) else { return Ok(false) };
    if bytes.len() > 65536 { return Ok(false); }
    let fields = text.lines().filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim(), value.trim())).collect::<BTreeMap<_, _>>();
    let valid = fields.get("home").is_some_and(|home| Path::new(home).is_absolute())
        && matches!(fields.get("include-system-site-packages").copied(), Some("true" | "false"))
        && fields.get("version").is_some_and(|version| version.contains('.') && version.split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())));
    if !valid { return Ok(false); }
    let interpreter = |name: &str| -> Result<bool> {
        Ok(!policy.excluded(name) && base.includes(name, false)? && confined(root, name)?.is_file())
    };
    if interpreter(&format!("{directory}/Scripts/python.exe"))? { return Ok(true); }
    let bin = format!("{directory}/bin");
    if policy.excluded(&bin) || !base.includes(&bin, true)? { return Ok(false); }
    let path = confined(root, &bin)?;
    if !path.is_dir() { return Ok(false); }
    for entry in fs::read_dir(path)? {
        let leaf = entry?.file_name();
        if let Some(name) = leaf.to_str()
            && name.strip_prefix("python").is_some_and(|suffix| suffix.chars().all(|c| c.is_ascii_digit() || c == '.'))
            && interpreter(&format!("{bin}/{name}"))?
        { return Ok(true); }
    }
    Ok(false)
}

impl Run {
    pub(super) fn enumerate_member(
        &self, root: &Path, directory: &Path, base: &Baseline, require_complete: bool, check: &dyn Fn() -> Result<()>,
    ) -> Result<MemberContents> {
        let mut stack = vec![directory.to_owned()];
        let mut names = BTreeSet::new();
        let mut environments = BTreeSet::new();
        let mut ignored = Vec::new();
        while let Some(directory) = stack.pop() {
            for entry in fs::read_dir(directory)? {
                check()?;
                let entry = entry?;
                let path = entry.path();
                let name = path.strip_prefix(root)?.to_str().context("成员路径无法编码")?.replace(std::path::MAIN_SEPARATOR, "/");
                let leaf = entry.file_name().to_string_lossy().to_ascii_lowercase();
                let is_directory = entry.file_type()?.is_dir();
                if is_directory && matches!(leaf.as_str(), "node_modules" | ".venv") {
                    environments.insert(name);
                    continue;
                }
                if leaf == ".git" || self.files.excluded(&name) {
                    ensure!(!require_complete, "成员工作区含不参与归档的路径，需手动确认回收");
                    continue;
                }
                if !base.includes(&name, is_directory)? {
                    ensure!(!require_complete, "成员工作区含不参与归档的路径，需手动确认回收");
                    ignored.push(name);
                    continue;
                }
                if !is_directory && leaf == "pyvenv.cfg" && let Some((parent, _)) = name.rsplit_once('/')
                    && python_environment(root, parent, base, &self.files)?
                {
                    environments.insert(parent.to_owned());
                }
                let path = confined(root, &name)?;
                if is_directory { stack.push(path); } else { names.insert(name); }
            }
        }
        ensure!(!require_complete || environments.is_empty(), "成员工作区含未归档的依赖环境，需手动确认回收");
        names.retain(|name| !in_environment(name, &environments));
        Ok(MemberContents { names, environments, ignored })
    }

    fn has_undelivered_outputs(
        &self, root: &Path, mut ignored: Vec<String>, artifacts: &BTreeSet<String>, deadline: Instant,
    ) -> Result<bool> {
        // Ignored paths were never copied into the baseline. Inspect names only, without
        // publishing private contents or treating disposable caches as user output.
        while let Some(name) = ignored.pop() {
            self.control.check(deadline)?;
            if artifacts.contains(&name) || self.files.excluded(&name) { continue; }
            let leaf = name.rsplit('/').next().unwrap_or_default();
            if workspace::dependency_directory(leaf) || leaf.eq_ignore_ascii_case(".git")
                || matches!(leaf, ".pytest_cache" | ".mypy_cache" | ".ruff_cache" | ".cache" | ".vite" | ".turbo" | ".DS_Store")
                || name == ".next/cache" { continue; }
            let path = confined(root, &name)?;
            if !fs::symlink_metadata(&path)?.is_dir() {
                if !name.ends_with(".log") { return Ok(true); }
                continue;
            }
            for entry in fs::read_dir(path)? {
                self.control.check(deadline)?;
                let leaf = entry?.file_name();
                let Some(leaf) = leaf.to_str() else { return Ok(true) };
                ignored.push(format!("{name}/{leaf}"));
            }
        }
        Ok(false)
    }
}

fn artifact_files(root: &Path, declaration: &Value, policy: &FilePolicy, environments: &BTreeSet<String>) -> Result<BTreeSet<String>> {
    let mut files = BTreeSet::new();
    let Some(artifacts) = declaration.get("artifacts") else { return Ok(files) };
    let mut stack = serde_json::from_value::<Vec<String>>(artifacts.clone())?;
    let mut seen = BTreeSet::new();
    while let Some(name) = stack.pop() {
        ensure!(seen.len() < 16384 && seen.insert(name.to_lowercase()), "产物路径重复或超限");
        policy.check(&name)?;
        let path = confined(root, &name)?;
        let meta = fs::symlink_metadata(&path).with_context(|| format!("声明产物不存在：{name}"))?;
        let directories = if meta.is_dir() { name.as_str() } else { name.rsplit_once('/').map_or("", |(parent, _)| parent) };
        ensure!(!in_environment(&name, environments) && !directories.split('/').any(workspace::dependency_directory), "产物包含依赖环境");
        if meta.is_dir() {
            let mut empty = true;
            for entry in fs::read_dir(path)? {
                empty = false;
                stack.push(format!("{name}/{}", entry?.file_name().to_str().context("无效的产物路径")?));
            }
            ensure!(!empty, "无法将空目录作为文件产物：{name}");
        } else { files.insert(name); }
    }
    Ok(files)
}

impl Run {
    pub(super) fn frozen_path(&self, generation: u64) -> PathBuf { self.directory.join(format!("candidate-{generation}")) }

    pub(super) fn baseline(&self) -> Result<Baseline> {
        let bytes = fs::read(confined(&self.directory, "baseline.json")?)?;
        if let Some(expected) = &self.snapshot().baseline_digest { ensure!(digest(&bytes) == *expected, "基线清单被替换"); }
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub async fn freeze(&self) -> Result<()> {
        let _transfer = self.transfers.lock().await;
        let snapshot = self.snapshot();
        let deadline = *self.deadline.lock();
        self.control.check(deadline)?;
        ensure!(snapshot.phase == Phase::Freezing && snapshot.services.is_empty(), "仍有活跃操作");
        let request = snapshot.candidate.as_ref().context("缺少收尾声明")?;
        let index = usize::try_from(request["index"].as_u64().context("缺少集成人")?)?;
        let declaration = &request["declaration"];
        if snapshot.mode == CollaborationMode::Investigate {
            ensure!(snapshot.isolation.is_none() && snapshot.members.iter().all(|member| !member.active)
                && snapshot.locks.is_empty() && request["generation"] == snapshot.generation
                && request["revision"] == snapshot.revision && declaration["expected_revision"] == snapshot.revision
                && declaration["outcome"] == "complete", "分析报告未就绪或已过期");
            let member = snapshot.members.get(index).context("缺少汇总成员")?;
            ensure!(member.acknowledged == snapshot.revision && member.outcome.as_ref() == Some(declaration), "汇总声明已改变");
            let mut selected = BTreeMap::new();
            for name in declaration["artifacts"].as_array().into_iter().flatten() {
                let name = name.as_str().context("无效的报告笔记名")?;
                let note = member.notes.get(name).context("报告笔记不存在")?;
                ensure!(selected.insert(name, note).is_none(), "报告笔记重复");
            }
            return self.change(|state| {
                ensure!(state.phase == Phase::Freezing && state.generation == snapshot.generation && !self.control.stopped(), "分析已中断");
                state.candidate.as_mut().context("缺少报告候选")?["notes"] = json!(selected);
                state.phase = Phase::Delivering;
                state.detail = "正在保存本轮报告".into();
                Ok(())
            });
        }
        let source = self.member_path(index);
        let base = self.baseline()?;
        base.verify_root(&self.root)?;
        self.verified_baseline()?;
        let inputs = self.verify_checks(&snapshot, index, declaration, &source)?;
        let MemberContents { mut names, environments, ignored } = self.enumerate_member(&source, &source, &base, false, &|| self.control.check(deadline))?;
        let artifacts = artifact_files(&source, declaration, &self.files, &environments)?;
        let undelivered_outputs = self.has_undelivered_outputs(&source, ignored, &artifacts, deadline)?;
        names.extend(base.files.keys().cloned());
        names.extend(artifacts.iter().cloned());
        let environment_directories_omitted = environments.into_iter().filter(|directory| {
            let prefix = format!("{directory}/");
            !names.range(prefix.clone()..).next().is_some_and(|path| path.starts_with(&prefix))
        }).collect();
        let folder = self.frozen_path(snapshot.generation);
        fs::create_dir(&folder)?;
        for side in ["before", "after"] { fs::create_dir(folder.join(side))?; }
        let mut changes = Vec::new();
        let mut checked_directories = BTreeSet::new();
        let mut unique = BTreeSet::new();
        for name in names {
            self.control.check(deadline)?;
            ensure!(unique.insert(name.to_lowercase()), "大小写路径冲突：{name}");
            self.files.check(&name)?;
            let original = base.files.get(&name);
            let path = confined(&source, &name)?;
            if let Some(original) = original
                && workspace::unchanged_member(snapshot.isolation.as_ref(), index, &name, &path, original)?
            { continue; }
            let desired = version(&path)?;
            if original == desired.as_ref() { continue; }
            let artifact = artifacts.contains(&name) && original.is_none();
            let target = base.check_target(&self.root, &name, &self.files, artifact, Some(&mut checked_directories))?;
            self.check_delivery_target(&target).await?;
            let before = version(&target)?;
            if before == desired { continue; }
            if original.is_none() && !artifact { ensure!(base.includes(&name, false)?, "新增文件命中忽略规则：{name}"); }
            if let Some(expected) = &before {
                let copy = confined(&folder.join("before"), &name)?;
                fs::create_dir_all(copy.parent().context("无效目标目录")?)?;
                copy_verified(&target, &copy, expected)?;
            }
            let merged = original != before.as_ref();
            let after = if merged {
                ensure!(!artifact, "目标冲突：{name}");
                Some(self.merge_text(&folder, &name, &path, original, before.as_ref(), desired.as_ref()).await?)
            } else {
                if let Some(expected) = &desired {
                    let copy = confined(&folder.join("after"), &name)?;
                    fs::create_dir_all(copy.parent().context("无效候选目录")?)?;
                    copy_verified(&path, &copy, expected)?;
                }
                desired
            };
            if let Some(expected) = inputs.get(&name) { ensure!(expected == &after, "合并改变了检查输入，请重新检查：{name}"); }
            changes.push(Change { name, before, after, artifact, merged });
        }
        // Changes must be authorized against the original rules, including when the
        // candidate edits rules in several ancestor directories.
        changes.sort_by_key(|change| if Path::new(&change.name).ends_with(".gitignore") {
            usize::MAX - change.name.matches('/').count()
        } else { 0 });
        let checks = snapshot.checks.iter().filter(|row| {
            declaration["shared_checks"].as_array().is_some_and(|ids| ids.contains(&row["id"]))
        }).cloned().collect();
        self.verified_baseline()?;
        let manifest = Manifest {
            run: snapshot.id.clone(), revision: snapshot.revision, generation: snapshot.generation, index,
            baseline: snapshot.baseline_digest.clone().context("缺少基线摘要")?, declaration: declaration.clone(), changes, checks, commit: None,
            segments: None, delivery: "仅回写差异".into(), environment_directories_omitted,
            undelivered_outputs: Some(undelivered_outputs),
        };
        let hash = digest(&serde_json::to_vec(&manifest)?);
        let mut file = File::create_new(folder.join("manifest.json"))?;
        serde_json::to_writer(&mut file, &manifest)?;
        file.sync_all()?;
        self.change(|state| {
            ensure!(state.generation == snapshot.generation && state.phase == Phase::Freezing && !self.control.stopped(), "候选已过期");
            state.candidate = Some(json!({"manifest":manifest,"digest":hash}));
            for member in &mut state.members { member.active = false; }
            state.phase = Phase::Delivering;
            state.detail = format!("已冻结 {} 项文件变化，正在核对交付条件", manifest.changes.len());
            Ok(())
        })
    }
}
