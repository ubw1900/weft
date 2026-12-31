use super::*;
use super::{candidate::Manifest, workspace::{Version, confined, copy_verified, version}};
use serde_json::json;

#[derive(Serialize, Deserialize)]
struct MemberDifference {
    worker: usize,
    path: String,
    before: Option<Version>,
    after: Option<Version>,
}

#[derive(Clone)]
pub struct HistoryEntry {
    pub id: String,
    pub phase: Phase,
    pub started: i64,
}

fn write_json(path: &Path, value: &Value) -> Result<()> {
    let mut file = File::create_new(path)?;
    serde_json::to_writer_pretty(&mut file, value)?;
    file.sync_all()?;
    Ok(())
}

fn legacy_database(directory: &Path) -> Result<Connection> {
    let path = confined(directory, "runs.db")?;
    Connection::open_readonly(path.to_str().context("无效的旧版记录路径")?)
}

pub(super) fn legacy_entries(root: &Path, current: &Path, database: &Connection, active_only: bool) -> Result<Vec<(PathBuf, HistoryEntry)>> {
    if locations::is_input_root(root) { return Ok(Vec::new()); }
    let parent = current.parent().context("缺少恢复区父目录")?;
    let root = root.to_str().context("项目路径无法编码")?;
    // The old directory key cannot be derived from a project path without opening Git metadata.
    // Cache successful classifications only; a temporarily unreadable database can be retried.
    database.exec("CREATE TABLE IF NOT EXISTS legacy_sources (name TEXT PRIMARY KEY, related INTEGER NOT NULL)")?()?;
    let mut sources: BTreeMap<_, _> = database.select::<(String, i64)>("SELECT name, related FROM legacy_sources")?()?.into_iter().collect();
    let mut discovered = Vec::new();
    for entry in fs::read_dir(parent)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => { log::warn!("无法识别协作历史目录项：{error}"); continue; }
        };
        let key = entry.file_name();
        let Some(key) = key.to_str() else { continue };
        if entry.path() == current || key.len() != 64 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) || sources.contains_key(key) { continue; }
        let inspect = || -> Result<bool> {
            if !entry.file_type()?.is_dir() { return Ok(false); }
            let other = legacy_database(&confined(parent, key)?)?;
            let matches = other.select_bound::<String, i64>(
                "SELECT 1 FROM runs WHERE json_valid(CAST(data AS TEXT))
                 AND json_extract(CAST(data AS TEXT), '$.root') = ?1
                 AND coalesce(json_extract(CAST(data AS TEXT), '$.layout_version'), 0) = 0 LIMIT 1"
            )?(root.to_owned())?;
            Ok(!matches.is_empty())
        };
        match inspect() {
            Ok(related) => discovered.push((key.to_owned(), i64::from(related))),
            Err(error) => log::warn!("无法识别旧协作库 {key}，未关联到当前项目：{error:#}"),
        }
    }
    if !discovered.is_empty() {
        database.with_savepoint("discover_legacy_sources", || {
            let mut remember = database.exec_bound::<(String, i64)>("INSERT INTO legacy_sources (name, related) VALUES (?1, ?2)")?;
            for (key, related) in discovered {
                remember((key.clone(), related))?;
                sources.insert(key, related);
            }
            Ok(())
        })?;
    }
    let mut entries = Vec::new();
    for (key, related) in sources {
        if related == 0 { continue; }
        // An unreadable *known* source must not bypass the old active-run lock.
        let directory = confined(parent, &key)?;
        let other = legacy_database(&directory).with_context(|| format!("无法读取本项目的旧协作库 {key}"))?;
        let records = other.select_bound::<(String, i64), (String, String, i64)>(
            "SELECT id, json_extract(CAST(data AS TEXT), '$.phase'), json_extract(CAST(data AS TEXT), '$.started')
             FROM runs WHERE (?2 = 0 OR active = 1) AND json_extract(CAST(data AS TEXT), '$.root') = ?1
             AND coalesce(json_extract(CAST(data AS TEXT), '$.layout_version'), 0) = 0"
        )?((root.to_owned(), i64::from(active_only)))?;
        for (id, phase, started) in records {
            let phase = serde_json::from_value(Value::String(phase))?;
            entries.push((directory.clone(), HistoryEntry { id, phase, started }));
        }
    }
    Ok(entries)
}

pub(super) fn load(database: &Connection, root: &Path, id: &str) -> Result<Snapshot> {
    ensure!(Uuid::parse_str(id)?.to_string() == id, "无效的运行标识");
    let bytes = database.select_bound::<String, Vec<u8>>("SELECT data FROM runs WHERE id=?1")?(id.to_owned())?.pop().context("找不到所选运行")?;
    let mut snapshot: Snapshot = serde_json::from_slice(&bytes)?;
    ensure!(snapshot.id == id && snapshot.root == root, "原项目与恢复记录不符");
    if snapshot.mode == CollaborationMode::Deliver {
        ensure!(!locations::is_input_root(root), "纯输入记录不能交付文件");
        snapshot.target_root = Some(root.to_owned());
    } else {
        ensure!(snapshot.target_root.as_deref() == (!locations::is_input_root(root)).then_some(root)
            && snapshot.isolation.is_none() && !snapshot.has_delivery_intent(), "分析记录的工作区或写入状态无效");
    }
    if let Some(layout) = &mut snapshot.isolation {
        let data = locations::data_root(root)?;
        let name = format!(".weft-isolation-{}", layout.id);
        if layout.root == data.join("collaboration").join(&name) {
            let parent = paths::collaboration_dir(&data);
            ensure!(workspace_isolation::identity(&parent)? == layout.parent, "迁移后的协作目录归属无法确认");
            layout.root = parent.join(name);
        }
    }
    Ok(snapshot)
}

impl Snapshot {
    pub fn preparation_only(&self) -> bool {
        let preparing = self.phase == Phase::Preparing && self.journal.is_empty();
        let interrupted = self.journal.first().is_some_and(|event| event["interrupted"] == "Preparing");
        (preparing || interrupted)
            && self.members.iter().all(|member| member.turn == 0 && !member.active)
            && self.tasks.is_empty() && self.services.is_empty() && self.checks.is_empty()
            && self.publications.is_empty() && self.candidate.is_none() && !self.has_delivery_intent()
    }

    fn archive_digest(&self) -> Option<&str> {
        self.delivery.as_ref().and_then(|delivery| delivery.archive_digest.as_deref())
            .or(self.stopped_archive_digest.as_deref())
    }

    pub fn can_reclaim_workspace(&self) -> bool {
        self.layout_version == 1 && self.isolation.is_some()
            && matches!(self.phase, Phase::Cancelled | Phase::Completed)
            && self.services.is_empty() && self.members.iter().all(|member| !member.active)
            && !self.delivery.as_ref().is_some_and(|delivery| delivery.cleanup_complete)
    }

    fn has_delivery_intent(&self) -> bool {
        self.journal.iter().any(|event| !event["delivery_intent"].is_null())
    }
}

pub(super) fn close_abandoned_preparation(database: &Connection, directory: &Path, state: &mut Snapshot) -> Result<bool> {
    // Older versions recorded a second interruption each time a recovery was opened.
    let legacy = state.phase == Phase::Recovery
        && state.journal.iter().all(|event| event["reason"].is_null())
        && state.journal.iter().skip(1).all(|event| event["interrupted"] == "Recovery");
    if !state.preparation_only() || !(legacy || state.phase == Phase::Preparing) {
        return Ok(false);
    }
    if let Some(layout) = &state.isolation { layout.detach_abandoned()?; }
    let path = confined(directory, &state.id)?;
    if !path.try_exists()? { fs::create_dir(&path)?; }
    ensure!(path.is_dir() && path.canonicalize()?.parent() == Some(directory.canonicalize()?.as_path()), "运行目录归属无法确认");
    if !legacy {
        state.journal.push(json!({"interrupted":state.phase,"generation":state.generation}));
    }
    state.phase = Phase::Cancelled;
    state.sequence += 1;
    let reason = if state.journal.len() == 1 { state.detail.as_str() } else { "" };
    state.detail = format!("准备期间中断，成员尚未执行，已结束协作。{reason}");
    for member in &mut state.members { member.status = "未执行".into(); }
    save(database, state)?;
    Ok(true)
}

impl Run {
    pub fn history(root: PathBuf) -> Result<Vec<HistoryEntry>> {
        let root = locations::resolved_root(&root)?;
        let (directory, _lease, database) = storage(&root)?;
        let ids = database.select::<String>("SELECT id FROM runs ORDER BY rowid DESC")?()?;
        let mut query = database.select_bound::<String, Vec<u8>>("SELECT data FROM runs WHERE id=?1")?;
        let mut history = Vec::new();
        for id in ids {
            let bytes = query(id.clone())?.pop().context("协作记录丢失")?;
            let snapshot: Snapshot = serde_json::from_slice(&bytes)?;
            if snapshot.root == root && snapshot.id == id {
                history.push(HistoryEntry { id, phase: snapshot.phase, started: snapshot.started });
            }
        }
        history.extend(legacy_entries(&root, &directory, &database, false)?.into_iter().map(|(_, entry)| entry));
        history.sort_by_key(|entry| std::cmp::Reverse(entry.started));
        Ok(history)
    }

    pub fn recover(root: PathBuf, id: String, files: FilePolicy) -> Result<Arc<Self>> {
        let root = locations::resolved_root(&root)?;
        let current = storage(&root)?;
        let local = current.2.select_bound::<String, String>("SELECT id FROM runs WHERE id=?1")?(id.clone())?;
        let (directory, lease, database) = if local.is_empty() {
            let (directory, _) = legacy_entries(&root, &current.0, &current.2, false)?.into_iter()
                .find(|(_, entry)| entry.id == id).context("找不到所选运行")?;
            open_storage(directory)?
        } else { current };
        let mut snapshot = load(&database, &root, &id)?;
        let mut files = files;
        files.mode = snapshot.mode;
        close_abandoned_preparation(&database, &directory, &mut snapshot)?;
        let path = confined(&directory, &id)?;
        ensure!(path.is_dir() && path.canonicalize()?.parent() == Some(directory.canonicalize()?.as_path()), "运行目录归属无法确认");
        let phase = snapshot.phase;
        if let Some(layout) = &snapshot.isolation
            && snapshot.archive_digest().is_none()
        {
            layout.detach_abandoned()?;
        }
        let run = Self::attach(path, files, Control::default(), lease, database, snapshot, Instant::now() + Duration::from_secs(60), Vec::new());
        match phase {
            Phase::Completed | Phase::Cancelled => { run.lease.lock().take(); }
            Phase::Cleaning if run.snapshot().delivery.is_some() => run.change(|state| {
                state.phase = Phase::Completed;
                state.detail = "已结束文件回写，清理中断。保留剩余副本和差异记录，未重新交付或继续删除。".into();
                Ok(())
            })?,
            Phase::Recovery => run.control.stop(),
            _ => run.interrupt(format!("协作在 {phase:?} 阶段中断。未重放命令或写入，请核对磁盘状态。"))?,
        }
        Ok(run)
    }

    pub(super) fn stop_workspace(&self) -> Result<()> {
        let mut workspace = self.private_workspace.lock().take();
        if let Some(workspace) = workspace.as_mut() { workspace.isolation.stop()?; }
        Ok(())
    }

    pub async fn close_after_stop(&self, reason: &str) -> Result<()> {
        let _transfer = self.transfers.lock().await;
        let state = self.snapshot();
        ensure!(self.control.stopped() && state.services.is_empty(), "协作尚未停止");
        ensure!(matches!(state.phase, Phase::Preparing | Phase::Running | Phase::Waiting | Phase::Freezing)
            && !state.has_delivery_intent(), "交付或停止状态需要核对");
        let detail = if state.mode == CollaborationMode::Investigate {
            format!("{reason}。分析记录已保留，停止协作不会撤销工具已做的修改。")
        } else if state.phase == Phase::Preparing {
            ensure!(state.preparation_only(), "准备记录中已有成员活动，保留工作树");
            if let Some(layout) = &state.isolation && !layout.root.try_exists()? {
                self.change(|current| { current.isolation = None; Ok(()) })?;
            }
            format!("准备未完成，成员尚未执行。{reason}")
        } else {
            match self.archive_stopped_workspace(&state) {
                Ok(()) => format!("{reason}。成员差异已归档，临时工作区已回收。"),
                Err(error) => format!("{reason}。临时工作区未完全回收：{error:#}"),
            }
        };
        self.stop_workspace()?;
        self.record_interruption(detail, Phase::Cancelled)
    }

    fn archive_stopped_workspace(&self, state: &Snapshot) -> Result<()> {
        let workspace = self.private_workspace.lock().take().context("缺少本次运行的工作区句柄")?.isolation;
        let hash = self.archive_members(state, &workspace, None, true)?;
        // A crash during deletion must leave a usable export, not a pointer to a partial tree.
        self.change(|current| {
            // Run::change has already reserved the next sequence for this archive write.
            ensure!(current.phase == state.phase && current.sequence.checked_sub(1) == Some(state.sequence), "协作状态已改变");
            current.stopped_archive_digest = Some(hash);
            Ok(())
        })?;
        workspace.destroy(&|| Ok(()))?;
        self.change(|current| { current.isolation = None; Ok(()) })
    }

    pub async fn reconcile(&self) -> Result<String> {
        let _transfer = self.transfers.lock().await;
        let state = self.snapshot();
        ensure!(state.phase == Phase::Recovery && state.mode == CollaborationMode::Deliver, "只有中断的隔离协作记录可以核对磁盘");
        ensure!(self.root.canonicalize()? == self.root, "项目根目录已改变");
        let base = self.baseline()?;
        base.verify_root(&self.root)?;
        let mut detail = String::new();
        if let Some(candidate) = &state.candidate && !candidate["manifest"].is_null() {
            let manifest: Manifest = serde_json::from_value(candidate["manifest"].clone())?;
            let baseline = fs::read(confined(&self.directory, "baseline.json")?)?;
            ensure!(manifest.run == state.id && candidate["digest"] == digest(&serde_json::to_vec(&manifest)?) && manifest.baseline == digest(&baseline), "收尾清单或基线损坏");
            let mut pending = 0usize;
            let mut applied = 0usize;
            let mut unknown = 0usize;
            let folder = self.frozen_path(manifest.generation);
            for change in &manifest.changes {
                self.files.check(&change.name)?;
                let actual = version(&confined(&self.root, &change.name)?)?;
                let frozen = version(&confined(&folder.join("after"), &change.name)?)?;
                if frozen != change.after { unknown += 1; }
                else if actual == change.after { applied += 1; }
                else if actual == change.before { pending += 1; }
                else { unknown += 1; }
            }
            detail.push_str(&format!("与候选一致 {applied}，仍为原版 {pending}，不明 {unknown}。"));
        }
        detail.push_str("仅核对，未写入或回滚。");
        self.change(|state| {
            state.detail = detail.clone();
            state.journal.push(json!({"reconciled":state.sequence}));
            Ok(detail)
        })
    }

    pub async fn preserve_and_close(&self) -> Result<()> {
        let _transfer = self.transfers.lock().await;
        self.stop_processes()?;
        self.stop_workspace()?;
        self.change(|state| {
            ensure!(state.phase == Phase::Recovery, "请先等待停止确认");
            if state.has_delivery_intent() {
                ensure!(state.journal.iter().any(|event| !event["reconciled"].is_null()), "存在交付意图，必须先核对磁盘");
            }
            state.phase = Phase::Cancelled;
            state.detail = if state.mode == CollaborationMode::Investigate { "已结束并保留分析记录。" } else { "已结束并保留工作树、原件和恢复记录。" }.into();
            Ok(())
        })
    }

    pub fn clearable_events(&self) -> usize {
        self.snapshot().journal.iter().filter(|event| !event["wait_repair"].is_null()).count()
    }

    pub fn clear_events(&self, expected: usize) -> Result<()> {
        self.change(|state| {
            ensure!(state.phase == Phase::Recovery, "只能维护已停止的运行");
            let count = state.journal.len();
            state.journal.retain(|event| event["wait_repair"].is_null());
            ensure!(count - state.journal.len() == expected, "日志已改变，请重新预览");
            Ok(())
        })
    }

    fn member_differences(&self, state: &Snapshot, archive: Option<&Manifest>, require_complete: bool) -> Result<Vec<MemberDifference>> {
        let base = self.baseline()?;
        let check = || {
            ensure!(archive.is_none() || !self.control.stopped(), "已请求停止清理");
            Ok(())
        };
        let mut records = Vec::new();
        let mut frozen = BTreeSet::new();
        if let Some(manifest) = archive {
            ensure!(Some(&manifest.baseline) == state.baseline_digest.as_ref(), "基线已改变，保留临时副本");
            // A merge result is not the integrator's original output. For unmerged files
            // the object writer below verifies the live contents against the frozen hash.
            for change in manifest.changes.iter().filter(|change| !change.merged && change.after.is_some()) {
                frozen.insert(change.name.as_str());
                records.push(MemberDifference {
                    worker: manifest.index + 1, path: change.name.clone(),
                    before: base.files.get(&change.name).cloned(), after: change.after.clone(),
                });
            }
        }
        let already_frozen = |index, name: &str| {
            archive.is_some_and(|manifest| manifest.index == index) && frozen.contains(name)
        };
        let mut members = Vec::new();
        for index in 0..state.members.len() {
            let source = self.member_path(index);
            if state.layout_version == 0 && archive.is_none() && !source.try_exists()? { continue; }
            let mut names = self.enumerate_member(&source, &source, &base, require_complete, &check)?.names;
            if let Some(manifest) = state.candidate.as_ref().and_then(|candidate| candidate.get("manifest"))
                && manifest["index"].as_u64() == Some(index as u64)
                && let Some(changes) = manifest["changes"].as_array()
            {
                names.extend(changes.iter().filter_map(|change| change["name"].as_str().map(str::to_owned)));
            }
            for path in names {
                check()?;
                if base.files.contains_key(&path) || already_frozen(index, &path) || self.files.excluded(&path) { continue; }
                if let Some(after) = version(&confined(&source, &path)?)? {
                    records.push(MemberDifference { worker: index + 1, path, before: None, after: Some(after) });
                }
            }
            members.push((index, source));
        }
        let mut pending = Vec::with_capacity(members.len());
        for (name, original) in &base.files {
            check()?;
            if self.files.excluded(name) { continue; }
            pending.clear();
            for (index, source) in &members {
                if already_frozen(*index, name) { continue; }
                let path = confined(source, name)?;
                if !workspace::unchanged_member(state.isolation.as_ref(), *index, name, &path, original)? {
                    pending.push((*index, path));
                }
            }
            if !pending.is_empty() {
                workspace::compare_members(&pending, original, &check, |index, after| {
                    records.push(MemberDifference {
                        worker: index + 1, path: name.clone(), before: Some(original.clone()), after,
                    });
                })?;
            }
        }
        records.sort_by(|left, right| (left.worker, &left.path).cmp(&(right.worker, &right.path)));
        Ok(records)
    }

    pub(super) fn cleanup_delivered(&self, manifest: &Manifest) -> Result<()> {
        let state = self.snapshot();
        ensure!(state.phase == Phase::Cleaning && state.delivery.is_some() && state.services.is_empty()
            && state.members.iter().all(|member| !member.active) && !self.control.stopped(), "未确认协作已安全结束");
        self.stop_processes()?;
        let workspace = self.private_workspace.lock().take().context("没有本次运行的工作树句柄")?.isolation;
        let hash = self.archive_members(&state, &workspace, Some(manifest), false)?;
        self.change(|state| {
            ensure!(state.phase == Phase::Cleaning, "清理状态已改变");
            state.delivery.as_mut().context("缺少交付记录")?.archive_digest = Some(hash);
            Ok(())
        })?;
        ensure!(manifest.undelivered_outputs != Some(true), "成员 {} 有未列入交付的忽略项，已保留临时工作区，请核对产物后再手动回收", manifest.index + 1);
        workspace.destroy(&|| { ensure!(!self.control.stopped(), "已停止清理"); Ok(()) })
    }

    fn archive_members(
        &self, state: &Snapshot, workspace: &PrivateWorkspace, manifest: Option<&Manifest>, require_complete: bool,
    ) -> Result<String> {
        workspace.verify()?;
        let records = self.member_differences(state, manifest, require_complete)?;
        workspace.verify()?;
        let objects = confined(&self.directory, "objects")?;
        fs::create_dir_all(&objects)?;
        for record in &records {
            ensure!(manifest.is_none() || !self.control.stopped(), "已请求停止清理");
            for (source, expected, verify_source) in [
                (self.base_path(), &record.before, false),
                (self.member_path(record.worker - 1), &record.after, manifest.is_none_or(|item| record.worker == item.index + 1)),
            ] {
                let Some(expected) = expected else { continue };
                let object = confined(&objects, &expected.object_name())?;
                if object.try_exists()? {
                    ensure!(version(&object)?.as_ref() == Some(expected), "已保存的差异对象损坏：{}", record.path);
                    if verify_source {
                        ensure!(version(&confined(&source, &record.path)?)?.as_ref() == Some(expected), "冻结后成员文件已变化：{}", record.path);
                    }
                } else {
                    copy_verified(&confined(&source, &record.path)?, &object, expected)?;
                }
            }
        }
        let bytes = serde_json::to_vec(&records)?;
        let path = confined(&self.directory, "differences.json")?;
        if !path.try_exists()? {
            let staged = confined(&self.directory, &format!("differences-{}.tmp", Uuid::new_v4()))?;
            let mut file = File::create_new(&staged)?;
            std::io::Write::write_all(&mut file, &bytes)?;
            file.sync_all()?;
            drop(file);
            workspace_isolation::move_new(&staged, &path)?;
        }
        ensure!(fs::read(&path)? == bytes, "差异清单与工作区不符，保留现场");
        workspace.verify()?;
        Ok(digest(&bytes))
    }

    // Maintenance holds the project lease separately for closed runs. Keep them closed
    // while recording a remount or committing an archive before deleting any files.
    fn save_maintenance(&self, update: impl FnOnce(&mut Snapshot) -> Result<()>) -> Result<()> {
        let database = self.database.lock();
        let mut state = (*self.snapshot()).clone();
        update(&mut state)?;
        state.sequence += 1;
        save(&database, &state)?;
        *self.published.lock() = Arc::new(state);
        Ok(())
    }

    fn lock_closed_run(&self) -> Result<File> {
        let lease = lock_storage(self.directory.parent().context("缺少协作恢复区")?)?;
        let state = self.snapshot();
        let latest = load(&self.database.lock(), &self.root, &state.id)?;
        ensure!(latest.phase == state.phase && matches!(latest.phase, Phase::Cancelled | Phase::Completed),
            "协作状态已改变，请重新打开历史");
        if let Some(layout) = &latest.isolation {
            ensure!(state.isolation.as_ref().is_some_and(|previous| {
                previous.id == layout.id && previous.root == layout.root && previous.backend == layout.backend
            }), "工作区已改变，请重新打开历史");
        }
        *self.published.lock() = Arc::new(latest);
        Ok(lease)
    }

    fn reconnect_workspace(&self, state: &Snapshot) -> Result<PrivateWorkspace> {
        let layout = state.isolation.clone().context("缺少隔离工作区归属信息")?;
        layout.detach_abandoned()?;
        layout.verify()?;
        // A crash can leave data blocks unwritten even if the manifest was durable.
        for (name, expected) in &self.baseline()?.files {
            self.files.check(name)?;
            ensure!(version(&confined(&layout.base(), name)?)?.as_ref() == Some(expected), "隔离基线已损坏：{name}");
        }
        PrivateWorkspace::reconnect(layout, state.members.len(), &|layout| self.save_maintenance(|state| {
            ensure!(state.isolation.as_ref().is_some_and(|original| original.id == layout.id && original.root == layout.root), "挂载归属已改变");
            state.isolation = Some(layout.clone());
            Ok(())
        })).context("无法重新接入原隔离视图，已保留现场")
    }

    fn read_archive(&self, expected: &str) -> Result<Vec<MemberDifference>> {
        let bytes = fs::read(confined(&self.directory, "differences.json")?)?;
        ensure!(digest(&bytes) == expected, "成员差异清单损坏");
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub async fn reclaim_workspace(&self) -> Result<()> {
        let _transfer = self.transfers.lock().await;
        let _lease = self.lock_closed_run()?;
        let state = self.snapshot();
        ensure!(state.can_reclaim_workspace(), "该协作没有可回收的临时工作区");
        let layout = state.isolation.clone().context("缺少隔离工作区归属信息")?;
        let parent = layout.root.parent().context("缺少隔离父目录")?;
        ensure!(parent == locations::storage_parent(&self.root)? || Some(parent) == self.root.parent(), "隔离位置不属于该项目");
        for root in &self.files.roots {
            let root = root.canonicalize()?;
            ensure!(!root.starts_with(&layout.root) && !layout.root.starts_with(&root), "隔离工作区与打开的项目重叠");
        }
        if let Some(hash) = state.archive_digest() {
            for record in self.read_archive(hash)? {
                for expected in [record.before, record.after].into_iter().flatten() {
                    let path = confined(&self.directory, &format!("objects/{}", expected.object_name()))?;
                    ensure!(version(&path)?.as_ref() == Some(&expected), "差异对象损坏，保留现场");
                }
            }
            layout.destroy_remaining()?;
        } else if state.preparation_only() {
            layout.destroy_remaining()?;
        } else {
            let workspace = self.reconnect_workspace(&state)?;
            let hash = self.archive_members(&state, &workspace, None, false)?;
            self.save_maintenance(|state| {
                if let Some(delivery) = &mut state.delivery { delivery.archive_digest = Some(hash); }
                else { state.stopped_archive_digest = Some(hash); }
                Ok(())
            })?;
            workspace.destroy(&|| Ok(()))?;
        }
        self.save_maintenance(|state| {
            if let Some(delivery) = &mut state.delivery { delivery.cleanup_complete = true; }
            state.isolation = None;
            state.detail = format!("临时工作区已回收。此前状态：{}", state.detail);
            Ok(())
        })
    }

    pub async fn export(&self, destination: PathBuf, diagnostic: bool) -> Result<PathBuf> {
        let _transfer = self.transfers.lock().await;
        let state = self.snapshot();
        ensure!(matches!(state.phase, Phase::Recovery | Phase::Cancelled | Phase::Completed), "等待停止后再导出");
        let destination = destination.canonicalize()?;
        let history = paths::collaboration_dir(&locations::data_root(&self.root)?);
        ensure!(destination.is_dir() && !destination.starts_with(&self.root) && !destination.starts_with(&history), "请选择项目和恢复区以外的目录");
        if let Some(layout) = &state.isolation {
            ensure!(!destination.starts_with(&layout.root), "请选择隔离工作区以外的目录");
        }
        let target = destination.join(format!("collaboration-{}", Uuid::new_v4()));
        fs::create_dir(&target)?;
        if diagnostic {
            let report = json!({"version":env!("CARGO_PKG_VERSION"),"phase":state.phase,"members":state.members.len(),
                "revision":state.revision,"generation":state.generation,"tasks":state.tasks.len(),"completed":state.tasks.iter().filter(|task| task.done).count(),
                "publications":state.publications.len(),"checks":state.checks.len(),
                "verification_required":state.delivery.as_ref().map(|delivery| delivery.verification_required),
                "cleanup_complete":state.delivery.as_ref().map(|delivery| delivery.cleanup_complete),
                "interrupted":state.journal.iter().any(|event| !event["interrupted"].is_null()),"elapsed_seconds":(chrono::Utc::now().timestamp()-state.started).max(0)});
            write_json(&target.join("diagnostic.json"), &report)?;
            return Ok(target);
        }
        if state.mode == CollaborationMode::Investigate {
            write_json(&target.join("report.json"), &state.analysis_report())?;
            return Ok(target);
        }
        let _export_lease = if state.archive_digest().is_none() && state.layout_version != 0 && self.lease.lock().is_none() {
            Some(self.lock_closed_run()?)
        } else { None };
        let state = self.snapshot();
        let archive = state.archive_digest();
        let mut attached = if archive.is_none() && state.layout_version != 0 {
            Some(self.reconnect_workspace(&state)?)
        } else { None };
        let differences = if let Some(expected) = archive {
            self.read_archive(expected)?
        } else {
            self.member_differences(&state, None, false)?
        };
        for index in 1..=state.members.len() {
            if archive.is_none() && !self.member_path(index - 1).try_exists()? { continue; }
            for side in ["before", "after"] {
                fs::create_dir_all(confined(&target, &format!("worker-{index}/{side}"))?)?;
            }
        }
        let mut records = Vec::new();
        for record in differences {
            let name = &record.path;
            if self.files.excluded(name) || name.match_indices('/').any(|(end, _)| self.files.excluded(&name[..end])) { continue; }
            ensure!((1..=state.members.len()).contains(&record.worker), "差异中的成员编号无效");
            for (side, from, expected) in [("before", self.base_path(), &record.before), ("after", self.member_path(record.worker - 1), &record.after)] {
                let Some(expected) = expected else { continue };
                let source = if archive.is_some() {
                    let key = if state.layout_version == 0 { expected.hash.clone() } else { expected.object_name() };
                    confined(&self.directory, &format!("objects/{key}"))?
                } else { confined(&from, name)? };
                let path = confined(&target, &format!("worker-{}/{side}/{name}", record.worker))?;
                fs::create_dir_all(path.parent().context("无效导出目录")?)?;
                copy_verified(&source, &path, expected)?;
            }
            records.push(json!({"worker":record.worker,"path":name,"before":record.before,"after":record.after,"deleted":record.after.is_none()}));
        }
        if let Some(workspace) = &mut attached {
            workspace.verify()?;
            workspace.stop()?;
        }
        write_json(&target.join("manifest.json"), &json!({"files":records,"links":[],"partial":true}))?;
        Ok(target)
    }
}
