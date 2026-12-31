use super::*;
use super::{board::{Call, text}, workspace::{Version, confined, version}};
use serde_json::json;
use std::collections::BTreeSet;

type Inputs = BTreeMap<String, Option<Version>>;

pub(super) fn preview_environment() -> impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)> {
    std::env::vars_os().filter(|(name, _)| {
        let key = name.to_string_lossy().to_ascii_uppercase();
        !matches!(key.as_str(), "BASH_ENV" | "ENV" | "SHELLOPTS" | "BASHOPTS")
            && !["GIT_", "SSH_", "BASH_FUNC_", "LD_", "DYLD_"].iter().any(|prefix| key.starts_with(*prefix))
            && !["TOKEN", "PASSWORD", "SECRET", "API_KEY", "APIKEY", "PRIVATE_KEY", "CREDENTIAL", "AUTHORIZATION", "CONNECTION_STRING", "DATABASE_URL", "ACCESS_KEY"]
                .iter().any(|part| key.contains(*part))
    })
}

fn preview_listener(process: &managed_process::Process) -> Result<(String, u32)> {
    let listeners = process.listeners()?;
    let [(address, port, pid)] = listeners.as_slice() else { bail!("需要唯一且已确认的回环监听端口") };
    Ok((format!("http://{}", std::net::SocketAddr::new(*address, *port)), *pid))
}

fn same_listener(process: &managed_process::Process, service: &Value) -> bool {
    preview_listener(process).is_ok_and(|(url, pid)| service["url"] == url && service["listener"] == pid)
}

fn capture(root: &Path, names: impl Iterator<Item = String>) -> Result<Inputs> {
    let mut inputs = Inputs::new();
    let mut seen = BTreeSet::new();
    for name in names {
        ensure!(seen.insert(name.to_lowercase()) && inputs.len() < 2048, "检查范围重复或超限");
        let file = version(&confined(root, &name)?)?;
        inputs.insert(name, file);
    }
    ensure!(!inputs.is_empty(), "必须提供至少一个检查输入");
    Ok(inputs)
}

impl Snapshot {
    pub(super) fn check_receipts(&self, index: usize, args: &Value) -> Result<Inputs> {
        let mut seen = BTreeSet::new();
        let mut inputs = Inputs::new();
        let mut command_ids = BTreeSet::new();
        if let Some(references) = args.get("checks").filter(|value| !value.is_null()) {
            let references = references.as_array().context("checks 必须为数组")?;
            ensure!(references.len() <= 64, "命令超过 64 条");
            for reference in references {
                let id = reference.as_str().or_else(|| reference["id"].as_str()).context("检查必须引用命令 id")?;
                ensure!(command_ids.insert(id), "命令重复");
                let command = self.commands.iter().find(|row| row["id"] == id && row["worker"] == index + 1
                    && row["revision"] == self.revision && row["generation"] == self.generation)
                    .context("没有本人当前版本正常完成的命令")?;
                let exit_code = command["exit_code"].as_i64().context("命令缺少退出码")?;
                if let Some(passed) = reference.get("passed") {
                    ensure!(passed.as_bool() == Some(exit_code == 0), "检查通过状态与真实退出码不符");
                }
            }
        }
        if let Some(references) = args.get("shared_checks").filter(|value| !value.is_null()) {
            let references = references.as_array().context("shared_checks 必须为数组")?;
            ensure!(references.len() <= 64, "凭证超过 64 条");
            for reference in references {
                let id = reference.as_u64().filter(|id| *id > 0).context("无效凭证编号")?;
                ensure!(seen.insert(id), "凭证重复");
                let row = self.checks.iter().find(|row| row["id"] == id).context("没有匹配的共享检查")?;
                ensure!(row["revision"] == self.revision && row["generation"] == self.generation
                    && row["finished"] == true && row["reusable"] == true, "共享检查未通过、尚未结算或已失效");
                for (path, value) in serde_json::from_value::<Inputs>(row["inputs"].clone())? {
                    if let Some(other) = inputs.get(&path) { ensure!(other == &value, "检查引用了不同版本：{path}"); }
                    inputs.insert(path, value);
                }
            }
        }
        Ok(inputs)
    }
}

impl Run {
    pub(super) fn verify_checks(&self, state: &Snapshot, index: usize, args: &Value, root: &Path) -> Result<Inputs> {
        let inputs = state.check_receipts(index, args)?;
        for (path, expected) in &inputs {
            self.control.check(*self.deadline.lock())?;
            self.files.check(path)?;
            ensure!(version(&confined(root, path)?)? == *expected, "检查输入已改变：{path}");
        }
        Ok(inputs)
    }

    pub(super) fn check_command_paths(&self, index: usize, command: &str) -> Result<()> {
        // Catch literal cross-worktree references, not arbitrary paths computed by scripts.
        let normalize = |text: &str| text.replace('\\', "/").to_lowercase();
        let command = normalize(command);
        let references = |path: &Path| {
            let path = normalize(&path.to_string_lossy());
            let path = path.strip_prefix("//?/").unwrap_or(&path);
            command.match_indices(path).any(|(offset, _)| {
                command.get(offset + path.len()..).is_some_and(|tail| {
                    tail.is_empty() || tail.starts_with(['/', ' ', '\t', '\r', '\n', '\'', '"', ';', '|', ')'])
                })
            })
        };
        ensure!(!references(&self.root), "协作命令不能直接指向原项目");
        for other in 0..self.snapshot().members.len() {
            if other != index {
                ensure!(!references(&self.member_path(other)) && !command.contains(&format!("../worker-{other}")),
                    "协作命令不能直接访问其他成员的工作树");
            }
        }
        Ok(())
    }

    pub(super) fn refresh_services(&self, call: &Call, selected: Option<&str>) -> Result<()> {
        let processes = self.processes.lock();
        let snapshot = self.snapshot();
        ensure!(call.is_current(&snapshot), "服务请求已过期");
        let mut services = snapshot.services.clone();
        for (name, service) in &mut services {
            if selected.is_some_and(|selected| selected != name.as_str()) { continue; }
            let process = processes.get(name).context("未找到受管服务句柄")?;
            let inputs = serde_json::from_value::<Inputs>(service["inputs"].clone())?;
            let source = usize::try_from(service["source"].as_u64().context("源目录缺失")?)?.checked_sub(1).context("无效成员")?;
            let status = if !process.active()? {
                "stopped"
            } else if service["request"] != call.revision || capture(&self.member_path(source), inputs.keys().cloned())? != inputs {
                "stale"
            } else {
                continue;
            };
            service["state"] = json!(status);
            service["ready"] = json!(false);
            if !service["holder"].is_null() { service["invalidated_check"] = json!(true); }
        }
        if snapshot.services != services {
            self.change(|state| {
                ensure!(call.is_current(state) && state.services == snapshot.services, "服务状态已改变");
                state.services = services;
                Ok(())
            })?;
        }
        Ok(())
    }

    pub(super) fn check_or_service(&self, call: &Call, name: &str, args: &Value, key: String, fingerprint: String) -> Result<Value> {
        if matches!(name, "delm_check_begin" | "delm_check_finish") {
            let index = call.worker;
            let root = self.member_path(index);
            let validate = |state: &Snapshot| -> Result<()> {
                self.control.check(*self.deadline.lock())?;
                ensure!(call.is_current(state) && state.members.get(index).is_some_and(|member| member.outcome.is_none()), "检查所属轮次已失效");
                Ok(())
            };
            let snapshot = self.snapshot();
            validate(&snapshot)?;
            if let Some((original, result)) = snapshot.requests.get(&key) {
                ensure!(original == &fingerprint, "幂等键与原参数不符");
                return result.replay();
            }
            if name == "delm_check_begin" {
                let summary = text(args, "summary", 2048)?;
                let inputs = capture(&root, self.access_paths(name, args)?.into_iter())?;
                return self.change(|state| {
                    validate(state)?;
                    if let Some((original, result)) = state.requests.get(&key) {
                        ensure!(original == &fingerprint, "幂等键与原参数不符");
                        return result.replay();
                    }
                    let id = state.sequence;
                    state.checks.push(json!({"id":id,"worker":index+1,"turn":call.turn,"revision":call.revision,
                        "generation":call.generation,"inputs":inputs,"summary":summary,"finished":false,"reusable":false}));
                    state.record_response(call, key, fingerprint, json!({"snapshot_id":id,"request_revision":call.revision,"file_count":inputs.len()}))
                });
            }
            let check = snapshot.checks.iter().find(|row| row["id"] == args["snapshot_id"] && row["worker"] == index + 1
                && row["revision"] == call.revision && row["generation"] == call.generation).context("找不到本人当前版本的检查快照")?;
            let inputs = serde_json::from_value::<Inputs>(check["inputs"].clone())?;
            let unchanged = capture(&root, inputs.keys().cloned())? == inputs;
            return self.change(|state| {
                validate(state)?;
                if let Some((original, result)) = state.requests.get(&key) {
                    ensure!(original == &fingerprint, "幂等键与原参数不符");
                    return result.replay();
                }
                let command = state.commands.iter().find(|row| row["id"] == args["command_id"] && row["worker"] == index + 1
                    && row["revision"] == call.revision && row["generation"] == call.generation).context("找不到本人当前版本的完成命令")?.clone();
                let position = state.checks.iter().position(|row| row["id"] == args["snapshot_id"] && row["worker"] == index + 1
                    && row["revision"] == call.revision && row["generation"] == call.generation).context("检查快照已失效")?;
                let mut row = state.checks.remove(position);
                let started_after = command["started_after"].as_u64().context("命令缺少启动时序")?;
                ensure!(row["finished"] == false && row["id"].as_u64().is_some_and(|id| id <= started_after), "命令必须在快照之后开始且不能重复结算");
                // Receipt discovery is ordered by completion, not by the start of a possibly long check.
                let receipt_id = state.sequence;
                row["snapshot_id"] = args["snapshot_id"].clone();
                row["id"] = json!(receipt_id);
                let passed = command["exit_code"].as_i64().context("命令缺少退出码")? == 0;
                let reusable = unchanged && passed;
                row["command_id"] = command["id"].clone();
                row["command"] = command["command"].clone();
                row["started_after"] = json!(started_after);
                row["exit_code"] = command["exit_code"].clone();
                row["finished"] = json!(true);
                row["inputs_unchanged"] = json!(unchanged);
                row["passed"] = json!(passed);
                row["reusable"] = json!(reusable);
                state.checks.push(row);
                state.record_response(call, key, fingerprint, json!({"check_id":receipt_id,"receipt_id":receipt_id,"passed":passed,"reusable":reusable,"inputs_unchanged":unchanged}))
            });
        }
        ensure!(name == "delm_service", "未知预览操作");
        self.service(call, args, key, fingerprint)
    }

    fn service(&self, call: &Call, args: &Value, key: String, fingerprint: String) -> Result<Value> {
        let index = call.worker;
        let root = self.member_path(index);
        let validate = |state: &Snapshot| -> Result<()> {
            self.control.check(*self.deadline.lock())?;
            ensure!(call.is_current(state) && state.members.get(index).is_some_and(|member| member.outcome.is_none()), "服务所属轮次已失效");
            Ok(())
        };
        let mut processes = self.processes.lock();
        let snapshot = self.snapshot();
        validate(&snapshot)?;
        if let Some((original, result)) = snapshot.requests.get(&key) {
            ensure!(original == &fingerprint, "幂等键与原参数不符");
            return result.replay();
        }
        let invocation = format!("call:{}:{}:{}:{}", call.worker, call.generation, call.turn, call.call_id);
        let reserve = |state: &mut Snapshot| -> Result<()> {
            validate(state)?;
            ensure!(!state.requests.contains_key(&key) && !state.requests.contains_key(&invocation), "重复命令，等待原请求结算");
            state.requests.insert(invocation.clone(), (fingerprint.clone(), CachedResponse::default()));
            state.requests.insert(key.clone(), (fingerprint.clone(), CachedResponse::default()));
            Ok(())
        };
        let clear_reservation = |state: &mut Snapshot| {
            state.requests.remove(&key);
            state.requests.remove(&invocation);
            Ok(())
        };
        let record = |state: &mut Snapshot, result: Value| {
            state.record_response(call, key.clone(), fingerprint.clone(), result)
        };
        let service = text(args, "name", 80)?;
        ensure!(service.chars().all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')), "无效的服务名称");
        let action = text(args, "action", 32)?;
        if action == "claim" {
            let revision = text(args, "revision", 2048)?;
            let inputs = capture(&root, self.access_paths("delm_service", args)?.into_iter())?;
            if let Some(row) = snapshot.services.get(service) {
                let original = serde_json::from_value::<Inputs>(row["inputs"].clone())?;
                return self.change(|state| {
                    reserve(state)?;
                    record(state, json!({"claimed":false,"already_owned":row["owner"] == index+1,
                        "requested_revision_matches":row["revision"] == revision,"requested_inputs_match":inputs == original,"service":row}))
                });
            }
            ensure!(snapshot.services.len() < 16, "预览服务数量超限");
            let command = text(args, "command", 8192)?;
            let generation = Uuid::new_v4().to_string();
            let input_digest = digest(&serde_json::to_vec(&inputs)?);
            self.change(|state| {
                reserve(state)?;
                state.journal.push(json!({"service_start":service,"generation":generation,"worker":index+1,"call":call.call_id,"command":command,"cwd":root}));
                Ok(())
            })?;
            let process = match validate(&self.snapshot()).and_then(|()| managed_process::Process::spawn(&root, command)) {
                Ok(process) => process,
                Err(error) => {
                    self.change(clear_reservation)?;
                    return Err(error);
                }
            };
            let row = json!({"owner":index+1,"source":index+1,"generation":generation,"revision":revision,"request":call.revision,
                "launcher_pid":process.pid,"inputs":inputs,"input_digest":input_digest,"state":"starting","ready":false,"holder":null,"started":chrono::Utc::now().timestamp_millis()});
            let registration = self.change(|state| {
                validate(state)?;
                state.services.insert(service.into(), row.clone());
                record(state, json!({"claimed":true,"service":row}))
            });
            return match registration {
                Ok(result) => {
                    processes.insert(service.into(), Arc::new(process));
                    Ok(result)
                }
                Err(error) => {
                    process.stop().with_context(|| format!("预览登记失败且无法确认停止：{error:#}"))?;
                    self.change(clear_reservation)?;
                    Err(error)
                }
            };
        }
        let mut row = snapshot.services.get(service).context("服务不存在")?.clone();
        let process = processes.get(service).context("未找到受管服务句柄")?;
        ensure!(args["generation"] == row["generation"], "服务代次过期");
        if matches!(action, "ready" | "acquire_check") || !args["revision"].is_null() {
            ensure!(args["revision"] == row["revision"], "服务版本过期");
        }
        if action == "release" {
            ensure!(row["owner"] == index + 1 && row["holder"].is_null(), "只有所有者可停止空闲服务");
            self.change(reserve)?;
            if let Err(error) = process.stop() {
                self.change(clear_reservation)?;
                return Err(error);
            }
            processes.remove(service);
            return self.change(|state| {
                state.services.remove(service);
                record(state, json!({"released":true,"stopped":true}))
            });
        }
        let inputs = serde_json::from_value::<Inputs>(row["inputs"].clone())?;
        let source = usize::try_from(row["source"].as_u64().context("源目录缺失")?)?.checked_sub(1).context("无效成员")?;
        let matches_inputs = |worker| capture(&self.member_path(worker), inputs.keys().cloned()).is_ok_and(|current| current == inputs);
        if action == "release_check" {
            ensure!(row["holder"] == index + 1, "未持有检查权");
            let current = row["request"] == call.revision && row["ready"] == true
                && matches_inputs(source) && same_listener(process, &row);
            let valid = current && row["invalidated_check"] != true && (source == index || matches_inputs(index));
            row["holder"] = Value::Null;
            row["invalidated_check"] = json!(!valid);
            if !current {
                if row["state"] != "stopped" { row["state"] = json!("stale"); }
                row["ready"] = json!(false);
            }
            return self.change(|state| {
                reserve(state)?;
                state.services.insert(service.into(), row.clone());
                record(state, json!({"released":true,"check_valid":valid,"service":row}))
            });
        }
        ensure!(row["request"] == call.revision && matches!(row["state"].as_str(), Some("starting" | "ready")), "服务已过期，请先释放");
        ensure!(matches_inputs(source) && (source == index || matches_inputs(index)), "服务输入已改变或无法核对");
        let (endpoint, pid) = preview_listener(process)?;
        if row["ready"] == true { ensure!(row["url"] == endpoint && row["listener"] == pid, "监听进程已改变"); }
        match action {
            "ready" => {
                ensure!(row["owner"] == index + 1 && row["holder"].is_null() && (args["url"].is_null() || args["url"] == endpoint)
                    && (args["pid"].is_null() || args["pid"] == pid), "监听地址、进程或所有者不符");
                row["state"] = json!("ready");
                row["ready"] = json!(true);
                row["url"] = json!(endpoint);
                row["listener"] = json!(pid);
            }
            "acquire_check" => {
                ensure!(row["ready"] == true && (row["holder"].is_null() || row["holder"] == index + 1), "尚未就绪或已被占用");
                row["holder"] = json!(index+1);
                row["invalidated_check"] = json!(false);
            }
            _ => bail!("不支持的服务操作"),
        }
        self.change(|state| {
            reserve(state)?;
            state.services.insert(service.into(), row.clone());
            record(state, json!({"service":row}))
        })
    }

    pub(super) fn release_member_services(&self, index: usize, leaving: bool) -> Result<()> {
        {
            let mut processes = self.processes.lock();
            let snapshot = self.snapshot();
            if snapshot.services.is_empty() { return Ok(()); }
            let mut services = snapshot.services.clone();
            let mut stopped = Vec::new();
            for (name, service) in &mut services {
                if service["holder"] == index + 1 { service["holder"] = Value::Null; }
                if !leaving || service["owner"] != index + 1 { continue; }
                let process = processes.get(name).context("缺少服务句柄")?;
                let inputs = serde_json::from_value::<Inputs>(service["inputs"].clone())?;
                let replacement = snapshot.members.iter().enumerate().find(|(other, member)| {
                    *other != index && member.acknowledged == snapshot.revision
                        && member.outcome.as_ref().is_none_or(|row| row["outcome"] != "blocked")
                        && capture(&self.member_path(*other), inputs.keys().cloned()).is_ok_and(|current| current == inputs)
                });
                if let Some((other, _)) = replacement && service["ready"] == true && same_listener(process, service) {
                    service["owner"] = json!(other+1);
                    service["generation"] = json!(Uuid::new_v4().to_string());
                    service["holder"] = Value::Null;
                } else {
                    process.stop()?;
                    stopped.push(name.clone());
                }
            }
            for name in stopped { processes.remove(&name); services.remove(&name); }
            self.change(|state| {
                ensure!(state.services == snapshot.services, "服务所有权已变化");
                state.services = services;
                Ok(())
            })?;
        }
        Ok(())
    }

    pub fn stop_processes(&self) -> Result<()> {
        {
            let mut processes = self.processes.lock();
            for process in processes.values() { process.stop()?; }
            processes.clear();
        }
        if !self.snapshot().services.is_empty() {
            self.change(|state| {
                state.services.clear();
                state.journal.push(json!({"services_stopped":state.sequence}));
                Ok(())
            })?;
        }
        Ok(())
    }
}
