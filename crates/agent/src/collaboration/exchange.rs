use super::*;
use super::{board::{Call, text}, workspace::{confined, copy_verified, version, Version}};
use serde_json::json;
use std::{collections::BTreeSet, io::{Read, Seek, SeekFrom}};

fn publication<'a>(state: &'a Snapshot, args: &Value) -> Result<&'a Value> {
    state.publications.iter().find(|item| item["id"] == args["publication_id"]).context("不存在的发布记录")
}

fn paths(policy: &FilePolicy, state: &Snapshot, args: &Value) -> Result<Vec<String>> {
    let files = if args["publication_id"].is_null() { None } else {
        Some(publication(state, args)?["files"].as_object().context("无效发布清单")?)
    };
    let selection = if args["paths"].is_null() {
        files.map(|files| files.keys().cloned().collect()).unwrap_or_default()
    } else { serde_json::from_value::<Vec<String>>(args["paths"].clone())? };
    let mut seen = BTreeSet::new();
    for path in &selection {
        policy.check(path)?;
        ensure!(seen.insert(path.to_lowercase()), "重复路径");
        ensure!(files.is_none_or(|files| files.contains_key(path)), "成果不包含 {path}");
    }
    Ok(selection)
}

// Keep notes in the same transaction as the board. A name is a notebook key, never a host path.
impl Snapshot {
    pub(super) fn read_note(&self, index: usize, args: &Value) -> Result<Value> {
        let notes = &self.members.get(index).context("成员不存在")?.notes;
        if args["name"].is_null() { return Ok(json!({"names":notes.keys().collect::<Vec<_>>()})); }
        let name = text(args, "name", 128)?;
        Ok(json!({"name":name,"text":notes.get(name).context("本人的笔记不存在")?}))
    }

    pub(super) fn update_notes(&mut self, index: usize, name: &str, args: &Value) -> Result<Value> {
        ensure!(self.mode == CollaborationMode::Investigate, "仅在分析中可用");
        let member = self.members.get_mut(index).context("成员不存在")?;
        match name {
            "delm_note" => {
                let name = text(args, "name", 128)?;
                ensure!(name.chars().all(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.')), "笔记名只允许文字、数字和 ._-");
                let content = text(args, "text", 8192)?;
                ensure!(member.notes.len() < 32 || member.notes.contains_key(name), "每位成员最多 32 份笔记");
                member.notes.insert(name.to_owned(), content.to_owned());
                Ok(json!({"saved":name}))
            }
            "delm_publish" => {
                let names = args["paths"].as_array().context("请选择笔记名")?;
                ensure!((1..=4).contains(&names.len()), "每次发布 1–4 份笔记");
                let mut notes = BTreeMap::new();
                for item in names {
                    let key = item.as_str().context("无效笔记名")?;
                    let value = member.notes.get(key).context("只能发布自己的笔记")?;
                    ensure!(notes.insert(key, value).is_none(), "重复的笔记名");
                }
                let summary = text(args, "summary", 2048)?;
                self.publications.push(json!({"id":self.sequence,"revision":self.revision,"worker":index+1,"summary":summary,"files":notes}));
                Ok(json!({"publication_id":self.sequence,"summary":summary}))
            }
            "delm_apply" => {
                let record = self.publications.iter().find(|row| row["id"] == args["publication_id"] && row["revision"] == self.revision)
                    .context("未找到当前版本的发布")?;
                let notes = record["files"].as_object().context("笔记发布已损坏")?;
                for (key, value) in notes {
                    let value = value.as_str().context("笔记正文已损坏")?;
                    ensure!(member.notes.get(key).is_none_or(|old| old == value), "笔记 {key} 已存在不同内容，请用 delm_expand 查看发布");
                    member.notes.insert(key.clone(), value.to_owned());
                }
                ensure!(member.notes.len() <= 32, "每位成员最多 32 份笔记");
                let imported = json!({"publication_id":record["id"],"worker":index+1,"confirmed":true,"paths":notes.keys().collect::<Vec<_>>()});
                self.journal.push(imported.clone());
                Ok(imported)
            }
            _ => bail!("未知笔记操作"),
        }
    }
}

impl Run {
    pub(super) fn access_paths(&self, name: &str, args: &Value) -> Result<Vec<String>> {
        if self.mode() == CollaborationMode::Investigate { return Ok(Vec::new()); }
        if name == "delm_expand" && !args["history_ref"].is_null() {
            return Ok(Vec::new());
        }
        if matches!(name, "delm_publish" | "delm_apply" | "delm_check_begin" | "delm_service" | "delm_expand") {
            paths(&self.files, &self.snapshot(), args)
        } else { Ok(Vec::new()) }
    }

    pub(super) fn publish(&self, state: &mut Snapshot, index: usize, args: &Value) -> Result<Value> {
        let selected = paths(&self.files, state, args)?;
        let large = args["large_artifact"] == true;
        ensure!(selected.len() <= if large { 16384 } else { 1024 }, "文件数量超限");
        let limit = if large { 4 * 1024 * 1024 * 1024u64 } else { 64 * 1024 * 1024 };
        let mut total = 0u64;
        let mut files = BTreeMap::new();
        state.validate_dependencies(args)?;
        let checks = args.get("checks").filter(|value| !value.is_null()).cloned().unwrap_or_else(|| json!([]));
        ensure!(checks.as_array().is_some_and(|items| items.len() <= 64) && serde_json::to_vec(&checks)?.len() <= 32768,
            "checks 必须是最多 64 条且不超过 32 KiB 的数组");
        let objects = self.directory.join("objects");
        fs::create_dir_all(&objects)?;
        for name in selected {
            ensure!(!self.control.stopped(), "已停止");
            let source = confined(&self.member_path(index), &name)?;
            let file = version(&source)?;
            if let Some(expected) = &file {
                total = total.checked_add(expected.bytes).context("发布过大")?;
                ensure!(total <= limit, "发布超出字节上限");
                let object = confined(&objects, &expected.object_name())?;
                if object.try_exists()? {
                    ensure!(version(&object)?.as_ref() == Some(expected), "成果对象损坏");
                } else { copy_verified(&source, &object, expected)?; }
            }
            files.insert(name, file);
        }
        let id = state.sequence;
        state.publications.push(json!({"id":id,"worker":index+1,"revision":state.revision,
            "summary":text(args,"summary",2048)?,"files":files,"dependencies":args["dependencies"],
            "interfaces":args["interfaces"],"unfinished":args["unfinished"],"checks":checks,"bytes":total}));
        Ok(json!({"publication_id":id,"summary":args["summary"],"file_count":files.len(),"bytes":total}))
    }

    pub(super) fn expand(&self, state: &Snapshot, args: &Value) -> Result<Value> {
        ensure!(["task_id", "publication_id", "finding_id", "check_id"].iter().filter(|key| !args[**key].is_null()).count() == 1, "只能展开一项记录");
        if let Some(id) = args["task_id"].as_u64() {
            let task = state.tasks.iter().find(|task| task.id == id).context("未知任务")?;
            let mut result = task.body.clone();
            result["task_id"] = json!(id);
            result["task_number"] = json!(task.number);
            result["version"] = json!(task.version);
            result["owner"] = json!(task.owner.map(|i| i+1));
            result["state"] = json!(if task.done { "done" } else if task.owner.is_some() { "claimed" } else { "available" });
            return Ok(result);
        }
        for (key, records) in [("finding_id", &state.findings), ("check_id", &state.checks)] {
            if !args[key].is_null() {
                let mut result = records.iter().find(|row| row["id"] == args[key]
                    && (key != "check_id" || (row["finished"] != false && row["command_id"].is_string())))
                    .cloned().context("未知记录")?;
                if key == "finding_id" { result["text"] = result["summary"].clone(); }
                result[key] = args[key].clone();
                return Ok(result);
            }
        }
        if state.mode == CollaborationMode::Investigate {
            let record = publication(state, args)?;
            return Ok(json!({"publication_id":record["id"],"summary":record["summary"],"notes":record["files"],"revision":record["revision"]}));
        }
        let selected = paths(&self.files, state, args)?;
        ensure!(selected.len() <= 32, "一次最多读取 32 个文件");
        let mut result = publication(state, args)?.clone();
        let offset = args["offset"].as_u64().unwrap_or(0);
        let limit = args["max_bytes"].as_u64().unwrap_or(8192).min(32768);
        let mut remaining = 65536u64;
        let mut expanded = Vec::new();
        for name in selected {
            let file_version = result["files"][name.as_str()].clone();
            let mut file = json!({"path":name,"result":file_version});
            if !file["result"].is_null() {
                let expected: Version = serde_json::from_value(file["result"].clone())?;
                let path = confined(&self.directory.join("objects"), &expected.object_name())?;
                ensure!(version(&path)?.as_ref() == Some(&expected), "成果对象损坏");
                let mut source = File::open(path)?;
                source.seek(SeekFrom::Start(offset))?;
                let mut data = Vec::new();
                source.take(limit.min(remaining)).read_to_end(&mut data)?;
                remaining -= data.len() as u64;
                file["offset"] = json!(offset);
                file["returned_bytes"] = json!(data.len());
                file["total_bytes"] = json!(expected.bytes);
                match String::from_utf8(data) {
                    Ok(content) => file["text"] = json!(content),
                    Err(_) => file["binary"] = json!(true),
                }
            }
            expanded.push(file);
        }
        result["publication_id"] = result["id"].clone();
        result["files"] = json!(expanded);
        Ok(result)
    }

    pub(super) fn import_operations(&self, index: usize, args: &Value) -> Result<BTreeMap<String, &'static str>> {
        let snapshot = self.snapshot();
        let record = publication(&snapshot, args)?;
        let mut operations = BTreeMap::new();
        for name in paths(&self.files, &snapshot, args)? {
            let exists = confined(&self.member_path(index), &name)?.try_exists()?;
            let operation = if record["files"][name.as_str()].is_null() { "delete_path" } else if exists { "edit_file" } else { "write_file" };
            operations.insert(name, operation);
        }
        Ok(operations)
    }

    pub(super) async fn apply(&self, call: &Call, args: &Value, key: String, fingerprint: String) -> Result<Value> {
        let _transfer = self.transfers.lock().await;
        let index = call.worker;
        let root = self.member_path(index);
        let validate = |state: &Snapshot| -> Result<()> {
            ensure!(!self.control.stopped() && state.phase == Phase::Running && state.generation == call.generation
                && state.members.get(index).is_some_and(|member| member.active && member.turn == call.turn && member.outcome.is_none()), "导入请求已失效");
            Ok(())
        };
        let snapshot = self.snapshot();
        validate(&snapshot)?;
        if let Some((prior, response)) = snapshot.requests.get(&key) {
            ensure!(prior == &fingerprint, "幂等键已使用");
            return response.replay();
        }
        let record = publication(&snapshot, args)?;
        let selection = paths(&self.files, &snapshot, args)?;
        ensure!(!selection.is_empty(), "请选择文件");
        let baseline = snapshot.isolation.as_ref().map(|_| self.verified_baseline()).transpose()?;
        // Older import journals scoped the retry key to the generation and revision.
        let legacy_key = format!("{index}:{}:{}:{}", call.generation, call.revision, text(args, "idempotency_key", 128)?);
        let pending = snapshot.journal.iter().find(|row| row["key"] == key
            || (snapshot.isolation.is_none() && row["key"] == legacy_key));
        // Before isolated layouts, moving the original into the backup left a gap.
        // Atomic replacement never has that intermediate state.
        let legacy_move = snapshot.isolation.is_none()
            && pending.is_some_and(|entry| entry.get("import_method").is_none());
        let mut changes = Vec::new();
        if let Some(entry) = pending {
            ensure!(entry["fingerprint"] == fingerprint, "导入参数已改变");
            changes = serde_json::from_value::<Vec<(String, Option<Version>, Option<Version>, PathBuf)>>(entry["files"].clone())?;
        }
        let replay = changes.iter().enumerate().map(|(index, (name, ..))| (name.clone(), index))
            .collect::<BTreeMap<_, _>>();
        for name in &selection {
            workspace::check_nested_write(&snapshot.nested_repositories, name)?;
            let path = confined(&root, name)?;
            let before = version(&path)?;
            let desired: Option<Version> = serde_json::from_value(record["files"][name.as_str()].clone())?;
            if before == desired { continue; }
            if let Some(base) = &baseline && !base.includes(name, false)? {
                ensure!(desired.is_some() && !name.split('/').any(workspace::dependency_directory), "只能导入非依赖目录中的忽略产物：{name}");
            }
            let operation = if desired.is_none() { "delete_path" } else if before.is_some() { "edit_file" } else { "write_file" };
            ensure!(call.operations.get(name).copied() == Some(operation), "授权后操作类型变化：{name}");
            if pending.is_some() {
                let (_, original, target, backup) = replay.get(name).and_then(|index| changes.get(*index))
                    .context("先前无需导入的文件已改变")?;
                ensure!(target == &desired && backup.parent() == Some(self.directory.as_path()), "导入记录不符：{name}");
                let saved = version(backup)?;
                let moved_to_backup = legacy_move && before.is_none() && saved == *original;
                ensure!((before == *original && (saved.is_none() || saved == *original)) || moved_to_backup,
                    "导入中断后原件或备份已变化，保留现场：{name}");
                continue;
            }
            let base = version(&confined(&self.base_path(), name)?)?;
            ensure!(before == base || snapshot.publications.iter().any(|row| row["files"].get(name.as_str()) == Some(&json!(before))), "本地未发布改动冲突：{name}");
            if let Some(expected) = &desired {
                let object = confined(&self.directory.join("objects"), &expected.object_name())?;
                ensure!(version(&object)?.as_ref() == Some(expected), "发布内容已损坏");
            }
            let backup = self.directory.join(format!("before-{}", Uuid::new_v4()));
            changes.push((name.clone(), before, desired, backup));
        }
        if pending.is_none() {
            self.change(|state| {
                validate(state)?;
                ensure!(!state.journal.iter().any(|row| row["key"] == key), "正在导入");
                state.journal.push(json!({"key":key,"fingerprint":fingerprint,"worker":index+1,
                    "import_method":"atomic_replace","files":changes}));
                Ok(())
            })?;
        }
        for (name, before, desired, backup) in changes {
            validate(&self.snapshot())?;
            ensure!(call.operations.contains_key(&name) && backup.parent() == Some(self.directory.as_path())
                && json!(desired) == record["files"][name.as_str()], "导入清单已改变");
            let path = confined(&root, &name)?;
            let current = version(&path)?;
            if current == desired { continue; }
            let operation = if desired.is_none() { "delete_path" } else if current.is_some() { "edit_file" } else { "write_file" };
            ensure!(call.operations.get(&name).copied() == Some(operation), "授权后操作类型变化：{name}");
            let parent = path.parent().context("缺少父目录")?;
            fs::create_dir_all(parent)?;
            let staged = parent.join(format!(".weft-{}.staged", Uuid::new_v4()));
            if let Some(expected) = &desired {
                let object = confined(&self.directory.join("objects"), &expected.object_name())?;
                copy_verified(&object, &staged, expected)?;
            }
            validate(&self.snapshot())?;
            ensure!(version(&path)? == current, "写入前文件被修改：{name}");
            if let Some(expected) = &current {
                ensure!(current == before, "导入目标已变化：{name}");
                if !backup.try_exists()? { copy_verified(&path, &backup, expected)?; }
                ensure!(version(&backup)? == before, "导入备份已变化：{name}");
                let displaced = parent.join(format!(".weft-{}.original", Uuid::new_v4()));
                self.change(|state| {
                    state.journal.push(json!({"import_backup":backup,"displaced":displaced,"staged":staged}));
                    Ok(())
                })?;
                validate(&self.snapshot())?;
                ensure!(version(&confined(&root, &name)?)? == before, "导入前目标已改变：{name}");
                if desired.is_some() {
                    workspace_isolation::replace(&path, &staged, &displaced)?;
                } else { workspace_isolation::move_new(&path, &displaced)?; }
                ensure!(version(&displaced)? == before, "替换时导入目标已改变，保留原件：{name}");
                fs::remove_file(displaced)?;
            } else {
                ensure!(before.is_none() || legacy_move, "导入目标已被删除，保留现场：{name}");
                ensure!(version(&backup)? == before, "导入原件与记录不符：{name}");
                if desired.is_some() { workspace_isolation::move_new(&staged, &path)?; }
            }
        }
        for name in &selection {
            ensure!(json!(version(&confined(&root, name)?)?) == record["files"][name.as_str()], "导入未确认：{name}");
        }
        self.change(|state| {
            validate(state)?;
            let result = json!({"publication_id":args["publication_id"],"paths":selection,"confirmed":true,"worker":index+1});
            state.journal.push(result.clone());
            state.record_response(call, key, fingerprint, result)
        })
    }
}
