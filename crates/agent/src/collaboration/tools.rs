use super::*;
use crate::{AgentTool, Thread, ToolCallEventStream, ToolInput};
use agent_client_protocol::v2::schema::ToolKind;
use gpui::{App, AppContext as _, SharedString, Task};
use schemars::JsonSchema;
use futures::channel::oneshot;
use util::paths::SanitizedPath;

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DispatchInput {}

pub type ReportSender = oneshot::Sender<Result<Handoff, String>>;

#[derive(Clone)]
pub struct Dispatch {
    count: usize,
    pub(crate) mode: CollaborationMode,
    pub(crate) model: acp_thread::AgentModelId,
    pub(crate) retry_of: Option<agent_client_protocol::v2::schema::MessageId>,
    pub(crate) control: Control,
    pub(crate) scope: Option<(PathBuf, FilePolicy)>,
    sender: Arc<Mutex<Option<oneshot::Sender<ReportSender>>>>,
}

impl Dispatch {
    pub fn new(
        count: usize,
        model: acp_thread::AgentModelId,
        retry_of: Option<agent_client_protocol::v2::schema::MessageId>,
        control: Control,
        root: PathBuf,
        files: FilePolicy,
    ) -> (Self, oneshot::Receiver<ReportSender>) {
        let (sender, receiver) = oneshot::channel();
        let mode = files.mode();
        let scope = (mode == CollaborationMode::Deliver).then_some((root, files));
        (Self { count, mode, model, retry_of, control, scope, sender: Arc::new(Mutex::new(Some(sender))) }, receiver)
    }

    pub(crate) fn summary(model: acp_thread::AgentModelId, output: Option<&Value>) -> Result<Self> {
        let mode = output.and_then(|value| value.get("mode"))
            .map(CollaborationMode::deserialize).transpose()?.unwrap_or_default();
        Ok(Self {
            count: 0, mode, model, retry_of: None, control: Control::default(), scope: None,
            sender: Arc::new(Mutex::new(None)),
        })
    }

    pub(crate) fn pending(&self) -> bool {
        !self.control.stopped() && self.sender.lock().is_some()
    }

    pub(crate) fn is_report(name: &str) -> bool {
        // Older conversations stored the report on the parent planning call.
        matches!(name, Self::NAME | "delm_dispatch")
    }
}

impl AgentTool for Dispatch {
    type Input = DispatchInput;
    type Output = DispatchOutput;
    const NAME: &'static str = "delm_collaborate";

    fn description() -> SharedString {
        "Start the team with a shared goal. Peers claim their own tasks. Wait for the delivery report.".into()
    }

    fn kind() -> ToolKind { ToolKind::Other }
    fn allow_in_restricted_mode() -> bool { false }
    fn initial_title(&self, _: Result<DispatchInput, Value>, _: &mut App) -> SharedString {
        format!("并行协作 · {} 位成员", self.count).into()
    }

    fn retains_raw_output_in_ui() -> bool { false }

    fn run(self: Arc<Self>, input: ToolInput<DispatchInput>, events: ToolCallEventStream, cx: &mut App) -> Task<Result<DispatchOutput, DispatchOutput>> {
        cx.spawn(async move |_| {
            input.recv().await.map_err(|error| DispatchOutput::Error(error.to_string()))?;
            if events.was_cancelled_by_user() || self.control.stopped() {
                return Err(DispatchOutput::Error("协作已停止".into()));
            }
            let sender = self.sender.lock().take().ok_or_else(|| DispatchOutput::Error("本轮协作已启动".into()))?;
            let (reply, result) = oneshot::channel();
            sender.send(reply).map_err(|_| DispatchOutput::Error("协作会话已关闭".into()))?;
            result.await.map_err(|_| DispatchOutput::Error("协作执行已中断".into()))?
                .map(DispatchOutput::Report).map_err(DispatchOutput::Error)
        })
    }
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum TaskKind { Implementation, Verification, Integration }

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum WorkerState { Working, Waiting, Blocked }

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Outcome { Complete, Partial, Waiting, Blocked }

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Collection { Tasks, Publications, Findings, Checks, History }

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum FindingKind { Finding, Decision, Rejected, Unresolved }

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Owner { #[serde(rename = "self")] Current, Peer }

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum TaskState { Available, Claimed, Done }

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ServiceAction { List, Claim, Ready, AcquireCheck, ReleaseCheck, Release }

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Work {
    title: String,
    description: String,
    kind: Option<TaskKind>,
    interface: Option<String>,
    dependencies: Option<Vec<u64>>,
    earliest_contribution: Option<String>,
    done_when: Option<String>,
}

#[derive(Clone)]
pub(crate) struct Binding {
    run: std::sync::Weak<Run>,
    worker: usize,
    analysis: bool,
    tool_ids: Arc<Mutex<BTreeSet<String>>>,
    project: gpui::WeakEntity<project::Project>,
    pub(crate) owner: gpui::WeakEntity<Thread>,
}

pub(crate) struct CommandStart {
    run: Arc<Run>,
    call: super::board::Call,
    started_after: u64,
    command: String,
}

impl CommandStart {
    pub(crate) fn finish(self, exit_code: i64) -> Result<()> {
        let call = self.call;
        self.run.change(|state| {
            ensure!(!self.run.control.stopped() && call.is_current(state)
                && state.members.get(call.worker).is_some_and(|member| member.outcome.is_none()), "命令所属轮次已失效");
            ensure!(!state.commands.iter().any(|row| row["id"] == call.call_id && row["worker"] == call.worker + 1), "命令编号重复");
            state.commands.push(serde_json::json!({"id":call.call_id,"worker":call.worker+1,"revision":call.revision,
                "generation":call.generation,"turn":call.turn,"command":self.command,"started_after":self.started_after,"exit_code":exit_code}));
            Ok(())
        })
    }
}

#[derive(Clone)]
pub(crate) struct MemberFiles {
    run: std::sync::Weak<Run>,
    worker: usize,
}

impl MemberFiles {
    fn run(&self) -> Result<Arc<Run>> {
        self.run.upgrade().context("协作已关闭")
    }

    pub(crate) fn check(&self, relative: &str, absolute: &Path) -> Result<()> {
        let run = self.run()?;
        run.verified_baseline()?;
        let root = run.member_path(self.worker);
        let expected = if relative.is_empty() { root } else { run.files.checked_path(&root, relative)? };
        ensure!(SanitizedPath::new(&expected) == SanitizedPath::new(absolute), "协作访问目标不属于当前成员");
        Ok(())
    }

    fn relative_path(&self, path: &Path) -> Result<String> {
        let root = self.run()?.member_path(self.worker);
        let relative = SanitizedPath::new(path).strip_prefix(SanitizedPath::new(&root))
            .context("路径不属于当前协作成员")?;
        Ok(relative.to_str().context("成员路径无法编码")?.replace(std::path::MAIN_SEPARATOR, "/"))
    }

    fn write_path(&self, relative: &str) -> Result<PathBuf> {
        let run = self.run()?;
        let base = run.verified_baseline()?;
        let path = run.files.checked_path(&run.member_path(self.worker), relative)?;
        workspace::check_nested_write(&base.nested_repositories, relative)?;
        if !base.includes(relative, path.is_dir())? {
            ensure!(!path.try_exists()? && !relative.split('/').any(workspace::dependency_directory),
                "忽略项只允许新建非依赖产物，交付时请显式声明：{relative}");
        }
        Ok(path)
    }

    pub(crate) fn search(&self, root: &Path) -> Result<MemberSearch> {
        let run = self.run()?;
        let base = run.verified_baseline()?;
        let member_root = run.member_path(self.worker);
        ensure!(SanitizedPath::new(&member_root) == SanitizedPath::new(root), "搜索根与成员不符");
        Ok(MemberSearch { run, base, root: member_root, environments: BTreeMap::new() })
    }
}

pub(crate) async fn validate_write(
    events: &ToolCallEventStream,
    root: PathBuf,
    path: &project::ProjectPath,
    target: &Path,
    cx: &mut gpui::AsyncApp,
) -> Result<(), String> {
    let member = events.isolated_member().map(Binding::files);
    let relative = path.path.clone();
    let target = target.to_owned();
    // The permission prompt may have been open while the worktree or a path component changed.
    cx.background_spawn(async move {
        let relative = relative.as_unix_str();
        let expected = match member {
            Some(member) => member.write_path(relative)?,
            None => workspace::write_path(&root, relative)?,
        };
        ensure!(SanitizedPath::new(&expected) == SanitizedPath::new(&target), "实际写入路径与工作树不一致");
        anyhow::Ok(())
    }).await.map_err(|error| error.to_string())
}

pub(crate) struct MemberSearch {
    run: Arc<Run>,
    base: Arc<workspace::Baseline>,
    root: PathBuf,
    environments: BTreeMap<String, bool>,
}

impl MemberSearch {
    pub(crate) fn allows(&mut self, name: &str, directory: bool) -> Result<bool> {
        ensure!(!self.run.control.stopped(), "协作已停止");
        if self.run.files.check(name).is_err() || !self.base.includes(name, directory)? { return Ok(false); }
        let path = workspace::confined(&self.root, name)?;
        if !path.try_exists()? || path.is_dir() != directory { return Ok(false); }
        // Scoped searches don't walk the ancestors where a virtual environment is identified.
        for end in name.match_indices('/').map(|(end, _)| end).chain(directory.then_some(name.len())) {
            let parent = &name[..end];
            let environment = if let Some(known) = self.environments.get(parent) {
                *known
            } else {
                let found = candidate::python_environment(&self.root, parent, &self.base, &self.run.files)?;
                self.environments.insert(parent.to_owned(), found);
                found
            };
            if environment { return Ok(false); }
        }
        Ok(true)
    }

    pub(crate) fn inventory(mut self, scope: &tgrep::SearchScope, cancel: &AtomicBool) -> Result<Vec<String>> {
        ensure!(!cancel.load(Ordering::Relaxed), "搜索已取消");
        let directory = match scope {
            tgrep::SearchScope::File(name) => {
                return Ok(if self.allows(name, false)? { vec![name.clone()] } else { Vec::new() });
            }
            tgrep::SearchScope::Directory(name) => {
                if !self.allows(name, true)? { return Ok(Vec::new()); }
                self.root.join(name)
            }
            tgrep::SearchScope::Root => self.root.clone(),
        };
        let contents = self.run.enumerate_member(&self.root, &directory, &self.base, false, &|| {
            ensure!(!cancel.load(Ordering::Relaxed) && !self.run.control.stopped(), "搜索已取消");
            Ok(())
        })?;
        Ok(contents.names.into_iter().collect())
    }
}

pub(super) fn analysis_tool(name: &str) -> bool {
    matches!(name, "delm_status" | "delm_list" | "delm_expand" | "delm_task_create" | "delm_task_claim"
        | "delm_task_update" | "delm_task_split" | "delm_task_release" | "delm_task_finish"
        | "delm_note" | "delm_publish" | "delm_apply" | "delm_lock" | "delm_complete")
}

impl Binding {
    pub(crate) fn is_isolated(&self) -> bool {
        !self.analysis
    }

    pub(crate) fn allows_builtin(name: &str) -> bool {
        !matches!(name, crate::CreatePlanTool::NAME | crate::UpdateTodosTool::NAME | crate::SpawnAgentTool::NAME)
    }

    pub(crate) fn turn_declared(&self) -> bool {
        self.run.upgrade().is_some_and(|run| {
            let state = run.snapshot();
            state.members.get(self.worker).is_some_and(|member| {
                member.active && member.acknowledged == state.revision && member.outcome.is_some()
            })
        })
    }

    pub(crate) fn files(&self) -> MemberFiles { MemberFiles { run: self.run.clone(), worker: self.worker } }

    pub(crate) fn allows_listing(&self, relative: &str) -> bool {
        self.analysis || self.run.upgrade().is_some_and(|run| run.files.check(relative).is_ok())
    }

    pub(crate) fn validate(&self, name: &str, cx: &App) -> Result<()> {
        let run = self.run.upgrade().context("协作已关闭")?;
        run.bind_call(self.worker, String::new())?;
        let owner = self.owner.upgrade().context("主会话已关闭")?;
        run.validate_owner(owner.read(cx), cx)?;
        let project = self.project.upgrade().context("成员项目已关闭")?;
        run.validate_member_project(project.read(cx), self.worker, cx)?;
        ensure!(Self::allows_builtin(name), "协作成员不能使用 {name}");
        if self.analysis && name.starts_with("delm_") {
            ensure!(analysis_tool(name), "共享协作不支持此看板操作");
        }
        if matches!(name, "delm_apply" | "delm_publish" | "delm_complete" | "delm_check_begin") {
            ensure!(!project.read(cx).opened_buffers(cx).iter().any(|buffer| buffer.read(cx).is_dirty()), "成员工作树仍有未保存的编辑");
        }
        if !name.starts_with("delm_") {
            ensure!(run.snapshot().members.get(self.worker).is_some_and(|member| member.outcome.is_none()), "成员已提交本轮声明");
        }
        Ok(())
    }

    pub(crate) async fn authorize_rename(
        &self,
        paths: Vec<PathBuf>,
        thread: &gpui::WeakEntity<Thread>,
        events: &ToolCallEventStream,
        cx: &mut gpui::AsyncApp,
    ) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let files = self.is_isolated().then(|| self.files());
        let (names, inputs) = if let Some(files) = &files {
            let run = files.run()?;
            let names = paths.iter().map(|path| files.relative_path(path)).collect::<Result<Vec<_>>>()?;
            let inputs = names.iter().flat_map(|name| run.files.permission_paths(name)).collect::<Vec<_>>();
            (names, inputs)
        } else {
            let names = paths.iter().map(|path| path.to_string_lossy().into_owned()).collect::<Vec<_>>();
            (names.clone(), names)
        };
        for operation in ["rename_symbol", "edit_file"] {
            let authorization = cx.update(|cx| -> Result<_> {
                use settings::Settings as _;
                let settings = agent_settings::AgentSettings::get_global(cx);
                ensure!(settings.profiles.iter().any(|(id, profile)| {
                    id.as_str() == agent_settings::builtin_profiles::WRITE && profile.is_tool_enabled(operation)
                }), "当前配置不允许 {operation}");
                if self.analysis && operation == "edit_file" {
                    return Ok(None);
                }
                if operation == "rename_symbol" && !settings.tool_permissions.tools.contains_key(operation) {
                    return Ok(None);
                }
                let permission = crate::ToolPermissionContext::new(operation, inputs.clone());
                Ok(Some(events.authorize(format!("协作重命名将修改：{}", names.join(", ")), permission, cx)))
            })?;
            if let Some(authorization) = authorization {
                authorization.await?;
            }
        }
        if let Some(files) = files {
            cx.background_spawn(async move {
                for name in names {
                    files.write_path(&name)?;
                }
                anyhow::Ok(())
            }).await?;
        } else {
            for path in paths {
                cx.update(|cx| crate::authorize_file_edit("edit_file", &path, thread, events, cx)).await?;
            }
        }
        ensure!(!events.was_cancelled_by_user(), "重命名已取消");
        cx.update(|cx| self.validate("rename_symbol", cx))
    }

    pub(crate) fn validate_terminal(&self, cwd: Option<&Path>, command: &str, cx: &App) -> Result<()> {
        self.validate("terminal", cx)?;
        if self.analysis { return Ok(()); }
        let directory = cwd.context("协作命令缺少工作目录")?;
        let files = self.files();
        files.check(&files.relative_path(directory)?, directory)?;
        files.run()?.check_command_paths(self.worker, command)
    }

    pub(crate) fn start_command(&self, id: String, command: String) -> Result<CommandStart> {
        let run = self.run.upgrade().context("协作已关闭")?;
        let call = run.bind_call(self.worker, id)?;
        // Only snapshots already committed before terminal creation can attest this command.
        let state = run.snapshot();
        ensure!(call.is_current(&state) && state.members.get(call.worker).is_some_and(|member| member.outcome.is_none()), "命令所属轮次已失效");
        Ok(CommandStart { run, call, started_after: state.sequence, command })
    }

    pub(crate) fn observe_tool_id(&self, id: String) {
        self.tool_ids.lock().insert(id);
    }

    fn complete_command_id(&self, value: &mut Value) {
        let Some(prefix) = value.as_str() else { return };
        if prefix.len() < 8 { return; }
        // An exact non-terminal ID must never turn into evidence for a longer terminal ID.
        let ids = self.tool_ids.lock();
        if ids.contains(prefix) { return; }
        let mut matches = ids.iter().filter(|id| id.starts_with(prefix));
        if let Some(id) = matches.next() && matches.next().is_none() {
            *value = Value::String(id.clone());
        }
    }

    pub(crate) fn validate_mcp(&self, name: &str, input: &Value, cx: &App) -> Result<()> {
        self.validate(name, cx)?;
        if self.analysis { return Ok(()); }
        let run = self.files().run()?;
        let mut pending = vec![input];
        while let Some(value) = pending.pop() {
            match value {
                Value::String(text) => run.check_command_paths(self.worker, text)?,
                Value::Array(items) => pending.extend(items),
                Value::Object(fields) => pending.extend(fields.values()),
                _ => {}
            }
        }
        Ok(())
    }

    pub(crate) fn validate_request(&self, thread: &Thread, cx: &App) -> Result<()> {
        let run = self.run.upgrade().context("协作已关闭")?;
        let owner = self.owner.upgrade().context("主会话已关闭")?;
        run.validate_owner(owner.read(cx), cx)?;
        let state = run.snapshot();
        let member = state.members.get(self.worker).context("未知协作成员")?;
        ensure!(state.phase == Phase::Running && member.active, "成员轮次已结束");
        let model = thread.model().context("协作模型不可用")?;
        if thread.is_context_search() {
            let search = crate::LowCostCodeSearchTool::model(cx).context("低成本代码检索已关闭")?;
            ensure!(crate::LanguageModels::model_id(model) == crate::LanguageModels::model_id(&search), "检索模型已改变");
        } else {
            ensure!(crate::LanguageModels::model_id(model).as_str() == member.model.as_str(), "协作模型已改变，请重新确认接收者");
        }
        Ok(())
    }

    async fn invoke(self, name: &'static str, mut args: Value, events: ToolCallEventStream, cx: &mut gpui::AsyncApp) -> Result<String> {
        if let Some(map) = args.as_object_mut() { map.retain(|_, value| !value.is_null()); }
        if name == "delm_check_finish" {
            self.complete_command_id(&mut args["command_id"]);
        } else if name == "delm_complete" && let Some(checks) = args.get_mut("checks").and_then(Value::as_array_mut) {
            for check in checks { self.complete_command_id(check); }
        }
        let run = self.run.upgrade().context("协作已关闭")?;
        let mut bound = run.bind_call(self.worker, events.tool_call_id().0.to_string())?;
        if name == "delm_service" && args["action"] == "claim" {
            ensure!(managed_process::available(), "受管预览需要 Windows 的 PowerShell 7 或 Unix 的系统 lsof");
        }
        let mut paths = run.access_paths(name, &args)?;
        if name == "delm_complete" {
            paths.extend(run.snapshot().check_receipts(self.worker, &args)?.into_keys());
        }
        if !paths.is_empty() {
            let mut permissions = BTreeMap::new();
            if name == "delm_apply" {
                let current = run.clone();
                let request = args.clone();
                let index = self.worker;
                bound.operations = cx.background_spawn(async move { current.import_operations(index, &request) }).await?;
                for (path, operation) in &bound.operations {
                    permissions.entry(*operation).or_insert_with(Vec::new).push(path.clone());
                }
            }
            permissions.insert("read_file", paths);
            for (operation, paths) in permissions {
                let inputs = paths.iter().flat_map(|path| run.files.permission_paths(path)).collect();
                let permission = crate::ToolPermissionContext::new(operation, inputs);
                cx.update(|cx| -> Result<_> {
                    use settings::Settings as _;
                    let settings = agent_settings::AgentSettings::get_global(cx);
                    ensure!(settings.profiles.iter().any(|(id, profile)| id.as_str() == agent_settings::builtin_profiles::WRITE && profile.is_tool_enabled(operation)), "当前配置不允许 {operation}");
                    Ok(events.authorize(format!("{name} · {operation}：{}", paths.join(", ")), permission, cx))
                })?.await?;
            }
        }
        if self.is_isolated() && let Some(command) = args["command"].as_str() {
            use settings::Settings as _;
            run.check_command_paths(self.worker, command)?;
            let permission = crate::ToolPermissionContext::new("terminal", vec![command.to_owned()]);
            cx.update(|cx| -> Result<_> {
                let settings = agent_settings::AgentSettings::get_global(cx);
                ensure!(settings.profiles.iter().any(|(profile, value)| profile.0.as_ref() == agent_settings::builtin_profiles::WRITE && value.is_tool_enabled("terminal")), "当前配置不允许终端");
                Ok(events.authorize(format!("协作成员请求执行：{command}"), permission, cx))
            })?.await?;
        }
        cx.update(|cx| self.validate(name, cx))?;
        ensure!(!events.was_cancelled_by_user(), "操作已取消");
        let worker = self.worker;
        cx.background_spawn(async move {
            let mut response = run.call(bound, name, args).await?;
            let board = response.as_object_mut().and_then(|value| value.remove("board"));
            if run.mode() == CollaborationMode::Investigate {
                return Ok(serde_json::to_string(&serde_json::json!({"result":response,"board":board}))?);
            }
            let snapshot = run.snapshot();
            let recent_commands = snapshot.commands.iter().rev().filter(|command| {
                command["worker"] == worker + 1 && command["revision"] == snapshot.revision
                    && command["generation"] == snapshot.generation
            }).map(|command| serde_json::json!({
                "id":command["id"], "command":command["command"], "completion":{"exit_code":command["exit_code"]},
            })).collect::<Vec<_>>();
            Ok(serde_json::to_string(&serde_json::json!({"result":response,"board":board,"recent_commands":recent_commands}))?)
        }).await
    }
}

macro_rules! tool {
    ($tool:ident, $input:ident, $name:literal, $description:literal, { $($field:ident: $ty:ty),* $(,)? }) => {
        #[derive(Serialize, Deserialize, JsonSchema)]
        #[serde(deny_unknown_fields)]
        struct $input { $($field: $ty),* }
        struct $tool(Binding);
        impl AgentTool for $tool {
            type Input = $input;
            type Output = String;
            const NAME: &'static str = $name;
            fn description() -> SharedString { $description.into() }
            fn kind() -> ToolKind { ToolKind::Other }
            fn allow_in_restricted_mode() -> bool { false }
            fn initial_title(&self, _: Result<$input, Value>, _: &mut App) -> SharedString { $name.into() }
            fn run(self: Arc<Self>, input: ToolInput<$input>, events: ToolCallEventStream, cx: &mut App) -> Task<Result<String, String>> {
                cx.spawn(async move |cx| {
                    let input = input.recv().await.map_err(|error| error.to_string())?;
                    let args = serde_json::to_value(input).map_err(|error| error.to_string())?;
                    self.0.clone().invoke(Self::NAME, args, events, cx).await.map_err(|error| format!("{error:#}"))
                })
            }
        }
    };
}

tool!(Status, StatusInput, "delm_status", "Use {} to read the compact board, including collection totals. Optionally share a discovery via finding with finding_kind (finding, decision, rejected, unresolved), or update your state (working, waiting, blocked), summary or dependency. Waiting requires a concrete dependency. A unique idempotency_key is required to append a finding and optional for status-only updates. Without a key, only replays of the same tool call are deduplicated.", {
    idempotency_key: Option<String>, state: Option<WorkerState>, summary: Option<String>, finding: Option<String>, finding_kind: Option<FindingKind>, dependency: Option<String>
});
tool!(List, ListInput, "delm_list", "Discover up to 24 tasks, findings, publications or checks by stable ID, or read prior rounds via collection=history (newest first, read-only history_ref). Use next_cursor to continue; restart after a revision or filtered ownership change. Only tasks support owner=self/peer and task_state=available/claimed/done filters.", {
    collection: Collection, cursor: Option<String>, limit: Option<usize>, owner: Option<Owner>, task_state: Option<TaskState>
});
tool!(Expand, ExpandInput, "delm_expand", "Pass exactly one task_id, publication_id, finding_id, check_id or read-only history_ref for details. For publication files select paths and use offset and max_bytes to read in chunks.", {
    task_id: Option<u64>, publication_id: Option<u64>, finding_id: Option<u64>, check_id: Option<u64>, history_ref: Option<String>, paths: Option<Vec<String>>, offset: Option<u64>, max_bytes: Option<usize>
});
tool!(Create, CreateInput, "delm_task_create", "Expose a useful independent contribution. UTF-8 byte limits: title 256; description/interface 2048 each; earliest_contribution/done_when 1024 each. Dependencies must be existing publication_id values, never task numbers. Use implementation for work, integration for temporary ownership of assembly, or verification for a scoped check; one integration task may be claimed at a time.", {
    idempotency_key: String, title: String, description: String, kind: Option<TaskKind>, interface: Option<String>, dependencies: Option<Vec<u64>>, earliest_contribution: Option<String>, done_when: Option<String>
});
tool!(Claim, ClaimInput, "delm_task_claim", "Claim by task_id, not task_number. Only one integration claim may be active. On conflict choose other ready work from the board. Use delm_expand for handoffs and the latest version as expected_version on subsequent changes.", {idempotency_key: String, task_id: u64});
tool!(Update, UpdateInput, "delm_task_update", "Update the scope, interface and acceptance criteria of a task you own.", {
    idempotency_key: String, task_id: u64, expected_version: u64, title: Option<String>, description: Option<String>, interface: Option<String>, dependencies: Option<Vec<u64>>, earliest_contribution: Option<String>, done_when: Option<String>
});
tool!(Split, SplitInput, "delm_task_split", "Keep a smaller scope for yourself and post 1–16 independent tasks in one atomic operation.", {
    idempotency_key: String, task_id: u64, expected_version: u64, remaining: Work, tasks: Vec<Work>
});
tool!(Release, ReleaseInput, "delm_task_release", "Release a task with a handoff summary and a checkpoint you published.", {
    idempotency_key: String, task_id: u64, expected_version: u64, summary: String, publication_id: Option<u64>
});
tool!(Finish, FinishInput, "delm_task_finish", "Finish your claimed contribution using its current version.", {
    idempotency_key: String, task_id: u64, expected_version: u64, summary: String
});
tool!(Publish, PublishInput, "delm_publish", "Publish a snapshot of files or deletions at relative paths. Share useful partial work early; paths may be empty for an interface or finding.", {
    idempotency_key: String, summary: String, paths: Vec<String>, dependencies: Option<Vec<u64>>, interfaces: Option<String>, unfinished: Option<String>, large_artifact: Option<bool>, checks: Option<Vec<Value>>
});
tool!(Apply, ApplyInput, "delm_apply", "Import selected files from a publication. Conflicts with unpublished local edits prevent overwrites.", {
    idempotency_key: String, publication_id: u64, paths: Option<Vec<String>>
});
tool!(CheckBegin, BeginInput, "delm_check_begin", "Capture explicit input file versions before running a native terminal command you intend to share. This scope does not attest undeclared inputs or external state.", {idempotency_key: String, summary: String, paths: Vec<String>});
tool!(CheckFinish, EndInput, "delm_check_finish", "Finalize your recorded command execution. Only reusable=true permits reuse. Peers can inspect and cite the returned check_id.", {idempotency_key: String, snapshot_id: u64, command_id: String});
tool!(Service, ServiceInput, "delm_service", "Manage a shared preview with list, claim, ready, acquire_check, release_check or release. With authorization, claim with name, revision, input paths and a command binding to 127.0.0.1 on port 0. The runtime starts it once. Use the returned generation and revision for later operations. A release_check result with check_valid=false invalidates that check. The owner releases the idle service to stop it.", {
    action: ServiceAction, name: Option<String>, paths: Option<Vec<String>>, generation: Option<String>, revision: Option<String>, url: Option<String>, pid: Option<u32>, command: Option<String>, idempotency_key: Option<String>
});
tool!(Complete, CompleteInput, "delm_complete", "Declare the whole-request outcome using the current request_revision. checks references your native command IDs or {id, passed}; shared_checks references reusable receipt IDs whose inputs match. artifacts names requested outputs; use [] for source-only work. Waiting names task:<id> or worker:<number>. Then end your turn.", {
    idempotency_key: String, expected_revision: u64, outcome: Outcome, summary: String, dependency: Option<String>, checks: Option<Vec<Value>>, shared_checks: Option<Vec<u64>>, artifacts: Option<Vec<String>>
});

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Severity { Critical, High, Medium, Low, Info }

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum AnalysisOutcome { Complete, BranchDone, Partial, Waiting, Blocked }

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum AnalysisCollection { Tasks, Publications, Findings, Citations, History }

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum LockAction { List, Acquire, Release }

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct CitationInput {
    pub task_id: Option<u64>,
    pub sources: Vec<u64>,
    pub assessment: Assessment,
    pub summary: String,
}

tool!(AnalysisStatus, AnalysisStatusInput, "delm_status", "Read the board with {}. Share a finding with optional topic, severity and evidence_ref (finding:ID or pub:ID). To assess earlier findings, give citation.sources and a brief reason. Findings and citations need an idempotency_key.", {
    idempotency_key: Option<String>, state: Option<WorkerState>, summary: Option<String>, dependency: Option<String>,
    finding: Option<String>, finding_kind: Option<FindingKind>, topic: Option<String>, severity: Option<Severity>,
    evidence_ref: Option<String>, citation: Option<CitationInput>
});
tool!(AnalysisList, AnalysisListInput, "delm_list", "Page through board records or history. Use owner/task_state for tasks, topic/finding_kind for findings. Continue with next_cursor and the same filters.", {
    collection: AnalysisCollection, cursor: Option<String>, limit: Option<usize>, owner: Option<Owner>,
    task_state: Option<TaskState>, topic: Option<String>, finding_kind: Option<FindingKind>
});
tool!(AnalysisExpand, AnalysisExpandInput, "delm_expand", "Read one task, published note bundle, finding or previous round note.", {
    task_id: Option<u64>, publication_id: Option<u64>, finding_id: Option<u64>, history_ref: Option<String>
});
tool!(Note, NoteInput, "delm_note", "List your private notes with {}, read by name, or save/replace one with name, text and idempotency_key. Up to 32 notes of 8192 UTF-8 bytes each. Names are not paths.", {
    name: Option<String>, text: Option<String>, idempotency_key: Option<String>
});
tool!(PublishNotes, PublishNotesInput, "delm_publish", "Share a snapshot of 1–4 of your private text notes. paths contains exact note names, never file paths.", {
    idempotency_key: String, summary: String, paths: Vec<String>
});
tool!(ApplyNotes, ApplyNotesInput, "delm_apply", "Copy published notes into your notebook. Different content under the same name is never overwritten.", {
    idempotency_key: String, publication_id: u64
});
tool!(Lock, LockInput, "delm_lock", "Coordinate use of a shared file, stateful tool or report section within this run. Use a common resource name (a-z, digits, ._:-). Release promptly. This advisory lock does not enforce access or grant permissions.", {
    action: LockAction, resource: Option<String>, reason: Option<String>, idempotency_key: Option<String>
});
tool!(AnalysisComplete, AnalysisCompleteInput, "delm_complete", "End this turn. Use branch_done for your completed branch. Waiting dependencies: task:ID, worker:N, finding:ID, lock:name. Only the reporter submits complete. artifacts lists private note names to include in the report.", {
    idempotency_key: String, expected_revision: u64, outcome: AnalysisOutcome, summary: String,
    dependency: Option<String>, artifacts: Option<Vec<String>>
});

pub(super) fn install(thread: &mut Thread, owner: gpui::WeakEntity<Thread>, run: Arc<Run>, worker: usize, allowed: &mut Vec<SharedString>) {
    let analysis = run.mode() == CollaborationMode::Investigate;
    let binding = Binding { run: Arc::downgrade(&run), worker, analysis, owner, project: thread.project().downgrade(), tool_ids: Default::default() };
    thread.collaboration = Some(binding.clone());
    macro_rules! add {
        ($($tool:ident),*) => {$(
            allowed.push($tool::NAME.into());
            thread.add_tool($tool(binding.clone()));
        )*};
    }
    if analysis {
        add!(AnalysisStatus, AnalysisList, AnalysisExpand, Create, Claim, Update, Split, Release, Finish,
            Note, PublishNotes, ApplyNotes, Lock, AnalysisComplete);
    } else {
        add!(Status, List, Expand, Create, Claim, Update, Split, Release, Finish, Publish, Apply, CheckBegin, CheckFinish, Service, Complete);
    }
}
