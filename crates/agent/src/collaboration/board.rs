use super::*;
use serde_json::json;
use util::truncate_and_trailoff;

const BOARD_LIMIT: usize = 24;

pub(super) struct Call {
    pub(super) worker: usize,
    pub(super) revision: u64,
    pub(super) turn: u64,
    pub(super) generation: u64,
    pub(super) call_id: String,
    pub(super) operations: BTreeMap<String, &'static str>,
}

impl Call {
    pub(super) fn is_current(&self, state: &Snapshot) -> bool {
        state.phase == Phase::Running && state.generation == self.generation && state.revision == self.revision
            && state.members.get(self.worker).is_some_and(|member| {
                member.active && member.turn == self.turn && member.acknowledged == self.revision
            })
    }
}

pub(super) fn text<'a>(args: &'a Value, key: &str, limit: usize) -> Result<&'a str> {
    let value = args[key].as_str().with_context(|| format!("缺少 {key}"))?;
    ensure!(!value.trim().is_empty() && value.len() <= limit, "{key} 不能为空或超过 {limit} 字节");
    Ok(value)
}

fn normalized_title(title: &str) -> String {
    let mut key = String::new();
    let mut chars = title.chars().peekable();
    let mut word = false;
    while let Some(ch) = chars.next() {
        if ch.is_alphanumeric() {
            if !word && !key.is_empty() { key.push(' '); }
            key.extend(ch.to_lowercase());
            word = true;
        } else if ch == '#' && chars.peek().is_some_and(char::is_ascii_digit) {
            if !key.is_empty() { key.push(' '); }
            key.push('#');
            word = true;
        } else {
            if word && matches!(ch, '#' | '%') { key.push(ch); }
            if word && ch == '+' && chars.next_if_eq(&'+').is_some() { key.push_str("++"); }
            word = false;
        }
    }
    key
}

fn validate_work(state: &Snapshot, body: &Value, editing: Option<u64>) -> Result<()> {
    let title = normalized_title(text(body, "title", 256)?);
    for existing in &state.tasks {
        if Some(existing.id) == editing { continue; }
        let same_title = !title.is_empty() && existing.body["title"].as_str()
            .is_some_and(|other| normalized_title(other) == title);
        if !existing.done && same_title {
            let owner = existing.owner.map_or_else(|| "可认领".to_owned(), |index| format!("成员 {} 已认领", index + 1));
            bail!("任务 #{} 已存在（task_id={}，{}），请复用该任务或选择其他未覆盖的工作", existing.number, existing.id, owner);
        }
    }
    text(body, "description", 2048)?;
    ensure!(matches!(body["kind"].as_str().unwrap_or("implementation"), "implementation" | "verification" | "integration"), "无效任务类型");
    for (name, limit) in [("interface", 2048), ("earliest_contribution", 1024), ("done_when", 1024)] {
        if let Some(value) = body.get(name).filter(|value| !value.is_null()) {
            ensure!(value.as_str().is_some_and(|value| value.len() <= limit), "{name} 必须是长度不超过 {limit} 字节的字符串");
        }
    }
    state.validate_dependencies(body)
}

fn record_summary(name: &str, row: &Value) -> Value {
    let summary = row["summary"].as_str().unwrap_or_default();
    match name {
        "publications" => json!({
            "publication_id":row["id"], "worker":row["worker"], "revision":row["revision"],
            "summary":summary, "files":row["files"].as_object().map_or(0, |files| files.len()),
            "dependencies":row["dependencies"],
            "unfinished":truncate_and_trailoff(row["unfinished"].as_str().unwrap_or_default(), 512),
        }),
        "findings" => {
            let mut record = json!({
                "finding_id":row["id"], "sequence":row["id"], "worker":row["worker"], "revision":row["revision"],
                "text":truncate_and_trailoff(summary, 1024), "finding_kind":row["finding_kind"].as_str().unwrap_or("finding"),
            });
            for key in ["topic", "severity", "evidence_ref"] {
                if !row[key].is_null() { record[key] = row[key].clone(); }
            }
            record
        }
        "checks" => json!({
            "receipt_id":row["id"], "worker":row["worker"], "request_revision":row["revision"],
            "summary":summary, "passed":row["exit_code"] == 0, "inputs_unchanged":row["inputs_unchanged"],
            "reusable":row["reusable"], "command":row["command"],
        }),
        _ => Value::Null,
    }
}

fn collection_count(total: usize) -> Value {
    json!({"total":total,"shown":total.min(BOARD_LIMIT),"has_more":total > BOARD_LIMIT})
}

impl Assignment {
    fn status(&self) -> &'static str {
        if self.done { "done" } else if self.owner.is_some() { "claimed" } else { "available" }
    }

    pub(super) fn claim_conflict(&self, integration_claimed: bool) -> Option<&'static str> {
        if self.done { Some("任务已完成") }
        else if self.owner.is_some() { Some("任务已被认领") }
        else if integration_claimed && self.body["kind"] == "integration" { Some("已有集成人") }
        else { None }
    }

    fn summary(&self) -> Value {
        json!({"task_id":self.id,"task_number":self.number,"owner":self.owner.map(|index| index+1),
            "version":self.version,"state":self.status(),"title":self.body["title"],"kind":self.body["kind"],
            "author":self.body["author"],
            "description":truncate_and_trailoff(self.body["description"].as_str().unwrap_or_default(), 256),
            "interface":truncate_and_trailoff(self.body["interface"].as_str().unwrap_or_default(), 256),
            "dependencies":self.body["dependencies"],"handoff":self.body["handoff"],"checkpoint":self.body["checkpoint"]})
    }
}

impl Snapshot {
    pub(super) fn integration_claimed(&self) -> bool {
        self.tasks.iter().any(|task| !task.done && task.owner.is_some() && task.body["kind"] == "integration")
    }

    pub(super) fn validate_dependencies(&self, args: &Value) -> Result<()> {
        if let Some(value) = args.get("dependencies").filter(|value| !value.is_null()) {
            let ids = value.as_array().context("依赖必须是成果 ID 数组")?;
            ensure!(ids.len() <= 128, "依赖数量超过 128");
            for id in ids {
                ensure!(id.as_u64().is_some_and(|id| id > 0) && self.publications.iter().any(|item| item["id"] == *id), "依赖必须是已发布的成果 ID");
            }
        }
        Ok(())
    }

    pub(super) fn create(&mut self, mut body: Value) -> Result<Value> {
        validate_work(self, &body, None)?;
        if body["kind"].is_null() { body["kind"] = json!("implementation"); }
        self.sequence += 1;
        let task = Assignment { id: self.sequence, number: self.tasks.len()+1, version: self.sequence,
            body, owner: None, done: false, completed_revision: None };
        let result = task.summary();
        self.tasks.push(task);
        Ok(result)
    }

    fn mutate_task(&mut self, index: usize, name: &str, mut args: Value) -> Result<Value> {
        ensure!(self.summarizer.is_none() && !self.force_converge, "已进入汇总阶段，不再修改任务");
        let fields = args.as_object_mut().context("操作参数不是对象")?;
        fields.remove("idempotency_key");
        if name == "delm_task_create" {
            args["author"] = json!(index + 1);
            return self.create(args);
        }
        let id = fields.remove("task_id").and_then(|id| id.as_u64()).context("任务 ID 缺失")?;
        let expected = fields.remove("expected_version").and_then(|version| version.as_u64());
        let mut task = self.tasks.iter().find(|task| task.id == id).cloned().context("不存在的任务")?;
        let mut created = Vec::new();
        if name == "delm_task_claim" {
            if !task.done && task.owner == Some(index) { return Ok(task.summary()); }
            let integration_claimed = self.integration_claimed();
            if let Some(reason) = task.claim_conflict(integration_claimed) {
                let available = self.tasks.iter()
                    .filter(|other| other.claim_conflict(integration_claimed).is_none())
                    .take(12)
                    .map(|task| task.id)
                    .collect::<Vec<_>>();
                bail!("任务 {id} 认领失败：{reason}。当前可认领的 task_id（最多 12 项）：{available:?}。请根据返回的看板另选独立任务。");
            }
            task.owner = Some(index);
        } else {
            ensure!(!task.done, "任务已完成");
            ensure!(task.owner == Some(index) && expected == Some(task.version), "任务版本或持有者已变更，请刷新");
            match name {
                "delm_task_update" => {
                    let mut changed = false;
                    for key in ["title", "description", "interface", "dependencies", "earliest_contribution", "done_when"] {
                        if let Some(value) = fields.get(key).filter(|value| !value.is_null()) {
                            task.body[key] = value.clone();
                            changed = true;
                        }
                    }
                    ensure!(changed, "任务更新至少需要一个字段");
                    validate_work(self, &task.body, Some(id))?;
                }
                "delm_task_split" => {
                    let additions = args["tasks"].as_array().context("缺少拆分任务")?;
                    ensure!((1..=16).contains(&additions.len()), "请拆分 1–16 项工作");
                    let mut remaining = args["remaining"].clone();
                    ensure!(remaining.is_object(), "缺少剩余任务");
                    if !remaining["kind"].is_null() {
                        ensure!(remaining["kind"] == task.body["kind"], "拆分不能改变当前任务类型");
                    }
                    remaining["kind"] = task.body["kind"].clone();
                    for key in ["author", "handoff", "checkpoint", "last_blocker"] {
                        if let Some(value) = task.body.get(key) { remaining[key] = value.clone(); }
                    }
                    validate_work(self, &remaining, Some(id))?;
                    task.body = remaining;
                    // Check new titles against the retained scope, not the old pre-split title.
                    self.tasks.iter_mut().find(|entry| entry.id == id).context("不存在的任务")?.body = task.body.clone();
                    for body in additions {
                        let mut child = body.clone();
                        ensure!(child.is_object(), "拆分任务必须是对象");
                        child["author"] = json!(index + 1);
                        created.push(self.create(child)?);
                    }
                }
                "delm_task_release" => {
                    task.body["handoff"] = json!(text(&args, "summary", 2048)?);
                    let checkpoint = &args["publication_id"];
                    if !checkpoint.is_null() {
                        ensure!(self.publications.iter().any(|publication| publication["id"] == *checkpoint && publication["worker"] == index+1), "只能交接本人发布的成果");
                    }
                    if !checkpoint.is_null() { task.body["checkpoint"] = checkpoint.clone(); }
                    task.owner = None;
                }
                "delm_task_finish" => {
                    task.body["summary"] = json!(text(&args, "summary", 2048)?);
                    task.done = true;
                    task.completed_revision = Some(self.revision);
                }
                _ => bail!("未知任务操作"),
            }
        }
        task.version = self.sequence;
        let mut result = task.summary();
        if name == "delm_task_split" {
            result["created"] = json!(created);
        }
        if name == "delm_task_finish" {
            result["summary"] = task.body["summary"].clone();
            result["whole_task_complete"] = json!(false);
        }
        *self.tasks.iter_mut().find(|entry| entry.id == id).context("任务不存在")? = task;
        Ok(result)
    }

    fn change_lock(&mut self, call: &Call, args: &Value) -> Result<Value> {
        ensure!(self.mode == CollaborationMode::Investigate && !self.draining(), "当前不可更改本轮资源锁");
        let name = text(args, "resource", 64)?;
        ensure!(name.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._:-".contains(&byte)), "资源名仅支持小写英文、数字及 ._:-");
        let owner = call.worker + 1;
        if let Some(lock) = self.locks.get(name) {
            ensure!(lock.owner == owner, "成员 {} 持有此锁：{}，可等待 lock:{name}", lock.owner, lock.reason);
        }
        match args["action"].as_str() {
            Some("acquire") => {
                ensure!(self.locks.contains_key(name) || self.locks.len() < 32, "本轮占用的资源锁过多");
                let reason = if args["reason"].is_null() { "" } else { text(args, "reason", 256)? };
                let lock = ResourceLock {
                    name: name.to_owned(), owner, revision: self.revision, generation: self.generation,
                    turn: call.turn, reason: reason.to_owned(), acquired_at: chrono::Utc::now().timestamp_millis(),
                };
                self.locks.insert(name.to_owned(), lock);
                Ok(json!({"acquired":name,"owner":owner}))
            }
            Some("release") => {
                ensure!(self.locks.remove(name).is_some(), "未持有此锁");
                self.lock_released_at.insert(name.to_owned(), self.sequence);
                Ok(json!({"released":name}))
            }
            _ => bail!("未知锁操作"),
        }
    }

    fn current_finding(&self, id: u64) -> bool {
        self.findings.iter().any(|row| row["id"] == id && row["revision"] == self.revision)
    }

    fn record_citation(&mut self, worker: usize, value: &Value) -> Result<()> {
        let input: tools::CitationInput = serde_json::from_value(value.clone())?;
        ensure!(input.task_id.is_none_or(|id| self.tasks.iter().any(|task| task.id == id)), "引用任务不存在");
        let mut seen = BTreeSet::new();
        ensure!((1..=24).contains(&input.sources.len()) && input.sources.iter().all(|id| seen.insert(*id) && self.current_finding(*id)),
            "引用须为 1–24 条不重复的当前版本线索");
        text(value, "summary", 2048)?;
        self.citations.push(Citation {
            id: self.sequence, worker, revision: self.revision, task_id: input.task_id, sources: input.sources,
            assessment: Some(input.assessment), summary: input.summary, timestamp: chrono::Utc::now().timestamp(),
        });
        Ok(())
    }

    fn update_status(&mut self, index: usize, args: &Value) -> Result<Value> {
        let worker = index + 1;
        let member = self.members.get(index).context("无效成员")?;
        let state = args["state"].as_str().or(member.reported_state.as_deref()).unwrap_or("working");
        ensure!(matches!(state, "working" | "waiting" | "blocked"), "无效成员状态");
        let summary = match args.get("summary").filter(|value| !value.is_null()) {
            Some(value) => value.as_str().filter(|value| value.len() <= 2048).context("无效状态摘要")?,
            None => &member.status,
        };
        let dependency = if args["dependency"].is_null() {
            member.dependency.as_deref()
        } else {
            Some(text(args, "dependency", 512)?)
        };
        ensure!(state != "waiting" || dependency.is_some_and(|value| !value.is_empty()), "等待状态必须指定依赖");
        let dependency = if state == "waiting" { dependency.map(str::to_owned) } else { None };
        let summary = summary.to_owned();
        let state = state.to_owned();
        let finding = if args["finding"].is_null() { None } else { Some(text(args, "finding", 4096)?.to_owned()) };
        let metadata = ["topic", "severity", "evidence_ref"];
        let annotated = metadata.iter().any(|key| !args[*key].is_null());
        ensure!(self.mode == CollaborationMode::Investigate || (!annotated && args["citation"].is_null()), "仅分析模式支持结构化线索");
        ensure!(finding.is_some() || (!annotated && args["finding_kind"].is_null()), "线索分类需要同时提供 finding");
        if !args["citation"].is_null() { self.record_citation(worker, &args["citation"])?; }
        if let Some(content) = &finding {
            let kind = args["finding_kind"].as_str().unwrap_or("finding");
            ensure!(matches!(kind, "finding" | "decision" | "rejected" | "unresolved"), "未知线索分类");
            let mut record = json!({"id":self.sequence, "worker":worker, "revision":self.revision,
                "timestamp":chrono::Utc::now().timestamp(), "summary":content, "finding_kind":kind});
            for key in metadata {
                if !args[key].is_null() { record[key] = json!(text(args, key, 128)?); }
            }
            if let Some(reference) = record["evidence_ref"].as_str() {
                let (source, id) = reference.split_once(':').context("证据必须是 finding:ID 或 pub:ID")?;
                let id = id.parse::<u64>()?;
                ensure!(match source {
                    "finding" => self.current_finding(id),
                    "pub" => self.publications.iter().any(|row| row["id"] == id && row["revision"] == self.revision),
                    _ => false,
                }, "当前版本不存在此证据");
            }
            self.findings.push(record);
        }
        let member = self.members.get_mut(index).context("无效成员")?;
        member.reported_state = Some(state.clone());
        member.dependency = dependency.clone();
        member.status = summary.clone();
        Ok(json!({"worker":worker,"state":state,"summary":summary,"dependency":dependency,
            "sequence":self.sequence,"finding_id":finding.map(|_| self.sequence)}))
    }

    fn board_summary(&self, call: &Call, extra_findings: &[Value]) -> Result<(Value, Vec<u64>)> {
        let index = call.worker;
        let member = self.members.get(index).context("成员不存在")?;
        let recent_findings = self.findings.iter().rev().take(BOARD_LIMIT)
            .map(|row| record_summary("findings", row)).collect::<Vec<_>>();
        let received = recent_findings.iter().chain(extra_findings)
            .filter(|row| row["revision"] == self.revision && row["worker"] != index + 1)
            .filter_map(|row| row["finding_id"].as_u64())
            .filter(|id| !member.received_findings.contains(id))
            .collect();
        let mut tasks = self.tasks.iter().collect::<Vec<_>>();
        tasks.sort_by_key(|task| (task.done, std::cmp::Reverse(task.version)));
        let receipts = self.checks.iter().filter(|row| row["finished"] != false && row["command_id"].is_string()).collect::<Vec<_>>();
        let mut board = json!({
            "worker":index+1, "request_revision":self.revision, "sequence":self.sequence,
            "view_limit":BOARD_LIMIT, "round":self.round_number(),
            "history_rounds":self.round_number().saturating_sub(1),
            "workers":self.members.iter().enumerate().map(|(index, member)| json!({
                "worker":index+1,"state":member.reported_state.as_deref().unwrap_or("working"),
                "summary":member.status,"dependency":member.dependency
            })).collect::<Vec<_>>(),
            "tasks":tasks.iter().take(BOARD_LIMIT).map(|task| task.summary()).collect::<Vec<_>>(),
            "publications":self.publications.iter().rev().take(BOARD_LIMIT).map(|row| record_summary("publications", row)).collect::<Vec<_>>(),
            "findings":recent_findings,
            "check_receipts":receipts.iter().rev().take(BOARD_LIMIT).map(|row| record_summary("checks", row)).collect::<Vec<_>>(),
            "collections":{"tasks":collection_count(tasks.len()),"findings":collection_count(self.findings.len()),
                "publications":collection_count(self.publications.len()),"checks":collection_count(receipts.len())},
        });
        if self.mode == CollaborationMode::Investigate {
            board["locks"] = json!(self.locks);
            board["citations"] = json!(self.citations.iter().rev().take(8).collect::<Vec<_>>());
            board["collections"]["citations"] = json!({"total":self.citations.len(),"shown":self.citations.len().min(8),"has_more":self.citations.len()>8});
            board["force_converge"] = json!(self.force_converge);
            board["reporter"] = json!(self.summarizer.map(|index| index + 1));
        }
        Ok((board, received))
    }

    pub(super) fn record_response(&mut self, call: &Call, key: String, fingerprint: String, result: Value) -> Result<Value> {
        let mut response = CachedResponse { result, board: None };
        // A managed command can finish after an update. Keep its receipt, not the next turn's findings.
        if call.is_current(self) {
            let (board, received) = self.board_summary(call, &[])?;
            self.members.get_mut(call.worker).context("成员不存在")?.received_findings.extend(received);
            response.board = Some(Arc::new(board));
        }
        let result = response.replay()?;
        self.requests.insert(key, (fingerprint, response));
        Ok(result)
    }

    fn page(&self, index: usize, args: &Value) -> Result<Value> {
        let name = text(args, "collection", 32)?;
        let limit = args["limit"].as_u64().unwrap_or(12) as usize;
        ensure!((1..=24).contains(&limit), "分页范围为 1–24");
        let owner = args["owner"].as_str();
        let status = args["task_state"].as_str();
        ensure!(matches!(owner, None | Some("self" | "peer")) && matches!(status, None | Some("available" | "claimed" | "done")), "无效的筛选条件");
        let filter = owner.is_some() || status.is_some();
        ensure!(!filter || name == "tasks", "只有任务支持筛选");
        let (through, after, stamp) = if let Some(cursor) = args["cursor"].as_str() {
            serde_json::from_str::<(u64,u64,String)>(cursor)?
        } else { (self.sequence, 0, String::new()) };
        let version = if filter { self.tasks.iter().filter(|task| task.id <= through).map(|task| task.version).max() } else { None };
        let topic = args["topic"].as_str();
        let kind = args["finding_kind"].as_str();
        ensure!((topic.is_none() && kind.is_none()) || (self.mode == CollaborationMode::Investigate && name == "findings"), "只有线索支持主题和类型筛选");
        let filters = (&self.id, index, self.revision, name, owner, status, through, version);
        let identity = if topic.is_some() || kind.is_some() {
            digest(&serde_json::to_vec(&(filters, topic, kind))?)
        } else { digest(&serde_json::to_vec(&filters)?) };
        ensure!(through <= self.sequence && after <= through && (args["cursor"].is_null() || stamp == identity), "分页条件或版本已改变，请重新查询");
        let rows = match name {
            "tasks" => self.tasks.iter().filter(|task| status.is_none_or(|s| s == task.status())
                && owner.is_none_or(|who| task.owner.is_some_and(|holder| (who == "self") == (holder == index))))
                .map(|task| (task.id, task.summary())).collect::<Vec<_>>(),
            "citations" if self.mode == CollaborationMode::Investigate => self.citations.iter().map(|row| (row.id, json!(row))).collect(),
            "findings" | "checks" | "publications" => {
                let records = match name { "checks" => &self.checks, "findings" => &self.findings, _ => &self.publications };
                records.iter().filter(|row| name != "checks" || (row["finished"] != false && row["command_id"].is_string()))
                    .filter(|row| topic.is_none_or(|topic| row["topic"] == topic) && kind.is_none_or(|kind| row["finding_kind"] == kind))
                    .filter_map(|row| Some((row["id"].as_u64()?, record_summary(name, row)))).collect()
            }
            _ => bail!("未知集合"),
        };
        let total = rows.iter().filter(|(id,_)| *id <= through).count();
        let mut rows = rows.into_iter().filter(|(id,_)| *id > after && *id <= through);
        let page = rows.by_ref().take(limit).collect::<Vec<_>>();
        let cursor = if rows.next().is_some() {
            Some(serde_json::to_string(&(through, page.last().context("分页为空")?.0, identity))?)
        } else { None };
        Ok(json!({"collection":name,"total":total,"items":page.into_iter().map(|(_,item)| item).collect::<Vec<_>>(),
            "next_cursor":cursor,"through_sequence":through,"observed_sequence":self.sequence,
            "request_revision":self.revision,"new_events_available":self.sequence > through,"task_states_are_current":name == "tasks"}))
    }

    fn declare(&mut self, index: usize, args: &Value) -> Result<Value> {
        ensure!(args["expected_revision"] == self.revision, "需求已更新");
        let summary = text(args, "summary", 4096)?;
        let outcome = text(args, "outcome", 16)?;
        if self.mode == CollaborationMode::Investigate {
            ensure!(self.summarizer.is_none() || matches!(outcome, "complete" | "blocked"), "汇总成员请提交 complete 或说明阻塞原因");
            ensure!(args["checks"].is_null() && args["shared_checks"].is_null(), "共享协作不使用交付检查凭证");
            if let Some(artifacts) = args.get("artifacts").filter(|value| !value.is_null()) {
                let notes = &self.members.get(index).context("成员不存在")?.notes;
                let names = artifacts.as_array().context("请提供笔记名数组")?;
                let mut unique = BTreeSet::new();
                ensure!(names.len() <= notes.len() && names.iter().all(|name| name.as_str().is_some_and(|name| notes.contains_key(name) && unique.insert(name))), "只能声明不重复的本人已有报告笔记");
            }
        }
        match outcome {
            "complete" if self.mode == CollaborationMode::Investigate => self.validate_reporter(index)?,
            "complete" => (),
            "branch_done" if self.mode == CollaborationMode::Investigate => {
                ensure!(self.force_converge || !self.tasks.iter().any(|task| !task.done && task.body["kind"] != "integration"
                    && (task.owner.is_none() || task.owner == Some(index))), "请先完成或认领待办的分析任务");
            }
            "waiting" => {
                let dependency = text(args, "dependency", 512)?;
                let (kind, id) = dependency.split_once(':').context("需要 task:ID 或 worker:编号")?;
                match kind {
                    "lock" if self.mode == CollaborationMode::Investigate => ensure!(self.locks.get(id).is_some_and(|lock| lock.owner != index + 1), "资源已空闲或由自己持有，无需等待"),
                    "finding" if self.mode == CollaborationMode::Investigate => ensure!(self.current_finding(id.parse()?), "当前版本没有该线索"),
                    "worker" => {
                        let id = id.parse::<u64>()?;
                        ensure!(id > 0 && id <= self.members.len() as u64 && id != index as u64 + 1, "等待成员无效");
                    }
                    "task" => {
                        let id = id.parse::<u64>()?;
                        ensure!(self.tasks.iter().any(|task| task.id == id && !task.done && task.owner != Some(index)), "任务不可等待");
                    }
                    _ => bail!("无效依赖"),
                }
            }
            "partial" | "blocked" => (),
            _ => bail!("未知完成状态"),
        }
        if self.mode == CollaborationMode::Deliver && let Some(value) = args.get("artifacts").filter(|value| !value.is_null()) {
            for path in value.as_array().context("产物必须是路径数组")? {
                validate_relative(path.as_str().context("无效产物路径")?)?;
            }
        }
        let mut declaration = args.clone();
        let object = declaration.as_object_mut().context("声明参数不是对象")?;
        object.remove("idempotency_key");
        object.retain(|_, value| !value.is_null());
        self.check_receipts(index, &declaration)?;
        declaration["declaration_only"] = json!(true);
        let member = self.members.get_mut(index).context("成员不存在")?;
        member.outcome = Some(declaration.clone());
        member.status = summary.into();
        member.reported_state = Some(match outcome { "waiting" => "waiting", "blocked" => "blocked", _ => "working" }.into());
        member.dependency = if outcome == "waiting" { args["dependency"].as_str().map(str::to_owned) } else { None };
        member.wait_after = self.sequence;
        Ok(declaration)
    }
}

impl Run {
    pub(super) fn bind_call(&self, worker: usize, call_id: String) -> Result<Call> {
        self.control.check(*self.deadline.lock())?;
        let snapshot = self.snapshot();
        let member = snapshot.members.get(worker).context("成员不存在")?;
        ensure!(member.active && member.acknowledged == snapshot.revision && member.turn > 0 && snapshot.phase == Phase::Running, "当前轮次已过期");
        Ok(Call { worker, revision: snapshot.revision, turn: member.turn, generation: snapshot.generation, call_id, operations: BTreeMap::new() })
    }

    fn read_board(&self, call: &Call, snapshot: &Snapshot, extra_findings: &[Value]) -> Result<Value> {
        ensure!(!self.control.stopped() && call.is_current(snapshot), "本次操作已过期");
        let (board, received) = snapshot.board_summary(call, extra_findings)?;
        if !received.is_empty() {
            self.change(|state| {
                ensure!(!self.control.stopped() && call.is_current(state), "本次操作已过期");
                let member = state.members.get_mut(call.worker).context("成员不存在")?;
                ensure!(member.outcome.is_none(), "成员轮次已结束");
                member.received_findings.extend(received);
                Ok(())
            })?;
        }
        Ok(board)
    }

    pub(super) async fn call(&self, call: Call, name: &str, args: Value) -> Result<Value> {
        if self.mode() == CollaborationMode::Investigate {
            ensure!(tools::analysis_tool(name), "共享协作不支持此看板操作");
        }
        let encoded = serde_json::to_vec(&(name, &args))?;
        ensure!(encoded.len() <= 128 * 1024, "操作参数超过 128 KiB");
        let fingerprint = digest(&encoded);
        let current = self.bind_call(call.worker, call.call_id.clone())?;
        if self.snapshot().isolation.is_some() && matches!(name, "delm_publish" | "delm_complete" | "delm_check_begin" | "delm_check_finish" | "delm_service") {
            self.verified_baseline()?;
        }
        ensure!(current.turn == call.turn && current.generation == call.generation && current.revision == call.revision, "授权期间轮次已改变");
        let result = self.execute_call(&call, name, args, fingerprint).await;
        let snapshot = self.snapshot();
        let current = !self.control.stopped() && call.is_current(&snapshot);
        match result {
            Ok(mut response) => {
                ensure!(current, "本次操作已过期");
                if response.get("board").is_none() {
                    response["board"] = self.read_board(&call, &snapshot, &[])?;
                }
                Ok(response)
            }
            Err(error) if current && snapshot.members.get(call.worker).is_some_and(|member| member.outcome.is_none()) => {
                let message = format!("{error:#}");
                let board = self.read_board(&call, &snapshot, &[]).with_context(|| message.clone())?;
                bail!("{}", json!({"error":message, "board":board}))
            }
            Err(error) => Err(error),
        }
    }

    async fn execute_call(&self, call: &Call, name: &str, args: Value, fingerprint: String) -> Result<Value> {
        if name == "delm_service" && matches!(args["action"].as_str(), Some("list" | "claim" | "ready" | "acquire_check")) {
            let service = if args["action"] == "list" { None } else { Some(text(&args, "name", 80)?) };
            self.refresh_services(call, service)?;
        }
        let analysis = self.mode() == CollaborationMode::Investigate;
        let read = (analysis && name == "delm_note" && args["text"].is_null())
            || (analysis && name == "delm_lock" && args["action"] == "list")
            || matches!(name, "delm_list" | "delm_expand") || (name == "delm_status"
            && ["state", "summary", "dependency", "finding", "finding_kind", "citation", "topic", "severity", "evidence_ref"].iter().all(|key| args[*key].is_null()))
            || (name == "delm_service" && args["action"] == "list");
        if read {
            let index = call.worker;
            let snapshot = self.snapshot();
            let mut result = match name {
                "delm_note" => snapshot.read_note(index, &args)?,
                "delm_lock" => json!({"locks":snapshot.locks}),
                "delm_list" if args["collection"] == "history" => self.history_page(&snapshot, index, &args)?,
                "delm_expand" if !args["history_ref"].is_null() => self.history_detail(&args)?,
                "delm_list" => snapshot.page(index, &args)?,
                "delm_expand" => self.expand(&snapshot, &args)?,
                "delm_service" => json!({"available":managed_process::available(),"services":snapshot.services}),
                _ => json!({"worker":index+1,"request_revision":snapshot.revision,"sequence":snapshot.sequence}),
            };
            let extra_findings: &[Value] = match name {
                "delm_list" if args["collection"] == "findings" => result["items"].as_array().context("缺少线索列表")?,
                "delm_expand" if !args["finding_id"].is_null() => std::slice::from_ref(&result),
                _ => &[],
            };
            let board = self.read_board(call, &snapshot, extra_findings)?;
            result["board"] = board;
            return Ok(result);
        }
        if name == "delm_complete" {
            ensure!(args["expected_revision"] == call.revision, "需求已更新");
        }
        let invocation = format!("call:{}:{}:{}:{}", call.worker, call.generation, call.turn, call.call_id);
        let missing_key = args["idempotency_key"].is_null();
        let key = match name {
            // Findings are append-only, so retries with a new call ID need the original key.
            "delm_status" if missing_key && args["finding"].is_null() && args["citation"].is_null() => invocation.clone(),
            "delm_lock" if missing_key => invocation.clone(),
            "delm_lock" => format!("lock:{}:{}:{}:{}", call.worker, call.generation, call.turn, text(&args, "idempotency_key", 128)?),
            _ if analysis => format!("analysis:{}:{}:{}", call.worker, call.generation, text(&args, "idempotency_key", 128)?),
            "delm_service" if missing_key => format!("service:{}:{}:{}", call.worker, call.turn, call.call_id),
            _ => format!("{}:{}", call.worker, text(&args, "idempotency_key", 128)?),
        };
        if matches!(name, "delm_check_begin" | "delm_check_finish" | "delm_service") {
            return self.check_or_service(call, name, &args, key, fingerprint);
        }
        if name == "delm_apply" && !analysis { return self.apply(call, &args, key, fingerprint).await; }
        let snapshot = self.snapshot();
        if let Some((prior, _)) = snapshot.requests.get(&invocation) {
            ensure!(prior == &fingerprint, "调用标识与工具参数不一致");
        }
        // A resumed turn has consumed the previous declaration. Replaying the same
        // intent must revalidate its evidence and set this turn's outcome as well.
        let needs_declaration = |state: &Snapshot| name == "delm_complete"
            && state.members.get(call.worker).is_some_and(|member| member.outcome.is_none());
        if name != "delm_lock" && let Some((prior, response)) = snapshot.requests.get(&key) {
            ensure!(prior == &fingerprint, "幂等键与原参数不符");
            if !needs_declaration(&snapshot) { return response.replay(); }
        }
        if name == "delm_complete" && !analysis {
            self.verify_checks(&snapshot, call.worker, &args, &self.member_path(call.worker))?;
        }
        self.change(|state| {
            ensure!(!self.control.stopped() && state.generation == call.generation && state.revision == call.revision, "本次操作已过期");
            if let Some((prior, _)) = state.requests.get(&invocation) {
                ensure!(prior == &fingerprint, "调用标识与工具参数不一致");
            }
            if let Some((prior, result)) = state.requests.get(&key) {
                ensure!(prior == &fingerprint, "幂等键与原参数不符");
                if name == "delm_lock" {
                    let resource = text(&args, "resource", 64)?;
                    let held = state.locks.get(resource).is_some_and(|lock| lock.owner == call.worker + 1);
                    ensure!(held == (args["action"] == "acquire"), "锁已变化，请刷新看板后使用新请求");
                    return Ok(result.result.clone());
                }
                if !needs_declaration(state) { return result.replay(); }
            }
            let index = call.worker;
            ensure!(state.phase == Phase::Running && state.members.get(index).is_some_and(|member| member.active && member.turn == call.turn && member.outcome.is_none()), "成员轮次已结束");
            let result = match name {
                "delm_status" => state.update_status(index, &args)?,
                "delm_lock" if analysis => state.change_lock(call, &args)?,
                name if name.starts_with("delm_task_") => state.mutate_task(index, name, args)?,
                "delm_note" | "delm_publish" | "delm_apply" if analysis => state.update_notes(index, name, &args)?,
                "delm_publish" => self.publish(state, index, &args)?,
                "delm_complete" => state.declare(index, &args)?,
                _ => bail!("未知协作工具"),
            };
            if key != invocation {
                state.requests.insert(invocation, (fingerprint.clone(), CachedResponse::default()));
            }
            state.record_response(call, key, fingerprint, result)
        })
    }
}
