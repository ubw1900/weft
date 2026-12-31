mod board;
mod candidate;
mod checks;
mod continuation;
mod delivery;
mod exchange;
mod handoff;
mod locations;
#[cfg(windows)]
mod managed_process;
#[cfg(unix)]
mod managed_process_unix;
#[cfg(unix)]
use managed_process_unix as managed_process;
mod recovery;
mod review;
mod scheduler;
mod sessions;
mod tools;
mod workspace;
#[cfg(test)]
mod tests;
pub use continuation::{Briefing, Round, RoundLink};
use continuation::Origin;
pub use delivery::Delivery;
pub use handoff::{DispatchOutput, Handoff};
pub use scheduler::WorkerTurn;
pub use locations::{Availability, Selection, input_root, is_input_root, probe};
pub use workspace_isolation::{EnableProjFsOutcome, enable_projfs};
use workspace_isolation::{Layout, Workspace as PrivateWorkspace};
pub use recovery::HistoryEntry;
pub(crate) use review::Review;
pub(crate) use tools::{Binding, MemberFiles, validate_write};
pub use tools::{Dispatch, ReportSender};
pub use sessions::MemberModel;
pub use workspace::FilePolicy;
pub(crate) use workspace::validate_relative;

use anyhow::{Context as _, Result, bail, ensure};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlez::connection::Connection;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    path::{Path, PathBuf},
    sync::{Arc, atomic::{AtomicBool, Ordering}},
    time::{Duration, Instant},
};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum CollaborationMode {
    #[default]
    Deliver,
    Investigate,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResourceLock {
    pub name: String,
    pub owner: usize,
    pub revision: u64,
    pub generation: u64,
    pub turn: u64,
    pub reason: String,
    pub acquired_at: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Phase {
    Preparing, Running, Waiting,
    #[serde(alias = "Reviewing")]
    Freezing,
    Delivering, Cleaning,
    Stopping, Cancelled, Completed, Recovery,
}

impl Phase {
    pub fn accepts_updates(self) -> bool {
        matches!(self, Self::Preparing | Self::Running | Self::Waiting)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Member {
    pub model: String,
    pub turn: u64,
    pub acknowledged: u64,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub reminded: bool,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reported_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dependency: Option<String>,
    #[serde(default)]
    wait_repaired: bool,
    pub outcome: Option<Value>,
    pub wait_after: u64,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub received_findings: BTreeSet<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    notes: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Assignment {
    pub id: u64,
    pub number: usize,
    pub owner: Option<usize>,
    pub version: u64,
    pub done: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_revision: Option<u64>,
    pub body: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Citation {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assessment: Option<Assessment>,
    pub revision: u64,
    pub worker: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<u64>,
    pub sources: Vec<u64>,
    pub summary: String,
    pub timestamp: i64,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Assessment {
    Adopt,
    Confirm,
    Qualify,
    Refute,
    Unresolved,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
struct CachedResponse {
    result: Value,
    // Only live runs replay tools. Do not rewrite every earlier board into each durable snapshot.
    #[serde(skip)]
    board: Option<Arc<Value>>,
}

impl CachedResponse {
    fn replay(&self) -> Result<Value> {
        ensure!(!self.result.is_null(), "先前请求尚未确认");
        let mut result = self.result.clone();
        if let Some(board) = &self.board {
            result["board"] = board.as_ref().clone();
        }
        Ok(result)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
    pub root: PathBuf,
    #[serde(default)]
    pub mode: CollaborationMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_root: Option<PathBuf>,
    #[serde(default)]
    pub force_converge: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    summarizer: Option<usize>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub locks: BTreeMap<String, ResourceLock>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    lock_released_at: BTreeMap<String, u64>,
    pub phase: Phase,
    pub revision: u64,
    pub sequence: u64,
    pub generation: u64,
    pub started: i64,
    pub task: String,
    pub members: Vec<Member>,
    #[serde(skip)]
    first_task_deadline: Option<Instant>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    nested_repositories: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    isolation: Option<Layout>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    baseline_digest: Option<String>,
    #[serde(default)]
    layout_version: u8,
    pub tasks: Vec<Assignment>,
    pub findings: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub citations: Vec<Citation>,
    pub publications: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    commands: Vec<Value>,
    pub checks: Vec<Value>,
    #[serde(default)]
    pub services: BTreeMap<String, Value>,
    pub detail: String,
    pub updates: Vec<String>,
    pub candidate: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<Delivery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stopped_archive_digest: Option<String>,
    pub journal: Vec<Value>,
    #[serde(default)]
    requests: BTreeMap<String, (String, CachedResponse)>,
}

struct ActiveWorkspace {
    isolation: PrivateWorkspace,
    baseline: Arc<workspace::Baseline>,
}

pub struct Run {
    files: FilePolicy,
    database: Mutex<Connection>,
    published: Mutex<Arc<Snapshot>>,
    previous: Vec<Round>,
    deadline: Mutex<Instant>,
    transfers: async_lock::Mutex<()>,
    private_workspace: Mutex<Option<ActiveWorkspace>>,
    pub directory: PathBuf,
    pub root: PathBuf,
    control: Control,
    lease: Mutex<Option<File>>,
    processes: Mutex<BTreeMap<String, Arc<managed_process::Process>>>,
}

#[derive(Clone)]
pub struct Control(Arc<AtomicBool>, async_channel::Sender<()>, async_channel::Receiver<()>);

impl Default for Control {
    fn default() -> Self {
        let (sender, receiver) = async_channel::bounded(1);
        Self(Arc::new(AtomicBool::new(false)), sender, receiver)
    }
}

impl Control {
    pub fn stop(&self) {
        self.0.store(true, Ordering::Release);
        self.1.close();
    }

    pub fn wake_scheduler(&self) {
        // A pending notification already covers the most recent change.
        match self.1.try_send(()) {
            Ok(()) | Err(async_channel::TrySendError::Full(()) | async_channel::TrySendError::Closed(())) => (),
        }
    }

    pub async fn changed(&self) -> bool { self.2.recv().await.is_ok() }

    pub fn stopped(&self) -> bool { self.0.load(Ordering::Acquire) }

    fn check(&self, deadline: Instant) -> Result<()> {
        ensure!(!self.stopped(), "已请求停止协作");
        ensure!(Instant::now() < deadline, "协作执行超时");
        Ok(())
    }
}

fn digest(bytes: &[u8]) -> String { format!("{:x}", Sha256::digest(bytes)) }

fn storage(root: &Path) -> Result<(PathBuf, File, Connection)> {
    ensure!(!*zed_env_vars::ZED_STATELESS, "无状态模式不能保存协作恢复记录");
    if locations::is_input_root(root) {
        return open_storage(locations::input_storage(root)?);
    }
    ensure!(root.is_dir(), "请选择本地目录");
    let key = root.to_str().context("项目路径无法编码")?;
    #[cfg(windows)]
    let key = key.to_lowercase();
    let data = locations::storage_parent(root)?;
    let directory = data.join(digest(key.as_bytes()));
    locations::ensure_private(&directory)?;
    open_storage(directory)
}

fn lock_storage(directory: &Path) -> Result<File> {
    let lease = File::options().read(true).write(true).create(true).truncate(false)
        .open(workspace::confined(directory, "owner.lock")?)?;
    lease.try_lock().map_err(|error| anyhow::anyhow!("项目已有协作运行或无法取得排他锁：{error}"))?;
    Ok(lease)
}

fn open_storage(directory: PathBuf) -> Result<(PathBuf, File, Connection)> {
    let lease = lock_storage(&directory)?;
    let database = Connection::open_file(workspace::confined(&directory, "runs.db")?.to_str().context("无效的运行数据库路径")?);
    ensure!(database.persistent(), "无法持久化协作记录，拒绝退回内存数据库");
    database.exec("PRAGMA synchronous=FULL")?()?;
    database.exec("CREATE TABLE IF NOT EXISTS runs (id TEXT PRIMARY KEY, active INTEGER NOT NULL, data BLOB NOT NULL)")?()?;
    database.exec("CREATE UNIQUE INDEX IF NOT EXISTS exclusive_run ON runs(active) WHERE active=1")?()?;
    Ok((directory, lease, database))
}

fn save(database: &Connection, snapshot: &Snapshot) -> Result<()> {
    let active = !matches!(snapshot.phase, Phase::Cancelled | Phase::Completed);
    database.exec_bound::<(String, i64, Vec<u8>)>(
        "INSERT INTO runs(id,active,data) VALUES (?1,?2,?3) ON CONFLICT(id) DO UPDATE SET active=excluded.active,data=excluded.data"
    )?((snapshot.id.clone(), i64::from(active), serde_json::to_vec(snapshot)?))?;
    Ok(())
}

impl Run {
    pub fn start(root: PathBuf, files: FilePolicy, task: String, models: Vec<String>, control: Control) -> Result<Arc<Self>> {
        Self::start_round(root, files, task, models, control, None)
    }

    pub fn start_round(root: PathBuf, files: FilePolicy, task: String, models: Vec<String>, control: Control, link: Option<RoundLink>) -> Result<Arc<Self>> {
        ensure!((2..=4).contains(&models.len()) && !models.iter().any(String::is_empty), "请选择 2–4 个有效模型");
        ensure!(!task.trim().is_empty(), "需要协作目标");
        let deadline = Instant::now() + Duration::from_secs(60);
        let root = locations::resolved_root(&root)?;
        let mode = files.mode();
        ensure!(locations::is_input_root(&root) == files.worktree_id.is_none(), "协作资料范围不匹配");
        if let Some(expected) = files.root_id() {
            ensure!(workspace_isolation::identity(&root)? == expected, "协作目标目录已被替换");
        }
        let (storage, lease, database) = storage(&root)?;
        if let Some(id) = database.select::<String>("SELECT id FROM runs WHERE active=1")?()?.first() {
            let mut previous = recovery::load(&database, &root, id)?;
            if !recovery::close_abandoned_preparation(&database, &storage, &mut previous)? {
                bail!("存在未完成的协作 {id}，请先恢复。记录位置：{}", storage.display());
            }
        }
        if let Some((_, record)) = recovery::legacy_entries(&root, &storage, &database, true)?.first() {
            bail!("存在未结束的旧版协作 {}，请先核对历史记录", record.id);
        }
        let (origin, previous) = if let Some(link) = link {
            link.validate(&database, &root, &models, mode)?;
            (Some(link.origin), link.previous)
        } else {
            (None, Vec::new())
        };
        control.check(deadline)?;
        let id = Uuid::new_v4().to_string();
        let directory = storage.join(&id);
        let snapshot = Snapshot {
            target_root: files.worktree_id.map(|_| root.clone()), mode,
            force_converge: false, summarizer: None, locks: BTreeMap::new(), lock_released_at: BTreeMap::new(),
            id, root, origin, phase: Phase::Preparing, revision: 1, generation: 1, sequence: 0,
            started: chrono::Utc::now().timestamp(), task,
            members: models.into_iter().map(|model| Member {
                model, turn: 0, acknowledged: 0, active: false, reminded: false, status: "准备中".into(), outcome: None, wait_after: 0,
                reported_state: None, dependency: None, wait_repaired: false,
                received_findings: BTreeSet::new(), notes: BTreeMap::new(),
            }).collect(),
            nested_repositories: BTreeSet::new(), isolation: None, baseline_digest: None, layout_version: 1,
            first_task_deadline: None, tasks: Vec::new(), findings: Vec::new(), citations: Vec::new(),
            publications: Vec::new(), commands: Vec::new(), checks: Vec::new(),
            detail: String::new(), updates: Vec::new(), candidate: None, delivery: None,
            stopped_archive_digest: None, services: BTreeMap::new(), journal: Vec::new(), requests: BTreeMap::new(),
        };
        fs::create_dir(&directory)?;
        save(&database, &snapshot)?;
        Ok(Self::attach(directory, files, control, lease, database, snapshot, deadline, previous))
    }

    fn attach(directory: PathBuf, files: FilePolicy, control: Control, lease: File, database: Connection, snapshot: Snapshot, deadline: Instant, previous: Vec<Round>) -> Arc<Self> {
        Arc::new(Self {
            files, previous,
            root: snapshot.root.clone(), directory, control, lease: Mutex::new(Some(lease)),
            processes: Mutex::default(),
            database: Mutex::new(database), published: Mutex::new(Arc::new(snapshot)),
            deadline: Mutex::new(deadline), transfers: async_lock::Mutex::new(()),
            private_workspace: Mutex::new(None),
        })
    }

    pub fn snapshot(&self) -> Arc<Snapshot> { self.published.lock().clone() }

    pub fn mode(&self) -> CollaborationMode { self.files.mode }

    // Publish the new snapshot to observers only after its durable write succeeds.
    fn change<T>(&self, update: impl FnOnce(&mut Snapshot) -> Result<T>) -> Result<T> {
        let database = self.database.lock();
        ensure!(self.lease.lock().is_some(), "协作记录已关闭");
        let current = self.snapshot();
        let mut next = (*current).clone();
        next.sequence += 1;
        let value = update(&mut next)?;
        if next.generation != current.generation || (current.phase == Phase::Running && next.phase != Phase::Running) {
            for (_, response) in next.requests.values_mut() {
                response.board = None;
            }
        }
        if let Err(error) = save(&database, &next) {
            self.control.stop();
            let mut published = self.published.lock();
            let state = Arc::make_mut(&mut *published);
            state.phase = Phase::Recovery;
            state.detail = error.to_string();
            return Err(error);
        }
        let closed = matches!(next.phase, Phase::Completed | Phase::Cancelled);
        *self.published.lock() = Arc::new(next);
        if closed {
            self.private_workspace.lock().take();
            self.lease.lock().take();
        }
        self.control.wake_scheduler();
        Ok(value)
    }

    pub fn update(&self, text: String) -> Result<()> {
        ensure!(!text.trim().is_empty() && text.len() <= 128 * 1024, "补充需求不能为空或超过 128 KiB");
        self.change(|state| {
            self.control.check(*self.deadline.lock())?;
            ensure!(state.phase.accepts_updates(), "未送达：当前运行不能接受更新");
            ensure!(state.updates.len() < 128, "未送达：更新队列已满");
            state.updates.push(text);
            state.revision += 1;
            state.generation += 1;
            state.candidate = None;
            state.force_converge = false;
            state.summarizer = None;
            state.locks.clear();
            state.lock_released_at.clear();
            if state.mode == CollaborationMode::Investigate { state.detail.clear(); }
            // Updates supersede completion and check evidence, not the peers' task history.
            for check in &mut state.checks { check["reusable"] = Value::Bool(false); }
            for member in &mut state.members {
                member.outcome = None;
                member.reminded = false;
                member.wait_repaired = false;
                member.reported_state = None;
                member.dependency = None;
                member.received_findings.clear();
                member.status = "等待接收新需求".into();
            }
            if state.phase == Phase::Waiting {
                state.phase = Phase::Running;
                state.detail.clear();
            }
            Ok(())
        })
    }

    pub fn interrupt(&self, reason: String) -> Result<()> {
        self.control.stop();
        self.record_interruption(reason, Phase::Recovery)?;
        self.stop_processes()?;
        self.stop_workspace()
    }

    fn record_interruption(&self, reason: String, phase: Phase) -> Result<()> {
        self.change(|state| {
            ensure!(!matches!(state.phase, Phase::Completed | Phase::Cancelled), "协作已结束");
            state.journal.push(serde_json::json!({"interrupted":state.phase,"generation":state.generation,"reason":reason}));
            state.generation += 1;
            state.phase = phase;
            state.locks.clear();
            state.lock_released_at.clear();
            for member in &mut state.members {
                if member.turn == 0 {
                    member.status = "未执行".into();
                } else if member.active {
                    member.status = if phase == Phase::Cancelled { "已停止" } else { "中断" }.into();
                }
                member.active = false;
            }
            state.detail = reason;
            Ok(())
        })
    }
}
