mod transcript;

use transcript::{MemberTranscript, TranscriptHost};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::Duration,
};
use acp_thread::{AcpThread, AgentThreadEntry, AssistantMessageChunk, MentionUri};
use agent::collaboration::{Availability, CollaborationMode, Control, Dispatch, EnableProjFsOutcome, FilePolicy, HistoryEntry, MemberModel, ReportSender, Round, RoundLink, Run, input_root};
use db::kvp::KeyValueStore;
use serde::{Deserialize, Serialize};
use futures::channel::oneshot;
use agent_client_protocol::v2::schema as acp;
use gpui::{AppContext as _, AsyncApp, Global, Task, TaskExt as _};
use futures::{FutureExt as _, StreamExt as _, stream::FuturesUnordered};
use agent::collaboration::{Assignment, Member, Phase, Snapshot};
use project::{Project, LocalProjectFlags, trusted_worktrees::{TrustedWorktrees, PathTrust}};
use serde_json::Value;
use workspace::AppState;
use util::{ResultExt as _, paths::PathStyle};

use anyhow::{Context as _, Result, ensure};
use editor::Editor;
use gpui::{App, Entity, EventEmitter, FocusHandle, Focusable, WeakEntity, Window};
use ui::{
    ButtonLike, ContextMenu, PopoverMenu, PopoverMenuHandle, TintColor, ToggleButtonGroup,
    ToggleButtonGroupSize, ToggleButtonGroupStyle, ToggleButtonSimple, Tooltip, prelude::*,
};
use workspace::item::Item;

use crate::{
    agent_panel::with_agent_font, conversation_view::ThreadView, humanize_token_count, model_draft::ModelChoice,
    model_selector_popover::ModelSelectorPopover, thread_metadata_store::ThreadId,
};

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct TeamSettings {
    enabled: bool,
    mode: CollaborationMode,
    root: Option<PathBuf>,
    models: Vec<MemberModel>,
    follow_parent: bool,
    fresh: bool,
    // Persist the restriction, never the selected messages or a one-use consent.
    reselect: bool,
    #[serde(skip)]
    shared: Option<Vec<String>>,
    #[serde(skip)]
    confirmed: Option<(String, Vec<String>)>,
    #[serde(skip)]
    owner: Option<WeakEntity<ThreadView>>,
}

impl TeamSettings {
    fn members(&self, source: &ThreadView, cx: &App) -> Result<Vec<MemberModel>> {
        if self.follow_parent && self.shared.is_none() {
            let parent = source.as_native_thread(cx).context("主会话不存在")?;
            Ok(vec![MemberModel::from_parent(parent.read(cx))?; self.models.len()])
        } else {
            Ok(self.models.clone())
        }
    }
}

// A conversation's view can be evicted while the conversation is still open.
#[derive(Default)]
struct TeamModes {
    settings: std::collections::HashMap<ThreadId, TeamSettings>,
    writer: Option<Task<()>>,
}
impl Global for TeamModes {}

const TEAM_PREFERENCES: &str = "agent_collaboration_preferences";

pub(crate) fn restore(source: &mut ThreadView, cx: &mut Context<ThreadView>) {
    if source.parent_session_id.is_some() || source.as_native_connection(cx).is_none() { return; }
    let id = source.root_thread_id;
    let owner = cx.weak_entity();
    if let Some(mode) = cx.default_global::<TeamModes>().settings.get_mut(&id) {
        mode.owner = Some(owner);
        return;
    }
    let stored = KeyValueStore::global(cx).scoped(TEAM_PREFERENCES).read(&id.to_key_string())
        .and_then(|value| value.map(|raw| serde_json::from_str::<TeamSettings>(&raw)).transpose().map_err(Into::into));
    match stored {
        Ok(Some(mut mode)) => {
            mode.owner = Some(owner);
            cx.default_global::<TeamModes>().settings.insert(id, mode);
        }
        Ok(None) => (),
        Err(error) => {
            cx.default_global::<TeamModes>().settings.insert(id, TeamSettings { enabled: true, reselect: true, ..Default::default() });
            source.handle_thread_error(error.context("无法恢复协作设置，请重新选择或退出协作"), cx);
        }
    }
}

fn persist(id: ThreadId, cx: &mut App) {
    let store = KeyValueStore::global(cx);
    let modes = cx.default_global::<TeamModes>();
    let mode = modes.settings.get(&id);
    let owner = mode.and_then(|mode| mode.owner.clone());
    let payload = mode.map(serde_json::to_string).transpose();
    // A late write must not undo a subsequent exit or resurrect a deleted conversation.
    let previous = modes.writer.take();
    let writer = cx.spawn(async move |cx| {
        if let Some(previous) = previous { previous.await; }
        let result = cx.background_spawn(async move {
            let storage = store.scoped(TEAM_PREFERENCES);
            match payload? {
                Some(value) => storage.write(id.to_key_string(), value).await,
                None => storage.delete(id.to_key_string()).await,
            }
        }).await;
        if let Err(error) = result.context("保存协作偏好失败，重启后设置可能不同") {
            if let Some(owner) = owner.and_then(|owner| owner.upgrade()) {
                owner.update(cx, |source, cx| source.handle_thread_error(error, cx));
            } else {
                log::error!("{error:#}");
            }
        }
    });
    cx.default_global::<TeamModes>().writer = Some(writer);
}

const ENABLE_PROJFS: &str = "Enable-WindowsOptionalFeature -Online -FeatureName Client-ProjFS -NoRestart";
type Results = BTreeMap<PathBuf, Availability>;
type Probing = futures::future::Shared<Task<Results>>;

#[derive(Default)]
struct ProbeCache(BTreeMap<Vec<PathBuf>, (std::time::Instant, Probing)>);
impl Global for ProbeCache {}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ProjFsSetup {
    Idle,
    Enabling,
    Enabled,
    StillRunning,
    RestartRequired,
    Failed(String),
}
impl Global for ProjFsSetup {}

const PROJFS_RESTART: &str = "Windows 隔离（Client-ProjFS）已启用，重启电脑后生效。";
const PROJFS_TIMEOUT: &str = "等待启用 Windows 隔离超时，DISM 仍在运行。请稍后检查结果，不要重复执行命令。";

pub(crate) fn observe_projfs(cx: &mut Context<ThreadView>) -> gpui::Subscription {
    cx.observe_global::<ProjFsSetup>(|source, cx| {
        if source.team_capabilities.requested.is_empty() { return; }
        if source.team_capabilities.invalidate_after_setup(cx.global::<ProjFsSetup>()) {
            refresh(source, true, cx);
        } else {
            cx.notify();
        }
    })
}

pub(crate) fn projfs_notice_tooltip(source: &ThreadView, cx: &App) -> Option<(&'static str, Color)> {
    if !analyzing(source, cx) { return None; }
    Some(match source.team_capabilities.projfs_notice(cx)? {
        ProjFsSetup::Enabling => ("协作设置 · 正在启用 Windows 隔离（Client-ProjFS）…", Color::Accent),
        ProjFsSetup::StillRunning => (PROJFS_TIMEOUT, Color::Warning),
        ProjFsSetup::RestartRequired => (PROJFS_RESTART, Color::Warning),
        ProjFsSetup::Failed(_) => ("启用 Windows 隔离失败，点击查看详情", Color::Warning),
        ProjFsSetup::Idle | ProjFsSetup::Enabled => ("协作设置 · 当前为共享协作，点击可一键启用 Windows 隔离", Color::Warning),
    })
}

fn check_projfs_result(owner: &WeakEntity<ThreadView>, cx: &mut App) {
    // Another window may already have consumed the pending result while this menu was open.
    if matches!(cx.try_global::<ProjFsSetup>(), Some(ProjFsSetup::StillRunning)) {
        enable_projfs(owner, cx);
    }
}

fn enable_projfs(owner: &WeakEntity<ThreadView>, cx: &mut App) {
    if matches!(cx.try_global::<ProjFsSetup>(), Some(ProjFsSetup::Enabling | ProjFsSetup::RestartRequired)) {
        return;
    }
    let Some(owner) = owner.upgrade() else { return };
    let workspace = owner.read(cx).workspace.clone();
    cx.set_global(ProjFsSetup::Enabling);
    cx.spawn(async move |cx| {
        let result = cx.background_spawn(async { agent::collaboration::enable_projfs() }).await;
        cx.update(|cx| {
            let status = match result {
                Ok(EnableProjFsOutcome::Enabled) => {
                    cx.default_global::<ProbeCache>().0.clear();
                    ProjFsSetup::Enabled
                }
                Ok(EnableProjFsOutcome::RestartRequired) => ProjFsSetup::RestartRequired,
                Ok(EnableProjFsOutcome::StillRunning) => ProjFsSetup::StillRunning,
                Ok(EnableProjFsOutcome::Cancelled) => ProjFsSetup::Idle,
                Err(error) => ProjFsSetup::Failed(format!("启用 Windows 隔离失败：{error:#}")),
            };
            let message = match &status {
                ProjFsSetup::RestartRequired => Some(PROJFS_RESTART),
                ProjFsSetup::StillRunning => Some(PROJFS_TIMEOUT),
                ProjFsSetup::Failed(message) => Some(message.as_str()),
                _ => None,
            };
            if let Some(workspace) = workspace.upgrade() {
                workspace.update(cx, |workspace, cx| {
                    let id = workspace::notifications::NotificationId::unique::<ProjFsSetup>();
                    if let Some(message) = message {
                        workspace.show_toast(workspace::Toast::new(id, message.to_owned()), cx);
                    } else {
                        workspace.dismiss_toast(&id, cx);
                    }
                });
            }
            cx.set_global(status);
        });
    }).detach();
}

#[derive(Default)]
pub(crate) struct Capabilities {
    requested: Vec<PathBuf>,
    results: Results,
    task: Option<Task<()>>,
}

impl Capabilities {
    fn invalidate_after_setup(&mut self, status: &ProjFsSetup) -> bool {
        if status != &ProjFsSetup::Enabled { return false; }
        // Clearing the cache alone leaves the old waiter alive, and refresh
        // coalesces requests for the same roots while that waiter exists.
        self.task = None;
        self.results.clear();
        true
    }

    fn projfs_notice<'a>(&self, cx: &'a App) -> Option<&'a ProjFsSetup> {
        if self.requested.is_empty() || self.ready() { return None; }
        let status = cx.try_global::<ProjFsSetup>().unwrap_or(&ProjFsSetup::Idle);
        match status {
            ProjFsSetup::RestartRequired | ProjFsSetup::StillRunning | ProjFsSetup::Enabling => Some(status),
            _ if self.needs_projfs() => Some(status),
            _ => None,
        }
    }

    pub(crate) fn ready(&self) -> bool {
        self.results.values().any(|state| matches!(state, Availability::Ready(_)))
    }

    pub(crate) fn probing(&self) -> bool { self.task.is_some() }

    pub(crate) fn probe_failed(&self) -> bool {
        !self.results.is_empty() && !self.ready()
    }

    pub(crate) fn needs_projfs(&self) -> bool {
        !self.ready() && self.results.values().any(|state| matches!(state, Availability::NeedsProjFs))
    }

    pub(crate) fn reason(&self) -> String {
        if self.task.is_some() { return "正在检测文件隔离能力，请稍后重试".into(); }
        if self.needs_projfs() { return format!("请先启用 Windows 隔离组件 Client-ProjFS（或以管理员身份在 PowerShell 中执行 {ENABLE_PROJFS}）"); }
        self.results.values().find_map(|state| match state {
            Availability::Unsupported(reason) => Some(reason.clone()), _ => None,
        }).unwrap_or_else(|| "请先打开本地项目文件夹".into())
    }
}

pub(crate) fn refresh(source: &mut ThreadView, force: bool, cx: &mut Context<ThreadView>) {
    let roots = if source.should_probe_team(cx) { roots(source, cx) } else { Vec::new() };
    if source.team_capabilities.requested != roots { source.close_team_panel(cx); }
    let capabilities = &mut source.team_capabilities;
    if capabilities.requested == roots && (!force || capabilities.task.is_some()) { return; }
    capabilities.requested = roots.clone();
    capabilities.results.clear();
    capabilities.task = None;
    if roots.is_empty() { cx.notify(); return; }
    let now = std::time::Instant::now();
    let cache = cx.default_global::<ProbeCache>();
    cache.0.retain(|_, (time, _)| now.duration_since(*time).as_secs() < 30);
    let shared = cache.0.get(&roots).filter(|(time, _)| !force || now.duration_since(*time).as_millis() < 500)
        .map(|(_, task)| task.clone());
    let shared = shared.unwrap_or_else(|| {
        let paths = roots.clone();
        let task = cx.background_spawn(async move {
            paths.iter().map(|root| (root.clone(), agent::collaboration::probe(root, &paths))).collect::<Results>()
        }).shared();
        cx.default_global::<ProbeCache>().0.insert(roots.clone(), (now, task.clone()));
        task
    });
    capabilities.task = Some(cx.spawn(async move |this, cx| {
        let results = shared.await;
        this.update(cx, |source, cx| {
            if source.team_capabilities.requested != roots { return; }
            source.team_capabilities.results = results;
            source.team_capabilities.task = None;
            if source.team_capabilities.ready()
                && matches!(cx.try_global::<ProjFsSetup>(), Some(ProjFsSetup::RestartRequired | ProjFsSetup::Failed(_)))
            {
                cx.set_global(ProjFsSetup::Idle);
            }
            cx.notify();
        }).log_err();
    }));
    cx.notify();
}

fn ready_roots(source: &ThreadView, cx: &App) -> Vec<PathBuf> {
    if source.validate_team_session(cx).is_err() { return Vec::new(); }
    let target = if enabled(source, cx) { TeamProjectTarget::Settings } else { TeamProjectTarget::Draft };
    selectable_roots(source, target, cx)
}

fn selectable_roots(source: &ThreadView, target: TeamProjectTarget, cx: &App) -> Vec<PathBuf> {
    if source.validate_team_environment(cx).is_err() { return Vec::new(); }
    let shared = target.is_shared(source, cx);
    let mut projects = if shared {
        shared_projects(source, cx)
    } else {
        roots(source, cx).into_iter().filter(|root| root_ready(source, root)).collect()
    };
    if shared || target != TeamProjectTarget::Settings {
        projects.push(input_root(&source.session_id.0));
    }
    projects
}

fn shared_projects(source: &ThreadView, cx: &App) -> Vec<PathBuf> {
    source.thread.read(cx).project().read(cx).visible_worktrees(cx)
        .filter_map(|tree| tree.read(cx).root_dir().map(|path| path.to_path_buf()))
        .collect()
}

fn active_project_root(source: &ThreadView, cx: &App) -> Option<Arc<Path>> {
    let editor = source.workspace.upgrade()?.read(cx).active_item_as::<Editor>(cx)?;
    let path = editor.read(cx).active_project_path(cx)?;
    let tree = source.thread.read(cx).project().read(cx).worktree_for_id(path.worktree_id, cx)?;
    Some(tree.read(cx).abs_path().clone())
}

fn shared_root(source: &ThreadView, selected: Option<&PathBuf>, cx: &App) -> Option<PathBuf> {
    let projects = shared_projects(source, cx);
    if let Some(root) = selected && projects.contains(root) {
        return Some(root.clone());
    }
    match projects.as_slice() {
        [] => Some(input_root(&source.session_id.0)),
        [only] => Some(only.clone()),
        _ => {
            let active = active_project_root(source, cx)?;
            projects.into_iter().find(|root| root.as_path() == active.as_ref())
        }
    }
}

fn preferences<'a>(source: &ThreadView, cx: &'a App) -> Option<&'a TeamSettings> {
    if source.parent_session_id.is_some() { return None; }
    cx.try_global::<TeamModes>()?.settings.get(&source.root_thread_id)
}

fn settings<'a>(source: &ThreadView, cx: &'a App) -> Option<&'a TeamSettings> {
    preferences(source, cx).filter(|mode| mode.enabled)
}

pub(crate) fn enabled(source: &ThreadView, cx: &App) -> bool {
    settings(source, cx).is_some()
}

pub(crate) fn analyzing(source: &ThreadView, cx: &App) -> bool {
    settings(source, cx).is_some_and(|mode| mode.mode == CollaborationMode::Investigate)
}

fn root_ready(source: &ThreadView, root: &Path) -> bool {
    matches!(source.team_capabilities.results.get(root), Some(Availability::Ready(_)))
}

pub(crate) fn default_root<'a>(source: &'a ThreadView, cx: &'a App) -> Option<&'a PathBuf> {
    if analyzing(source, cx) { return settings(source, cx)?.root.as_ref(); }
    resolve_root(source, preferences(source, cx).filter(|mode| mode.mode == CollaborationMode::Deliver).and_then(|mode| mode.root.as_ref()))
}

fn draft_root<'a>(source: &'a ThreadView, cx: &'a App) -> Option<&'a PathBuf> {
    if let Some(mode) = settings(source, cx) {
        return mode.root.as_ref();
    }
    if source.team_draft_root.as_deref().is_some_and(agent::collaboration::is_input_root) {
        return source.team_draft_root.as_ref();
    }
    if source.team_draft_root.is_none() && source.team_capabilities.results.len() > 1 {
        return None;
    }
    resolve_root(source, source.team_draft_root.as_ref())
}

fn resolve_root<'a>(source: &'a ThreadView, selected: Option<&'a PathBuf>) -> Option<&'a PathBuf> {
    if let Some(root) = selected {
        // Never silently redirect a task when its previous project disappears.
        return root_ready(source, root).then_some(root);
    }
    let mut roots = source.team_capabilities.results.iter().filter_map(|(root, availability)| {
        matches!(availability, Availability::Ready(_)).then_some(root)
    });
    let first = roots.next()?;
    roots.next().is_none().then_some(first)
}

pub(crate) fn disable(id: ThreadId, cx: &mut App) {
    if let Some(mode) = cx.default_global::<TeamModes>().settings.get_mut(&id) {
        mode.enabled = false;
        mode.shared = None;
        mode.confirmed = None;
        persist(id, cx);
    }
}

pub(crate) fn forget(id: ThreadId, cx: &mut App) {
    cx.default_global::<TeamModes>().settings.remove(&id);
    persist(id, cx);
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TeamProjectTarget {
    Draft,
    Activate,
    ActivateShared,
    Settings,
}

impl TeamProjectTarget {
    pub(crate) fn is_activation(self) -> bool {
        matches!(self, Self::Activate | Self::ActivateShared)
    }

    fn is_shared(self, source: &ThreadView, cx: &App) -> bool {
        self == Self::ActivateShared || (self == Self::Settings && analyzing(source, cx))
    }
}

pub(crate) fn select_project(
    source: &mut ThreadView,
    root: PathBuf,
    target: TeamProjectTarget,
    cx: &mut Context<ThreadView>,
) -> Result<()> {
    ensure!(!is_active(&source.session_id.0, cx), "请等待本轮协作结束后再更改设置");
    ensure!(selectable_roots(source, target, cx).contains(&root), "目标目录已移除或无法隔离，请重新选择项目");
    let analysis = target.is_shared(source, cx) || agent::collaboration::is_input_root(&root);
    match target {
        TeamProjectTarget::Draft => {
            ensure!(
                !enabled(source, cx)
                    && matches!(team_input(source, cx), Some(TeamInput::SelectProject | TeamInput::Start)),
                "协作草稿已改变，请重新发送"
            );
            source.team_draft_root = Some(root);
            return Ok(());
        }
        TeamProjectTarget::Settings => ensure!(enabled(source, cx), "已退出协作，请重新选择 Team"),
        TeamProjectTarget::Activate | TeamProjectTarget::ActivateShared => {}
    }
    let default_model = if preferences(source, cx).is_none_or(|mode| mode.models.is_empty()) {
        let thread = source.as_native_thread(cx).context("主会话不存在")?;
        Some(MemberModel::from_parent(thread.read(cx))?)
    } else {
        None
    };
    source.team_draft_root = None;
    let owner = cx.weak_entity();
    let mode = cx.default_global::<TeamModes>().settings.entry(source.root_thread_id).or_default();
    mode.owner = Some(owner);
    if let Some(model) = default_model {
        mode.models = vec![model; 2];
        mode.follow_parent = true;
    }
    let choice = if analysis { CollaborationMode::Investigate } else { CollaborationMode::Deliver };
    if mode.root.as_ref() != Some(&root) || mode.mode != choice {
        mode.shared = None;
        mode.confirmed = None;
        mode.fresh = analysis || mode.mode != choice;
        if mode.fresh { mode.reselect = false; }
    }
    mode.mode = choice;
    mode.root = Some(root);
    mode.enabled = true;
    persist(source.root_thread_id, cx);
    Ok(())
}

fn project_name(root: &Path) -> String {
    if agent::collaboration::is_input_root(root) { return "仅本轮输入".into(); }
    root.file_name().unwrap_or_else(|| root.as_os_str()).to_string_lossy().into_owned()
}

pub(crate) fn project_button(root: Option<&Path>) -> Button {
    let label = root.map(project_name).unwrap_or_else(|| "选择项目".into());
    Button::new("team-project", label)
        .tab_index(0_isize)
        .label_size(LabelSize::Small)
        .truncate(true)
        .start_icon(Icon::new(IconName::Folder).size(IconSize::Small).color(Color::Muted))
        .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall).color(Color::Muted))
        .when_some(root.filter(|root| !agent::collaboration::is_input_root(root)), |button, root| button.tooltip(Tooltip::text(root.display().to_string())))
}

pub(crate) fn project_picker(
    owner: WeakEntity<ThreadView>,
    from_composer: bool,
) -> PopoverMenu<ContextMenu> {
    PopoverMenu::new("team-project-menu")
        .animated(true)
        .menu(move |window, cx| {
            let source = owner.upgrade()?;
            let source = source.read(cx);
            let target = if from_composer { source.team_project_target } else { TeamProjectTarget::Settings };
            let target = if target == TeamProjectTarget::Activate && !source.team_capabilities.ready() {
                TeamProjectTarget::ActivateShared
            } else {
                target
            };
            let mut roots = selectable_roots(source, target, cx);
            if roots.is_empty() { return None; }
            let selected = match target {
                TeamProjectTarget::Draft => draft_root(source, cx),
                TeamProjectTarget::Activate | TeamProjectTarget::ActivateShared | TeamProjectTarget::Settings => default_root(source, cx),
            }.cloned();
            if let Some(active) = active_project_root(source, cx) {
                roots.sort_by_key(|root| root.as_path() != active.as_ref());
            }
            let notice = source.team_capabilities.projfs_notice(cx).cloned();
            Some(ContextMenu::build(window, cx, |menu, _, _| {
                let mut menu = menu.header(if target == TeamProjectTarget::ActivateShared {
                    "共享协作 · 直接读写所选目录"
                } else {
                    "选择协作项目"
                });
                for root in &roots {
                    let label = if agent::collaboration::is_input_root(root) {
                        "共享协作 · 仅本轮输入".to_owned()
                    } else if roots.iter().any(|other| other != root && other.file_name() == root.file_name()) {
                        root.display().to_string()
                    } else {
                        project_name(root)
                    };
                    let owner = owner.clone();
                    let root = root.clone();
                    menu = menu.toggleable_entry(
                        label,
                        selected.as_ref() == Some(&root),
                        IconPosition::End,
                        None,
                        move |window, cx| {
                            owner.update(cx, |source, cx| {
                                source.select_team_project(root.clone(), target, window, cx);
                            }).log_err();
                        },
                    );
                }
                if target == TeamProjectTarget::ActivateShared && let Some(status) = notice {
                    menu = menu.separator();
                    let owner = owner.clone();
                    menu = match status {
                        ProjFsSetup::Enabling => menu.header("正在启用 Windows 隔离（Client-ProjFS）…"),
                        ProjFsSetup::RestartRequired => menu.header(PROJFS_RESTART),
                        ProjFsSetup::StillRunning => menu.entry("检查 Windows 隔离启用结果", None, move |_, cx| {
                            check_projfs_result(&owner, cx);
                        }),
                        ProjFsSetup::Idle | ProjFsSetup::Enabled | ProjFsSetup::Failed(_) => {
                            menu.entry("启用 Windows 隔离（需要管理员权限）", None, move |_, cx| {
                                enable_projfs(&owner, cx);
                            })
                        }
                    };
                }
                menu
            }))
        })
}

pub(crate) fn member_count(source: &ThreadView, cx: &App) -> Option<usize> {
    settings(source, cx).map(|mode| mode.models.len())
}

pub(crate) fn member_dots(count: usize, cx: &App) -> Div {
    h_flex().gap_0p5().children((1..=count).map(|worker| {
        div().size(px(7.)).rounded_full().bg(member_accent(worker, cx))
    }))
}

pub(crate) struct TeamPanel {
    focus: FocusHandle,
    owner: WeakEntity<ThreadView>,
    count: usize,
    selectors: Vec<Entity<ModelSelectorPopover>>,
    project_menu: PopoverMenuHandle<ContextMenu>,
    error: Option<String>,
    show_projfs_command: Option<bool>,
    copied_projfs_command: bool,
    _copy_reset_task: Option<Task<()>>,
}

impl TeamPanel {
    pub(crate) fn open(source: &ThreadView, window: &mut Window, cx: &mut Context<ThreadView>) -> Result<Entity<Self>> {
        ensure!(!is_active(&source.session_id.0, cx), "请等待本轮协作结束后再更改设置");
        source.validate_team_session(cx)?;
        let models = preferences(source, cx).map(|mode| mode.members(source, cx)).transpose()?.unwrap_or_default();
        let mut selectors = Vec::new();
        for index in 0..4usize {
            let selector = source.new_model_selector_popover(window, cx)
                .context("当前会话无法独立选择模型")?;
            if let Some(model) = models.get(index) {
                let draft = selector.read(cx).draft().context("无法恢复代理模型")?;
                let choice = ModelChoice {
                    model_id: model.id.clone(), effort: model.effort.clone(),
                    speed: model.speed, context_window: model.context_window,
                };
                draft.update(cx, |draft, cx| draft.set_choice(Some(choice), cx));
            }
            selectors.push(selector);
        }
        let owner = cx.entity();
        Ok(cx.new(|cx| {
            cx.observe(&owner, |_, _, cx| cx.notify()).detach();
            for selector in &selectors {
                if let Some(draft) = selector.read(cx).draft() {
                    cx.observe(&draft, |this: &mut Self, _, cx| this.save_members(cx)).detach();
                }
            }
            Self {
                focus: cx.focus_handle(), owner: owner.downgrade(), count: models.len().max(2),
                selectors, project_menu: PopoverMenuHandle::default(), error: None,
                show_projfs_command: None, copied_projfs_command: false, _copy_reset_task: None,
            }
        }))
    }

    fn save_members(&mut self, cx: &mut Context<Self>) {
        self.error = self.apply_members(cx).err().map(|error| error.to_string());
        cx.notify();
    }

    fn choose_mode(&mut self, choice: CollaborationMode, window: &mut Window, cx: &mut Context<Self>) {
        let result = self.owner.update(cx, |source, cx| -> Result<()> {
            ensure!(!is_active(&source.session_id.0, cx), "请等待本轮协作结束");
            source.validate_team_session(cx)?;
            let current = settings(source, cx).context("请先选择 Team")?;
            if current.mode == choice { return Ok(()); }
            let selected = current.root.as_ref();
            let root = match choice {
                CollaborationMode::Investigate => shared_root(source, selected, cx),
                CollaborationMode::Deliver => {
                    ensure!(source.team_capabilities.ready(), "{}", source.team_capabilities.reason());
                    let project = selected.filter(|root| !agent::collaboration::is_input_root(root));
                    resolve_root(source, project).cloned()
                }
            };
            let mode = cx.default_global::<TeamModes>().settings.get_mut(&source.root_thread_id).context("请先选择 Team")?;
            mode.mode = choice;
            mode.root = root;
            mode.shared = None;
            mode.confirmed = None;
            mode.reselect = false;
            mode.fresh = true;
            persist(source.root_thread_id, cx);
            source.update_message_placeholder(&source.agent_display_name, window, cx);
            cx.notify();
            Ok(())
        }).and_then(|result| result);
        self.error = result.err().map(|error| error.to_string());
        cx.notify();
    }

    fn choose_round(&mut self, fresh: bool, cx: &mut Context<Self>) {
        let result = self.owner.update(cx, |source, cx| -> Result<()> {
            ensure!(!is_active(&source.session_id.0, cx), "请等待本轮协作结束");
            let confirmation = if fresh { None } else {
                let round = latest_round(source, cx).context("找不到原协作，请新建协作")?;
                let models = requested_members(source, cx)?;
                Some((round.id().to_owned(), recipients(&parent_model(source, cx)?, &models)))
            };
            let mode = cx.default_global::<TeamModes>().settings.get_mut(&source.root_thread_id).context("请先开启协作")?;
            mode.fresh = fresh;
            mode.confirmed = confirmation;
            mode.reselect = false;
            mode.shared = None;
            persist(source.root_thread_id, cx);
            cx.notify();
            Ok(())
        }).and_then(|result| result);
        match result {
            Ok(()) => cx.emit(gpui::DismissEvent),
            Err(error) => { self.error = Some(error.to_string()); cx.notify(); }
        }
    }

    fn copy_projfs_command(&mut self, cx: &mut Context<Self>) {
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(ENABLE_PROJFS.to_owned()));
        self.copied_projfs_command = true;
        self._copy_reset_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            this.update(cx, |this, cx| {
                this.copied_projfs_command = false;
                cx.notify();
            }).log_err();
        }));
        cx.notify();
    }

    fn recheck_button(cx: &Context<Self>) -> IconButton {
        IconButton::new("recheck-team", IconName::RotateCw)
            .tab_index(0_isize)
            .icon_size(IconSize::Small)
            .icon_color(Color::Muted)
            .aria_label("重新检测协作环境")
            .tooltip(Tooltip::text("重新检测协作环境"))
            .on_click(cx.listener(|this, _, _, cx| this.recheck_environment(cx)))
    }

    fn render_projfs_notice(&self, status: ProjFsSetup, inset: Pixels, cx: &Context<Self>) -> Div {
        let expanded = self.show_projfs_command.unwrap_or(matches!(status, ProjFsSetup::Failed(_)));
        let notice = v_flex().w_full().rounded_md().border_1()
            .border_color(cx.theme().colors().border_variant)
            .bg(cx.theme().colors().element_background.opacity(0.45))
            .px(inset).py_2().gap_1p5();
        let message = match status {
            ProjFsSetup::RestartRequired => {
                return notice
                    .child(Label::new(PROJFS_RESTART).size(LabelSize::Small).color(Color::Warning))
                    .child(h_flex().justify_end().child(Self::recheck_button(cx)));
            }
            ProjFsSetup::StillRunning => {
                return notice
                    .child(Label::new(PROJFS_TIMEOUT).size(LabelSize::Small).color(Color::Warning))
                    .child(h_flex().justify_end().child(
                        Button::new("check-projfs", "检查启用结果")
                            .tab_index(0_isize).size(ButtonSize::Compact)
                            .on_click(cx.listener(|this, _, _, cx| check_projfs_result(&this.owner, cx))),
                    ));
            }
            ProjFsSetup::Enabling => {
                return notice.child(
                    Label::new("正在启用 Windows 隔离（Client-ProjFS），请在管理员权限窗口中确认…")
                        .size(LabelSize::Small).color(Color::Accent),
                );
            }
            ProjFsSetup::Failed(message) => Label::new(message).color(Color::Error),
            ProjFsSetup::Idle | ProjFsSetup::Enabled => {
                Label::new("Windows 需启用系统组件 Client-ProjFS 才能使用隔离协作（将请求管理员权限）。")
                    .color(Color::Muted)
            }
        };
        let enable = Button::new("enable-projfs", "启用 Windows 隔离")
            .tab_index(0_isize).size(ButtonSize::Compact).label_size(LabelSize::Small)
            .style(ButtonStyle::Tinted(TintColor::Accent)).color(Color::Accent)
            .start_icon(Icon::new(IconName::Lock).size(IconSize::XSmall).color(Color::Accent))
            .tooltip(Tooltip::text("通过管理员权限运行系统工具 DISM 启用 Client-ProjFS"))
            .on_click(cx.listener(|this, _, _, cx| {
                this.show_projfs_command = None;
                enable_projfs(&this.owner, cx);
            }));
        let manual = Button::new("toggle-projfs-command", "手动命令")
            .tab_index(0_isize).size(ButtonSize::Compact).label_size(LabelSize::Small)
            .style(ButtonStyle::Subtle)
            .end_icon(Icon::new(if expanded { IconName::ChevronUp } else { IconName::ChevronDown })
                .size(IconSize::XSmall).color(Color::Muted))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.show_projfs_command = Some(!expanded);
                cx.notify();
            }));
        notice.child(message.size(LabelSize::Small))
            .child(h_flex().w_full().justify_between().gap_1p5()
                .child(h_flex().gap_1().child(enable).child(manual))
                .child(Self::recheck_button(cx)))
            .when(expanded, |notice| notice.child(self.render_projfs_command(cx)))
    }

    fn render_projfs_command(&self, cx: &Context<Self>) -> Div {
        let copied = self.copied_projfs_command;
        let border = cx.theme().colors().border_variant;
        let copy = Button::new("copy-projfs-command", if copied { "已复制" } else { "复制" })
            .tab_index(0_isize).size(ButtonSize::Compact).label_size(LabelSize::Small)
            .style(ButtonStyle::Subtle)
            .start_icon(Icon::new(if copied { IconName::Check } else { IconName::Copy })
                .size(IconSize::XSmall).color(if copied { Color::Accent } else { Color::Muted }))
            .on_click(cx.listener(|this, _, _, cx| this.copy_projfs_command(cx)));
        v_flex().w_full().gap_1().pt_1().border_t_1().border_color(border)
            .child(div().w_full().min_w_0().rounded_sm().border_1().border_color(border)
                .bg(cx.theme().colors().surface_background).px_2().py_1()
                .child(Label::new(ENABLE_PROJFS).size(LabelSize::XSmall)))
            .child(h_flex().w_full().justify_between().gap_1p5()
                .child(div().min_w_0().flex_1().child(
                    Label::new("管理员 PowerShell 中运行；若 RestartNeeded 为 True 请重启")
                        .size(LabelSize::XSmall).color(Color::Muted),
                ))
                .child(div().flex_none().child(copy)))
    }

    fn recheck_environment(&mut self, cx: &mut Context<Self>) {
        if matches!(cx.try_global::<ProjFsSetup>(), Some(ProjFsSetup::Failed(_))) {
            cx.set_global(ProjFsSetup::Idle);
        }
        if let Some(owner) = self.owner.upgrade() {
            owner.update(cx, |source, cx| refresh(source, true, cx));
        }
    }

    fn apply_members(&self, cx: &mut App) -> Result<()> {
        let owner = self.owner.upgrade().context("原会话已关闭")?;
        let source = owner.read(cx);
        ensure!(!is_active(&source.session_id.0, cx), "请等待本轮协作结束后再更改设置");
        let id = source.root_thread_id;
        let thread = source.as_native_thread(cx).context("主会话不存在")?;
        let parent = MemberModel::from_parent(thread.read(cx))?;
        let models: Vec<_> = self.selectors.iter().take(self.count).map(|selector| {
            selector.read(cx).draft().and_then(|draft| draft.read(cx).choice().cloned())
                .map(|choice| MemberModel { id: choice.model_id, speed: choice.speed,
                    effort: choice.effort, context_window: choice.context_window })
                .unwrap_or_else(|| parent.clone())
        }).collect();
        let mode = cx.default_global::<TeamModes>().settings.entry(id).or_default();
        mode.owner = Some(owner.downgrade());
        if mode.models.iter().map(|model| &model.id).ne(models.iter().map(|model| &model.id)) {
            mode.shared = None;
            mode.confirmed = None;
        }
        mode.follow_parent = models.iter().all(|model| model.id == parent.id && model.effort == parent.effort
            && model.context_window == parent.context_window && model.speed == parent.speed);
        mode.models = models;
        persist(id, cx);
        cx.notify(owner.entity_id());
        Ok(())
    }
}

impl EventEmitter<gpui::DismissEvent> for TeamPanel {}
impl Focusable for TeamPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle { self.focus.clone() }
}

fn panel_setting_label(text: impl Into<SharedString>) -> Label {
    Label::new(text).size(LabelSize::Default)
}

fn panel_hint(text: impl Into<SharedString>) -> Label {
    Label::new(text)
        .size(LabelSize::Custom(rems_from_px(13.)))
        .color(Color::Muted)
}

fn team_member_label(worker: usize, cx: &App) -> Div {
    h_flex()
        .flex_none()
        .gap_1p5()
        .child(panel_setting_label(format!("成员 {worker}")).weight(gpui::FontWeight::MEDIUM))
        .child(div().size(px(8.)).rounded_full().bg(member_accent(worker, cx)))
}

fn mode_option(
    id: &'static str,
    title: &'static str,
    summary: String,
    selected: bool,
    disabled: bool,
    badge: Option<(&'static str, Color)>,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> ButtonLike {
    let title_color = if disabled {
        Color::Disabled
    } else if selected {
        Color::Accent
    } else {
        Color::Default
    };
    ButtonLike::new(id)
        .full_width()
        .size(ButtonSize::Medium)
        .auto_height()
        .tab_index(0_isize)
        .style(ButtonStyle::OutlinedGhost)
        .selected_style(ButtonStyle::Tinted(TintColor::Accent))
        .toggle_state(selected)
        .disabled(disabled)
        .aria_label(format!("{title}，{summary}"))
        .on_click(on_click)
        .child(
            v_flex()
                .w_full()
                .min_w_0()
                .items_start()
                .text_left()
                .py_2()
                .gap_1()
                .child(
                    h_flex()
                        .w_full()
                        .justify_between()
                        .gap_2()
                        .child(
                            Label::new(title)
                                .size(LabelSize::Custom(rems_from_px(15.)))
                                .weight(gpui::FontWeight::SEMIBOLD)
                                .color(title_color),
                        )
                        .when(selected && !disabled, |row| {
                            row.child(Icon::new(IconName::Check).size(IconSize::Small).color(Color::Accent))
                        })
                        .when(disabled, |row| {
                            let (badge_label, badge_color) = badge.unwrap_or(("不可用", Color::Muted));
                            row.child(Label::new(badge_label).size(LabelSize::Small).color(badge_color))
                        }),
                )
                .child(
                    Label::new(summary)
                        .size(LabelSize::Custom(rems_from_px(13.)))
                        .color(Color::Muted),
                ),
        )
}

impl Render for TeamPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(owner) = self.owner.upgrade() else { return div().into_any_element() };
        let source = owner.read(cx);
        let mode = settings(source, cx);
        let analysis = analyzing(source, cx);
        let latest = latest_round(source, cx);
        let needs_confirmation = continuation(source, cx).is_err() || mode.is_some_and(|mode| mode.fresh && latest.is_some());
        let shared = match mode {
            Some(TeamSettings { shared: Some(messages), .. }) => format!("已选 {} 条", messages.len()),
            Some(mode) if mode.reselect => "请重新选择".to_owned(),
            Some(mode) if mode.fresh => "不继承旧协作".to_owned(),
            Some(_) if latest.is_some() => "仅本协作链".to_owned(),
            Some(mode) if mode.follow_parent || parent_model(source, cx).is_ok_and(|id| mode.models.iter().all(|model| model.id == id)) => "继承当前对话".to_owned(),
            _ => "仅本次请求".to_owned(),
        };
        let exit_owner = self.owner.clone();
        let selected_root = default_root(source, cx);
        let using_input_root = analysis
            && selected_root.is_some_and(|root| agent::collaboration::is_input_root(root));
        let deliver_ready = source.team_capabilities.ready();
        let deliver_probing = source.team_capabilities.probing();
        let notice = source.team_capabilities.projfs_notice(cx).cloned();
        let unavailable_reason = (!deliver_ready && !deliver_probing && notice.is_none())
            .then(|| source.team_capabilities.reason());
        let deliver_badge = match &notice {
            Some(ProjFsSetup::Enabling) => Some(("启用中…", Color::Accent)),
            Some(ProjFsSetup::StillRunning) => Some(("等待超时", Color::Warning)),
            Some(ProjFsSetup::RestartRequired) => Some(("需重启生效", Color::Warning)),
            Some(_) => Some(("需启用 ProjFS", Color::Warning)),
            None if deliver_probing => Some(("检测中…", Color::Muted)),
            None => None,
        };
        let project = project_picker(self.owner.clone(), false)
            .trigger(
                project_button(selected_root.map(PathBuf::as_path))
                    .size(ButtonSize::Medium)
                    .label_size(LabelSize::Default),
            )
            .with_handle(self.project_menu.clone())
            .anchor(gpui::Anchor::TopRight);
        let mut tab_index = 0;
        let counts = [2usize, 3, 4].map(|count| {
            ToggleButtonSimple::new(count.to_string(), cx.listener(move |this, _, _, cx| {
                if this.count != count {
                    this.count = count;
                    this.save_members(cx);
                }
            }))
        });
        // Match the medium outlined buttons' padding and one-pixel border.
        let content_inset = DynamicSpacing::Base08.rems(cx) * window.rem_size() + px(1.);
        let member_row_bg = cx.theme().colors().element_background.opacity(0.45);
        let border_variant = cx.theme().colors().border_variant;
        v_flex()
            .id("team-panel")
            .track_focus(&self.focus)
            .occlude()
            .elevation_2(cx)
            .border_color(cx.theme().colors().border)
            .w(rems(28.))
            .max_w(vw(0.95, window))
            .max_h(vh(0.8, window))
            .overflow_y_scroll()
            .p_3()
            .gap_2p5()
            .on_mouse_down_out(cx.listener(|this, _: &gpui::MouseDownEvent, _, cx| {
                if !this.project_menu.is_deployed()
                    && !this.selectors.iter().any(|selector| selector.read(cx).is_open())
                {
                    cx.emit(gpui::DismissEvent);
                }
            }))
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| {
                cx.stop_propagation();
                cx.emit(gpui::DismissEvent);
            }))
            .child(
                h_flex()
                    .px(content_inset)
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(
                                Label::new("协作设置")
                                    .size(LabelSize::Large)
                                    .weight(gpui::FontWeight::SEMIBOLD),
                            )
                            .child(
                                IconButton::new("team-permissions-info", IconName::Info)
                                    .style(ButtonStyle::Transparent)
                                    .icon_size(IconSize::Small)
                                    .icon_color(Color::Muted)
                                    .aria_label("权限与数据说明")
                                    .tooltip(Tooltip::text(
                                        "终端、MCP、联网检索和目录外访问遵循 Agent 权限设置；资料及工具结果会发送至所选模型。",
                                    )),
                            ),
                    )
                    .child(
                        IconButton::new("close-team-panel", IconName::Close)
                            .icon_size(IconSize::Small)
                            .icon_color(Color::Muted)
                            .aria_label("关闭协作设置")
                            .tab_index(0_isize)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(gpui::DismissEvent))),
                    ),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        v_flex()
                            .gap_1p5()
                            .child(mode_option(
                                "team-deliver",
                                "隔离协作",
                                "独立副本并行修改 · 自动合并回写，支持回滚".to_owned(),
                                !analysis,
                                !deliver_ready,
                                deliver_badge,
                                cx.listener(|this, _, window, cx| this.choose_mode(CollaborationMode::Deliver, window, cx)),
                            ))
                            .when_some(notice, |section, status| {
                                section.child(self.render_projfs_notice(status, content_inset, cx))
                            })
                            .when_some(unavailable_reason, |section, reason| {
                                section.child(
                                    h_flex()
                                        .w_full()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .rounded_md()
                                        .border_1()
                                        .border_color(border_variant)
                                        .bg(member_row_bg)
                                        .px(content_inset)
                                        .py_1p5()
                                        .child(
                                            div().min_w_0().flex_1().child(
                                                Label::new(reason)
                                                    .size(LabelSize::Small)
                                                    .color(Color::Muted),
                                            ),
                                        )
                                        .when(source.team_capabilities.probe_failed(), |row| {
                                            row.child(Self::recheck_button(cx))
                                        }),
                                )
                            })
                            .child(mode_option(
                                "team-analysis",
                                "共享协作",
                                "共用目录直接读写 · 改动即时生效，无合并回滚，汇总结果".to_owned(),
                                analysis,
                                false,
                                None,
                                cx.listener(|this, _, window, cx| this.choose_mode(CollaborationMode::Investigate, window, cx)),
                            )),
                    )
                    .when_some(mode, |section, mode| {
                        section.child(
                            v_flex()
                                .gap_1p5()
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            h_flex()
                                                .gap_1p5()
                                                .child(
                                                    Button::new("continue-team", if needs_confirmation { "确认共享并继续" } else { "继续上轮" })
                                                        .tab_index(0_isize)
                                                        .size(ButtonSize::Medium)
                                                        .label_size(LabelSize::Default)
                                                        .style(ButtonStyle::OutlinedGhost)
                                                        .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                                                        .disabled(latest.is_none())
                                                        .toggle_state(latest.is_some() && !mode.fresh && !needs_confirmation)
                                                        .on_click(cx.listener(|this, _, _, cx| this.choose_round(false, cx))),
                                                )
                                                .child(
                                                    Button::new("fresh-team", "新建协作")
                                                        .tab_index(0_isize)
                                                        .size(ButtonSize::Medium)
                                                        .label_size(LabelSize::Default)
                                                        .style(ButtonStyle::OutlinedGhost)
                                                        .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                                                        .toggle_state(mode.fresh)
                                                        .on_click(cx.listener(|this, _, _, cx| this.choose_round(true, cx))),
                                                ),
                                        )
                                        .child(
                                            Button::new("exit-team", "退出协作")
                                                .tab_index(0_isize)
                                                .size(ButtonSize::Medium)
                                                .label_size(LabelSize::Default)
                                                .style(ButtonStyle::Subtle)
                                                .on_click(move |_, window, cx| {
                                                    exit_owner.update(cx, |source, cx| source.disable_team(window, cx)).log_err();
                                                }),
                                        ),
                                )
                                .when_some(latest.as_ref(), |section, round| {
                                    section
                                        .child(
                                            Button::new("reopen-team-board", format!("查看协作看板 · 共 {} 轮", round.number()))
                                                .full_width()
                                                .size(ButtonSize::Medium)
                                                .label_size(LabelSize::Default)
                                                .tab_index(0_isize)
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    let result = this.owner.update(cx, |source, cx| show_chain(source, window, cx));
                                                    match result.and_then(|result| result) {
                                                        Ok(()) => cx.emit(gpui::DismissEvent),
                                                        Err(error) => { this.error = Some(error.to_string()); cx.notify(); }
                                                    }
                                                })),
                                        )
                                        .child(div().px(content_inset).child(panel_hint("继续将向下方成员共享历轮协作记录；新建不继承旧协作。")))
                                }),
                        )
                    }),
            )
            .child(ui::Divider::horizontal())
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        h_flex()
                            .px(content_inset)
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(panel_setting_label("成员数量"))
                            .child(
                                ToggleButtonGroup::single_row("team-count", counts)
                                    .style(ToggleButtonGroupStyle::Outlined)
                                    .size(ToggleButtonGroupSize::Medium)
                                    .label_size(LabelSize::Default)
                                    .tab_index(&mut tab_index)
                                    .selected_index(self.count - 2)
                                    .width(rems(9.)),
                            ),
                    )
                    .child(
                        v_flex()
                            .gap_1p5()
                            .children(self.selectors.iter().take(self.count).enumerate().map(|(index, selector)| {
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .px(content_inset)
                                    .py_1()
                                    .rounded_md()
                                    .bg(member_row_bg)
                                    .child(team_member_label(index + 1, cx))
                                    .child(div().min_w_0().overflow_hidden().child(selector.clone()))
                            })),
                    ),
            )
            .child(ui::Divider::horizontal())
            .child(
                v_flex()
                    .px(content_inset)
                    .gap_1p5()
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(panel_setting_label(if analysis { "工作目录" } else { "目标项目" }))
                            .child(div().min_w_0().child(project)),
                    )
                    .when(analysis && selected_root.is_none(), |section| {
                        section.child(panel_hint("请选择共享工作目录，成员将直接读写该目录。"))
                    })
                    .when(using_input_root, |section| {
                        section.child(panel_hint("「仅本轮输入」使用共享临时目录，不挂载原项目。"))
                    })
                    .when(!analysis, |section| {
                        section.child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(panel_setting_label("共享历史消息"))
                                .child(
                                    Button::new("team-share", shared.clone())
                                        .size(ButtonSize::Medium)
                                        .label_size(LabelSize::Default)
                                        .aria_label(format!("选择共享历史消息，{shared}"))
                                        .tab_index(0_isize)
                                        .end_icon(Icon::new(IconName::ChevronRight).size(IconSize::XSmall).color(Color::Muted))
                                        .disabled(mode.is_none())
                                        .when(mode.is_none(), |button| button.tooltip(Tooltip::text("开启协作后可选择共享消息")))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            let result = this.owner.update(cx, |source, cx| open_share(source, window, cx));
                                            match result.and_then(|result| result) {
                                                Ok(()) => cx.emit(gpui::DismissEvent),
                                                Err(error) => { this.error = Some(error.to_string()); cx.notify(); }
                                            }
                                        })),
                                ),
                        )
                    }),
            )
            .children(self.error.clone().map(|error| {
                div().px(content_inset).child(
                    Label::new(error)
                        .size(LabelSize::Custom(rems_from_px(13.)))
                        .color(Color::Error),
                )
            }))
            .into_any_element()
    }
}

fn roots(source: &ThreadView, cx: &App) -> Vec<PathBuf> {
    source.thread.read(cx).project().read(cx).visible_worktrees(cx)
        .map(|tree| tree.read(cx).abs_path().to_path_buf()).collect()
}

fn show_board(source: &ThreadView, view: Entity<CollaborationView>, window: &mut Window, cx: &mut App) -> Result<()> {
    let workspace = source.workspace.upgrade().context("工作区已关闭")?;
    ensure!(workspace.update(cx, |workspace, cx| {
        workspace.activate_item(&view, true, true, window, cx)
            || workspace.add_item_to_center(Box::new(view), window, cx)
    }), "无法打开中央编辑区，请聚焦代码标签后重试");
    Ok(())
}

pub(crate) fn show_active(source: &ThreadView, window: &mut Window, cx: &mut App) -> Result<()> {
    let session: &str = &source.session_id.0;
    let view = cx.try_global::<ActiveTeams>().and_then(|teams| teams.0.get(session))
        .cloned().context("本轮协作已结束")?;
    show_board(source, view, window, cx)
}

fn trusted_local_project(project: &Project, cx: &App) -> bool {
    project.is_local() && !TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx)
}

pub(crate) fn can_open_history(source: &ThreadView, cx: &App) -> bool {
    let project = source.thread.read(cx).project().read(cx);
    source.parent_session_id.is_none()
        && source.as_native_thread(cx).is_some_and(|thread| !thread.read(cx).is_subagent())
        && trusted_local_project(project, cx)
}

pub(crate) fn open_history(source: &ThreadView, window: &mut Window, cx: &mut Context<ThreadView>) -> Result<()> {
    ensure!(can_open_history(source, cx), "请在受信任的本地项目主会话中查看协作历史");
    let mut roots = roots(source, cx);
    roots.push(input_root(&source.session_id.0));
    let root = settings(source, cx).and_then(|mode| mode.root.as_ref())
        .filter(|path| roots.contains(path)).or_else(|| roots.first()).context("请先打开本地项目")?.clone();
    let view = new_board(source, None, window, cx);
    view.update(cx, |view, cx| {
        view.history_root = Some(root);
        view.history_roots = roots;
        view.history_action(None, cx);
    });
    show_board(source, view, window, cx)
}

pub(crate) fn open_share(source: &ThreadView, window: &mut Window, cx: &mut Context<ThreadView>) -> Result<()> {
    let mode = settings(source, cx).context("请先启用协作")?;
    ensure!(mode.mode == CollaborationMode::Deliver, "分析仅共享明确选择的本轮资料或同一分析链简报");
    let root = mode.root.clone().context("请先选择协作项目")?;
    ensure!(ready_roots(source, cx).contains(&root), "协作目录无法隔离");
    let recipients = mode.members(source, cx)?.iter().map(|model| model.id.to_string()).collect();
    let history = conversation_history(source, cx);
    ensure!(!history.is_empty(), "当前对话没有可共享的消息");
    let view = new_board(source, Some(parent_model(source, cx)?), window, cx);
    view.update(cx, |view, _| {
        view.recipients = recipients;
        view.share_root = Some(root);
        view.history = history;
    });
    show_board(source, view, window, cx)
}

fn conversation_history(source: &ThreadView, cx: &App) -> Vec<String> {
    source.thread.read(cx).entries().iter().filter_map(|entry| match entry {
        AgentThreadEntry::UserMessage(_) => Some(entry.to_markdown(cx)),
        AgentThreadEntry::AssistantMessage(message) => {
            let text = message.chunks.iter().filter_map(|chunk| match chunk {
                AssistantMessageChunk::Message { block, .. } => Some(block.to_markdown(cx)),
                AssistantMessageChunk::Thought { .. } => None,
            }).collect::<Vec<_>>().join("\n");
            (!text.trim().is_empty()).then(|| format!("助手：{text}"))
        }
        _ => None,
    }).collect()
}

fn parent_model(source: &ThreadView, cx: &App) -> Result<acp_thread::AgentModelId> {
    source.as_native_thread(cx).and_then(|thread| {
        thread.read(cx).model().map(agent::LanguageModels::model_id)
    }).context("请先选择主代理模型")
}

fn new_board(
    source: &ThreadView,
    parent_model: Option<acp_thread::AgentModelId>,
    window: &mut Window,
    cx: &mut Context<ThreadView>,
) -> Entity<CollaborationView> {
    let owner = cx.weak_entity();
    let project = source.thread.read(cx).project().downgrade();
    let session = source.session_id.0.to_string();
    cx.new(|cx| CollaborationView {
        focus: cx.focus_handle(), owner, project, parent_model,
        history_root: None, history_roots: Vec::new(), history: Vec::new(), selected: Default::default(),
        recipients: Vec::new(), share_root: None,
        error: None, records: Vec::new(), maintenance: false, notice: None, page: 0,
        section: BoardSection::Tasks, expanded_task: None, runtime_expanded: false,
        viewing_member: None, details_scroll: gpui::ScrollHandle::new(),
        transcript_host: TranscriptHost::new(source, cx),
        shared: SharedBoard::default(), rounds: RoundBrowser::default(),
        selection_view: {
            let board = cx.weak_entity();
            cx.new(|_| BoardSelectionView(board))
        },
        worker_sessions: Vec::new(),
        worker_observers: Vec::new(), waiting: Vec::new(), summarizing: false,
        control: None, run: None, session, update: cx.new(|cx| Editor::single_line(window, cx)),
    })
}

#[derive(Default)]
struct ActiveTeams(std::collections::HashMap<String, Entity<CollaborationView>>);
impl Global for ActiveTeams {}

#[derive(Default)]
struct ChainBoards(std::collections::HashMap<(gpui::EntityId, String, String), WeakEntity<CollaborationView>>);
impl Global for ChainBoards {}

#[derive(Default)]
struct RoundBrowser {
    restored: Option<(Arc<Snapshot>, Vec<Round>)>,
    viewing: Option<Arc<Snapshot>>,
    loading: Option<Task<()>>,
}

fn chain_board(source: &ThreadView, previous: &[Round], window: &mut Window, cx: &mut Context<ThreadView>) -> Result<Entity<CollaborationView>> {
    let model = parent_model(source, cx)?;
    let Some(first) = previous.last() else { return Ok(new_board(source, Some(model), window, cx)) };
    let workspace = source.workspace.upgrade().context("原工作区已关闭")?;
    let key = (workspace.entity_id(), source.session_id.0.to_string(), first.id().to_owned());
    let boards = &mut cx.default_global::<ChainBoards>().0;
    boards.retain(|_, view| view.upgrade().is_some());
    if let Some(view) = boards.get(&key).and_then(WeakEntity::upgrade) {
        ensure!(!view.read(cx).maintenance, "协作记录正在维护，请稍后重试");
        let owner = cx.weak_entity();
        view.update(cx, |board, cx| {
            board.owner = owner;
            board.parent_model = Some(model);
            board.project = source.thread.read(cx).project().downgrade();
            board.transcript_host = TranscriptHost::new(source, cx);
        });
        return Ok(view);
    }
    let view = new_board(source, Some(model), window, cx);
    cx.default_global::<ChainBoards>().0.insert(key, view.downgrade());
    Ok(view)
}

fn show_chain(source: &ThreadView, window: &mut Window, cx: &mut Context<ThreadView>) -> Result<()> {
    if is_active(&source.session_id.0, cx) { return show_active(source, window, cx); }
    source.validate_team_session(cx)?;
    let root = settings(source, cx).and_then(|mode| mode.root.as_ref()).context("请先选择协作项目")?;
    ensure!(ready_roots(source, cx).contains(root), "原协作项目不可用");
    let latest = latest_round(source, cx).context("未找到本对话的协作记录")?;
    if latest.mode() == CollaborationMode::Deliver {
        ensure!(matches!(source.team_capabilities.results.get(root), Some(Availability::Ready(selection)) if latest.matches_root(selection)),
            "原协作目录已被替换，请核对项目");
    }
    let thread = source.as_native_thread(cx).context("原主会话已关闭")?;
    let rounds = latest.chain(thread.read(cx))?;
    let view = chain_board(source, &rounds, window, cx)?;
    view.update(cx, |board, cx| {
        if board.current_snapshot().is_none_or(|state| state.id != latest.id()) {
            board.load_round(latest, Some(rounds.into_iter().skip(1).collect()), cx);
        } else {
            board.select_round(None, cx);
        }
    });
    show_board(source, view, window, cx)
}

fn latest_round(source: &ThreadView, cx: &App) -> Option<Round> {
    let mode = settings(source, cx)?;
    let project = mode.root.as_deref()?;
    let owner = source.as_native_thread(cx)?;
    owner.read(cx).collaboration_rounds(project).find(|round| round.mode() == mode.mode)
}

fn recipients(parent: &acp_thread::AgentModelId, models: &[MemberModel]) -> Vec<String> {
    std::iter::once(parent.to_string()).chain(models.iter().map(|model| model.id.to_string())).collect()
}

fn continuation(source: &ThreadView, cx: &App) -> Result<Option<Round>, &'static str> {
    let Some(mode) = settings(source, cx) else { return Ok(None) };
    if mode.reselect && mode.shared.is_none() { return Err("请在协作设置重新选择共享历史、确认继续或新建协作"); }
    if mode.fresh || mode.shared.is_some() { return Ok(None); }
    let Some(latest) = latest_round(source, cx) else { return Ok(None) };
    if mode.mode == CollaborationMode::Deliver
        && let Some(Availability::Ready(selection)) = mode.root.as_ref().and_then(|root| source.team_capabilities.results.get(root))
        && !latest.matches_root(selection)
    {
        return Err("原协作目录已被替换，请确认目标项目并新建协作");
    }
    let parent = parent_model(source, cx).map_err(|_| "请先选择主代理模型")?;
    let models = mode.members(source, cx).map_err(|_| "请先确认协作模型")?;
    if !latest.same_recipients(parent.as_str(), &models)
        && !mode.confirmed.as_ref().is_some_and(|(id, approved)| id == latest.id() && *approved == recipients(&parent, &models))
    {
        return Err("接收模型已变更，请在协作设置确认共享并继续，或新建协作");
    }
    Ok(Some(latest))
}

pub(crate) enum TeamInput {
    Configure,
    SelectProject,
    Start,
    Continue(u64),
    Blocked(&'static str),
    Update(Arc<Run>),
}

impl TeamInput {
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::Configure => "打开协作设置",
            Self::SelectProject => "选择本次协作项目",
            Self::Start => "发送协作任务",
            Self::Continue(_) => "继续上轮协作",
            Self::Blocked(reason) => reason,
            Self::Update(_) => "补充协作需求",
        }
    }
}

pub(crate) fn team_input(source: &ThreadView, cx: &Context<ThreadView>) -> Option<TeamInput> {
    let session: &str = &source.session_id.0;
    let active = cx.try_global::<ActiveTeams>().and_then(|teams| teams.0.get(session));
    let mode = settings(source, cx);
    let text = source.message_editor.read(cx).text(cx);
    if active.is_none() && mode.is_none() {
        if text.split_whitespace().next() != Some("/team") || source.as_native_connection(cx).is_none() { return None; }
        // A slash command is a single run, not an opt-in for all subsequent messages.
        return Some(if task_text(&text).is_empty() {
            TeamInput::Blocked("请在 /team 后输入本次协作任务，或在模式菜单中选择 Team")
        } else if source.validate_team_session(cx).is_err() {
            TeamInput::Blocked("请先切换到 Agent 模式再使用 /team")
        } else if draft_root(source, cx).is_none() {
            TeamInput::SelectProject
        } else {
            TeamInput::Start
        });
    }
    let ready = mode.and_then(|mode| mode.root.as_ref())
        .is_some_and(|root| selectable_roots(source, TeamProjectTarget::Settings, cx).contains(root));
    if text.trim_start().starts_with('/') {
        if text.split_whitespace().next() != Some("/team") {
            return analyzing(source, cx).then_some(TeamInput::Blocked("共享协作不执行其他斜杠命令，请先退出协作"));
        }
        if (active.is_none() && !ready) || task_text(&text).is_empty() { return Some(TeamInput::Configure); }
    }
    let Some(active) = active else {
        if source.validate_team_session(cx).is_err() {
            return Some(TeamInput::Blocked("当前会话无法执行协作，请重新选择 Team 或退出协作"));
        }
        if mode.is_some_and(|mode| mode.root.is_none()) { return Some(TeamInput::Configure); }
        if !ready { return Some(TeamInput::Blocked("原协作目录不可用，请重新检测或选择目录")); }
        return Some(match continuation(source, cx) {
            Ok(Some(round)) => TeamInput::Continue(round.number().saturating_add(1)),
            Ok(None) => TeamInput::Start,
            Err(reason) => TeamInput::Blocked(reason),
        });
    };
    let view = active.read(cx);
    if view.summarizing || view.run.as_ref().is_some_and(|run| !run.snapshot().phase.accepts_updates()) {
        return Some(TeamInput::Blocked("本轮协作正在收尾或汇总，请结束后再发送"));
    }
    if view.owner.upgrade().is_none_or(|owner| owner.entity_id() != cx.entity_id())
        || view.control.as_ref().is_none_or(Control::stopped)
    {
        return Some(TeamInput::Blocked("本轮协作暂不接受补充需求"));
    }
    if view.worker_sessions.is_empty() {
        return Some(TeamInput::Blocked("正在启动协作成员"));
    }
    match &view.run {
        Some(run) if run.snapshot().phase.accepts_updates() && !run.remaining().is_zero() => {
            Some(TeamInput::Update(run.clone()))
        }
        _ => Some(TeamInput::Blocked("本轮协作暂不接受补充需求")),
    }
}

fn phase_name(phase: Phase) -> &'static str {
    match phase {
        Phase::Preparing => "准备中", Phase::Running => "协作中", Phase::Waiting => "等待输入",
        Phase::Freezing => "冻结候选", Phase::Delivering => "交付复核",
        Phase::Cleaning => "清理中", Phase::Stopping => "停止中", Phase::Cancelled => "已停止",
        Phase::Completed => "已交付", Phase::Recovery => "待恢复",
    }
}

pub(crate) fn is_active(session: &str, cx: &App) -> bool {
    cx.try_global::<ActiveTeams>().is_some_and(|teams| teams.0.contains_key(session))
}

pub(crate) fn active_summary(session: &str, cx: &App) -> Option<String> {
    let view = cx.try_global::<ActiveTeams>()?.0.get(session)?.read(cx);
    let Some(run) = &view.run else { return Some(view.pending_label().into()) };
    let snapshot = run.snapshot();
    let phase = view.status(&snapshot);
    if phase == phase_name(Phase::Running) {
        Some(format!("协作中 {}", task_counts(&snapshot)))
    } else {
        Some(format!("协作 · {phase}"))
    }
}

fn task_by_id(state: &Snapshot, id: u64) -> Option<&Assignment> {
    let index = state.tasks.binary_search_by_key(&id, |task| task.id).ok()?;
    state.tasks.get(index)
}

fn task_counts(state: &Snapshot) -> String {
    let done = state.tasks.iter().filter(|task| task.done).count();
    format!("{done}/{}", state.tasks.len())
}

fn task_progress(state: &Snapshot) -> String {
    let available = state.tasks.iter().filter(|task| !task.done && task.owner.is_none()).count();
    let mut progress = format!("已完成 {} 项", task_counts(state));
    if available > 0 && state.phase.accepts_updates() {
        progress.push_str(&format!(" · {available} 项待认领"));
    }
    progress
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BoardSection {
    Tasks,
    Shared,
    Details,
}

fn unresolved(thread: &AcpThread) -> bool {
    thread.pending_permission_requests().next().is_some() || thread.entries().iter().any(|entry| {
        matches!(entry, AgentThreadEntry::Elicitation(id) if thread.elicitation(id).is_some_and(|(_, item)| matches!(&item.status, acp_thread::ElicitationStatus::Pending { .. })))
    })
}

struct MemberSession {
    opener: FocusHandle,
    transcript: MemberTranscript,
}

impl MemberSession {
    fn new(worker: &Entity<AcpThread>, host: &TranscriptHost, cx: &mut App) -> Self {
        Self {
            opener: cx.focus_handle().tab_stop(true),
            transcript: MemberTranscript::new(worker, host, cx),
        }
    }
}

struct CollaborationView {
    session: String,
    rounds: RoundBrowser,
    control: Option<Control>,
    run: Option<Arc<Run>>,
    update: Entity<Editor>,
    focus: FocusHandle,
    owner: WeakEntity<ThreadView>,
    project: WeakEntity<Project>,
    parent_model: Option<acp_thread::AgentModelId>,
    history_root: Option<PathBuf>,
    history_roots: Vec<PathBuf>,
    history: Vec<String>,
    selected: std::collections::BTreeSet<usize>,
    recipients: Vec<String>,
    share_root: Option<PathBuf>,
    error: Option<String>,
    records: Vec<HistoryEntry>,
    maintenance: bool,
    notice: Option<String>,
    page: usize,
    section: BoardSection,
    expanded_task: Option<u64>,
    runtime_expanded: bool,
    viewing_member: Option<usize>,
    details_scroll: gpui::ScrollHandle,
    shared: SharedBoard,
    selection_view: Entity<BoardSelectionView>,
    transcript_host: TranscriptHost,
    worker_sessions: Vec<MemberSession>,
    worker_observers: Vec<gpui::Subscription>,
    waiting: Vec<bool>,
    summarizing: bool,
}

pub(crate) fn task_text(input: &str) -> &str {
    let input = input.trim_start();
    if input.split_whitespace().next() == Some("/team") {
        input.strip_prefix("/team").unwrap_or(input).trim_start()
    } else { input }
}

fn requested_members(source: &ThreadView, cx: &App) -> Result<Vec<MemberModel>> {
    if let Some(mode) = settings(source, cx) {
        return mode.members(source, cx);
    }
    let parent = source.as_native_thread(cx).context("主会话不存在")?;
    Ok(vec![MemberModel::from_parent(parent.read(cx))?; 2])
}

pub(crate) fn start(source: &ThreadView, window: &mut Window, cx: &mut Context<ThreadView>) -> Result<()> {
    ensure!(!is_active(&source.session_id.0, cx), "当前对话已有协作任务");
    let launch = Launch::from_composer(source, window, cx)?;
    let view = chain_board(source, &launch.round.previous, window, cx)?;
    view.update(cx, |view, cx| view.start(launch, cx));
    Ok(())
}

pub(crate) struct ParentSubmission {
    pub connection: Rc<agent::NativeAgentConnection>,
    pub dispatch: Dispatch,
    pub finished: oneshot::Sender<Result<acp::StopReason>>,
    pub retry: Retry,
}

#[derive(Clone)]
struct RoundRequest {
    mode: CollaborationMode,
    thread_id: Option<ThreadId>,
    previous: Vec<Round>,
}

fn request_mode(settings: Option<&TeamSettings>, root: &Path) -> CollaborationMode {
    if let Some(settings) = settings { return settings.mode; }
    if agent::collaboration::is_input_root(root) { CollaborationMode::Investigate } else { CollaborationMode::Deliver }
}

impl RoundRequest {
    fn validate(&self, source: &ThreadView, root: &Path, models: &[MemberModel], cx: &App) -> Result<Vec<MemberModel>> {
        let mode = settings(source, cx);
        let current_models = requested_members(source, cx)?;
        // A one-shot retry belongs to the submitted request, not to the next draft.
        ensure!(mode.map(|_| source.root_thread_id) == self.thread_id
            && request_mode(mode, root) == self.mode
            && mode.is_none_or(|mode| mode.root.as_deref() == Some(root))
            && current_models.iter().map(|member| &member.id).eq(models.iter().map(|member| &member.id)),
            "协作配置已改变，请重新发送");
        let latest = continuation(source, cx).map_err(|reason| anyhow::anyhow!("{reason}"))?;
        ensure!(latest.as_ref() == self.previous.first(), "上轮协作已改变，请重新发送");
        let owner = source.as_native_thread(cx).context("原主会话已关闭")?;
        if let Some(latest) = latest {
            ensure!(latest.chain(owner.read(cx))? == self.previous, "原协作历史已改变，请重新发送");
        }
        Ok(current_models)
    }
}

pub(crate) struct Retry {
    board: Entity<CollaborationView>,
    round: RoundRequest,
    root: PathBuf,
    files: FilePolicy,
    task: String,
    context: Arc<[String]>,
    inherit_history: bool,
    models: Vec<MemberModel>,
    window: gpui::AnyWindowHandle,
}

pub(crate) fn retry(source: &ThreadView, cx: &mut Context<ThreadView>) -> Result<bool> {
    let parent = source.thread.read(cx);
    ensure!(!is_active(&source.session_id.0, cx), "请等待本轮协作结束后再重试");
    let Some((id, retry)) = &source.team_retry else { return Ok(false) };
    if parent.latest_submission_id() != Some(*id) { return Ok(false); }
    let record = parent.submission(*id).context("原协作请求已释放，请重新发送")?;
    let acp_thread::SubmissionState::Accepted { receipt, .. } = &record.state else {
        anyhow::bail!("原协作请求未被接受，请重新发送");
    };
    ensure!(ready_roots(source, cx).contains(&retry.root), "原协作目录尚不可用");
    ensure!(settings(source, cx).is_none_or(|mode| mode.shared.is_none()), "历史共享设置已改变，请确认后重新发送");
    retry.files.ensure_current(parent.project().read(cx), &retry.root, cx)?;
    let models = retry.round.validate(source, &retry.root, &retry.models, cx)?;
    let launch = Launch {
        origin: LaunchOrigin::Retry(receipt.message_id.clone()), round: retry.round.clone(),
        connection: source.as_native_connection(cx).context("需要原生会话")?,
        parent: source.thread.clone(),
        app: source.workspace.upgrade().context("原工作区已关闭")?.read(cx).app_state().clone(),
        root: retry.root.clone(), files: retry.files.clone(), task: retry.task.clone(),
        context: retry.context.clone(), inherit_history: retry.inherit_history, models, window: retry.window,
        content: Task::ready(Ok((record.content.to_vec(), Vec::new()))),
    };
    retry.board.update(cx, |view, cx| view.start(launch, cx));
    Ok(true)
}

enum LaunchOrigin {
    Draft(String, Vec<acp::ContentBlock>),
    Retry(acp::MessageId),
}

struct Launch {
    origin: LaunchOrigin,
    round: RoundRequest,
    connection: Rc<agent::NativeAgentConnection>,
    parent: Entity<AcpThread>,
    app: Arc<AppState>,
    root: PathBuf,
    files: FilePolicy,
    task: String,
    context: Arc<[String]>,
    inherit_history: bool,
    models: Vec<MemberModel>,
    content: Task<Result<(Vec<acp::ContentBlock>, Vec<Entity<language::Buffer>>)>>,
    window: gpui::AnyWindowHandle,
}

fn validate_materials(files: &FilePolicy, content: &[acp::ContentBlock], project: &Project, cx: &App) -> Result<()> {
    if files.mode() != CollaborationMode::Investigate { return Ok(()); }
    for block in content {
        let uri = match block {
            acp::ContentBlock::Text(_) => continue,
            acp::ContentBlock::Resource(resource) => match &resource.resource {
                acp::EmbeddedResourceResource::TextResourceContents(text) => MentionUri::parse(&text.uri, PathStyle::local())?,
                _ => anyhow::bail!("共享协作只支持文本资料和图片"),
            },
            acp::ContentBlock::Image(image) => {
                let Some(uri) = &image.uri else { continue };
                let uri = MentionUri::parse(uri, PathStyle::local())?;
                if matches!(uri, MentionUri::PastedImage { .. }) { continue; }
                uri
            }
            _ => anyhow::bail!("请移除外部或未解析的附件"),
        };
        let path = match uri {
            MentionUri::File { abs_path } | MentionUri::Symbol { abs_path, .. }
            | MentionUri::Selection { abs_path: Some(abs_path), .. } => abs_path,
            MentionUri::Directory { .. } => continue,
            _ => anyhow::bail!("请明确选择本地文件、目录或选区，不支持外部资源或会话引用"),
        };
        files.check_material(&path, project, cx)?;
    }
    Ok(())
}

impl Launch {
    fn from_composer(source: &ThreadView, window: &Window, cx: &mut App) -> Result<Self> {
        let root = draft_root(source, cx).context("请先选择协作项目")?.clone();
        let models = requested_members(source, cx)?;
        ensure!((2..=4).contains(&models.len()), "请在协作设置中选择 2–4 名成员");
        let mode = settings(source, cx);
        let choice = request_mode(mode, &root);
        let shared = mode.filter(|mode| mode.mode == CollaborationMode::Deliver).and_then(|mode| mode.shared.as_deref());
        let parent_id = parent_model(source, cx)?;
        let native = source.as_native_thread(cx).context("主会话不存在")?;
        let latest = continuation(source, cx).map_err(|reason| anyhow::anyhow!("{reason}"))?;
        let previous = latest.as_ref().map(|round| round.chain(native.read(cx))).transpose()?.unwrap_or_default();
        let same_model = models.iter().all(|model| model.id == parent_id);
        let inherit_history = choice == CollaborationMode::Deliver && shared.is_none() && same_model && match &latest {
            Some(round) => round.same_recipients(parent_id.as_str(), &models),
            None => !mode.is_some_and(|mode| mode.fresh) && !native.read(cx).has_collaboration_request(),
        };
        let round = RoundRequest { mode: choice, thread_id: mode.map(|_| source.root_thread_id), previous };
        let mut context = shared.into_iter().flatten()
            .map(|message| format!("Selected conversation history (background):\n{message}"))
            .collect::<Vec<_>>();
        ensure!(ready_roots(source, cx).contains(&root), "目标目录已移除或无法隔离，请重新确认协作设置");
        ensure!(source.thread.read(cx).status() == acp_thread::ThreadStatus::Idle, "请等主会话空闲后重试");
        let parent = source.thread.clone();
        let project = parent.read(cx).project().read(cx);
        ensure!(!TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx), "请先确认项目信任状态");
        if !agent::collaboration::is_input_root(&root) {
            ensure!(!project.opened_buffers(cx).iter().any(|buffer| buffer.read(cx).is_dirty()), "项目有未保存内容，请先处理");
        }
        let files = match choice {
            CollaborationMode::Deliver => FilePolicy::for_project(project, &root, cx)?,
            CollaborationMode::Investigate => FilePolicy::for_analysis(project, &root, cx)?,
        };
        let connection = source.as_native_connection(cx).context("需要原生会话")?;
        native.read(cx).validate_collaboration_parent(cx)?;
        ensure!(!parent.read(cx).plan_mode(), "请先退出计划模式");
        let plan = if choice == CollaborationMode::Deliver { native.read(cx).collaboration_plan()? } else { None };
        let editor = source.message_editor.clone();
        let original = editor.read(cx).text(cx);
        let task = task_text(&original).to_owned();
        ensure!(!task.trim().is_empty(), "请填写任务");
        if let Some(plan) = plan { context.push(format!("Approved plan:\n{plan}")); }
        ensure!(inherit_history || !round.previous.is_empty() || !context.is_empty() || !["按刚才", "按照刚才", "上面的方案", "前面的方案"].iter().any(|phrase| task.contains(phrase)), "请选择任务所需的历史消息或填写完整要求");
        let app = source.workspace.upgrade().context("原工作区已关闭")?.read(cx).app_state().clone();
        let draft = editor.read(cx).draft_content_blocks_snapshot(cx);
        let content = editor.update(cx, |editor, cx| editor.contents_with_policy(false, Some(files.clone()), cx));
        Ok(Launch { origin: LaunchOrigin::Draft(original, draft), round, connection, parent, root, files, task, app,
            context: context.into(), inherit_history, models, content, window: window.window_handle() })
    }
}

async fn open_project(app: &Arc<AppState>, source: &Entity<AcpThread>, run: &Run, index: usize, cx: &mut AsyncApp) -> Result<Entity<Project>> {
    let path = match run.mode() {
        CollaborationMode::Investigate => run.analysis_worktree_path(),
        CollaborationMode::Deliver => run.member_path(index),
    };
    // Analysis threads share the owner's live MCP clients; a normal local store would start its own.
    let flags = LocalProjectFlags {
        headless_context_servers: run.mode() == CollaborationMode::Investigate,
        ..Default::default()
    };
    let project = cx.update(|cx| Project::local_with_git(app.client.clone(), app.managed_resources.clone(), app.languages.clone(), app.fs.clone(), None, flags, false, cx));
    let tree = project.update(cx, |project, cx| project.create_worktree(path, true, cx)).await?;
    project.read_with(cx, |project, cx| project.wait_for_initial_scan(cx)).await;
    cx.update(|cx| -> Result<()> {
        let source = source.read(cx).project().read(cx);
        ensure!(trusted_local_project(source, cx), "源工作区信任已撤销");
        run.validate_file_policy(source, cx)?;
        let store = project.read(cx).worktree_store();
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            let paths = [PathTrust::Worktree(tree.read(cx).id())].into_iter().collect();
            trust.update(cx, |trust, cx| trust.trust(&store, paths, cx));
        }
        Ok(())
    })?;
    Ok(project)
}

async fn wait_for_context(
    context: Entity<prompt_store::ProjectContext>,
    control: &Control,
    remaining: std::time::Duration,
    cx: &mut AsyncApp,
) -> Result<()> {
    ensure!(!control.stopped() && !remaining.is_zero(), "等待项目规则时协作已停止或超时");
    if context.read_with(cx, |context, _| context.is_loaded()) { return Ok(()); }
    let (ready, loaded) = futures::channel::oneshot::channel();
    let mut ready = Some(ready);
    let _subscription = cx.update(|cx| cx.observe(&context, move |context, cx| {
        if context.read(cx).is_loaded() && let Some(ready) = ready.take() {
            if ready.send(()).is_err() { log::debug!("协作已结束等待项目规则"); }
        }
    }));
    let loaded = loaded.fuse();
    let timeout = cx.background_executor().timer(remaining).fuse();
    futures::pin_mut!(loaded, timeout);
    loop {
        let changed = control.changed().fuse();
        futures::pin_mut!(changed);
        futures::select! {
            result = loaded => return result.context("项目规则加载中断"),
            _ = timeout => anyhow::bail!("等待成员项目规则超时"),
            _ = changed => ensure!(!control.stopped(), "协作已停止"),
        }
    }
}

#[cfg(test)]
#[gpui::test]
fn enabling_projfs_discards_a_late_probe_for_the_same_root(cx: &mut gpui::TestAppContext) {
    let root = PathBuf::from("project");
    let (finish, pending) = oneshot::channel::<Results>();
    let capabilities = cx.new(|cx: &mut Context<Capabilities>| Capabilities {
        requested: vec![root.clone()],
        task: Some(cx.spawn(async move |this, cx| {
            if let Ok(results) = pending.await {
                this.update(cx, |state, _| state.results = results).log_err();
            }
        })),
        ..Default::default()
    });
    cx.run_until_parked();
    capabilities.update(cx, |state, _| {
        assert!(!state.invalidate_after_setup(&ProjFsSetup::Enabling));
        assert!(state.probing());
        assert!(finish.send(Results::from([(root.clone(), Availability::NeedsProjFs)])).is_ok());
        assert!(state.invalidate_after_setup(&ProjFsSetup::Enabled));
        assert!(!state.probing());
        state.results.insert(root.clone(), Availability::Unsupported("new probe".into()));
    });
    cx.run_until_parked();
    capabilities.read_with(cx, |state, _| {
        assert!(matches!(state.results.get(&root), Some(Availability::Unsupported(reason)) if reason == "new probe"));
    });
}

#[cfg(test)]
#[gpui::test]
fn projfs_restart_notice_survives_an_unsupported_probe(cx: &mut App) {
    let root = PathBuf::from("project");
    let capabilities = Capabilities {
        requested: vec![root.clone()],
        results: Results::from([(root, Availability::Unsupported("not ready".into()))]),
        ..Default::default()
    };
    cx.set_global(ProjFsSetup::RestartRequired);
    assert_eq!(capabilities.projfs_notice(cx), Some(&ProjFsSetup::RestartRequired));
}

#[cfg(test)]
#[test]
fn test_collaboration_mode_keeps_single_requests_separate_from_preferences() -> Result<()> {
    let saved: TeamSettings = serde_json::from_str(r#"{"enabled":true}"#)?;
    let local = Path::new("project");
    let input = input_root("current-session");
    assert_ne!(input, input_root("other-session"));
    assert_eq!(request_mode(Some(&saved), local), CollaborationMode::Deliver);
    assert_eq!(request_mode(None, local), CollaborationMode::Deliver);
    assert_eq!(request_mode(None, &input), CollaborationMode::Investigate);
    let analysis = TeamSettings { mode: CollaborationMode::Investigate, ..saved };
    let restored: TeamSettings = serde_json::from_str(&serde_json::to_string(&analysis)?)?;
    assert_eq!(request_mode(Some(&restored), local), CollaborationMode::Investigate);
    Ok(())
}

#[test]
fn test_collaboration_shared_board_keeps_repeated_citations_and_pinned_source() -> Result<()> {
    use agent::collaboration::Citation;
    use serde_json::json;

    let member = json!({"model":"worker", "turn":1, "acknowledged":1, "status":"", "wait_after":0});
    let task = |owner: usize| json!({
        "id":owner + 1, "number":owner + 1, "owner":owner, "version":owner + 1,
        "done":false, "body":{"title":format!("任务 {}", owner + 1)}
    });
    let mut state: Snapshot = serde_json::from_value(json!({
        "id":"shared-board", "root":".", "phase":"Running", "revision":1,
        "sequence":18, "generation":1, "started":0, "task":"对照两份记录",
        "members":[member, member, member], "tasks":[task(0), task(1), task(2)],
        "findings":[
            {"id":14, "worker":1, "task_id":1, "revision":1, "summary":"第一份记录"},
            {"id":18, "worker":2, "task_id":2, "revision":1, "summary":"第二份记录"}
        ],
        "publications":[], "checks":[], "detail":"", "updates":[], "journal":[]
    }))?;
    let mut board = SharedBoard::default();
    board.update(&state);
    state.citations.push(Citation {
        id: 24, worker: 3, task_id: Some(3), revision: 1, timestamp: 1,
        sources: vec![14, 18], assessment: None, summary: "对照两份记录".into(),
    });
    state.findings.push(json!({"id":24, "worker":3, "task_id":3, "revision":1, "summary":"发现差异"}));
    board.update(&state);
    let cards = [14, 18, 24];
    assert!(board.visible_edges(&cards).is_empty());
    board.hovered = Some(BoardNode::Member(3));
    assert_eq!(board.visible_edges(&cards), [(0, 3), (1, 3)]);

    let pinned = BoardNode::Reference { worker: 3, source: 14 };
    board.select(Some(pinned));
    state.citations.push(Citation {
        id: 30, worker: 3, task_id: Some(3), revision: 1, timestamp: 2,
        sources: vec![14], assessment: None, summary: "复核第一份记录".into(),
    });
    state.findings.push(json!({"id":32, "worker":2, "task_id":2, "revision":1, "summary":"补充证据"}));
    board.update(&state);
    board.update(&state);
    board.hovered = Some(BoardNode::Member(2));
    assert_eq!(board.active_node(), Some(pinned));
    assert_eq!(board.anchor, Some(0));
    assert_eq!(board.visible_edges(&cards), [(0, 3)]);
    assert_eq!(board.counts(), "4 条线索 · 3 次引用");
    let links = board.members.get(&3).context("缺少引用者")?;
    assert_eq!(links.published, [24]);
    let references = links.references.get(&14).context("缺少重复引用")?;
    let reasons = references.iter().filter_map(|&index| state.citations.get(index))
        .map(|citation| citation.summary.as_str()).collect::<Vec<_>>();
    assert_eq!(reasons, ["对照两份记录", "复核第一份记录"]);
    Ok(())
}

#[cfg(test)]
#[gpui::test]
async fn test_collaboration_waits_for_rules_and_honors_stop(cx: &mut gpui::TestAppContext) {
    let timeout = std::time::Duration::from_secs(1);
    for stop in [false, true] {
        let context = cx.new(|_| prompt_store::ProjectContext::new(Vec::new()));
        let control = Control::default();
        let mut app = cx.to_async();
        let waiting = wait_for_context(context.clone(), &control, timeout, &mut app);
        futures::pin_mut!(waiting);
        assert!(futures::poll!(&mut waiting).is_pending());
        if stop {
            control.stop();
        } else {
            context.update(cx, |context, cx| {
                *context = context.clone().loaded();
                cx.notify();
            });
        }
        assert_eq!(waiting.await.is_err(), stop);
    }
    let context = cx.new(|_| prompt_store::ProjectContext::new(Vec::new()));
    let control = Control::default();
    let mut app = cx.to_async();
    let waiting = wait_for_context(context, &control, timeout, &mut app);
    futures::pin_mut!(waiting);
    assert!(futures::poll!(&mut waiting).is_pending());
    cx.executor().advance_clock(timeout);
    assert!(waiting.await.expect_err("deadline").to_string().contains("超时"));
}

impl Launch {
    async fn execute(
        mut self,
        view: &WeakEntity<CollaborationView>,
        control: Control,
        finished: oneshot::Sender<Result<acp::StopReason>>,
        response: &mut Option<ReportSender>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        if self.files.mode() == CollaborationMode::Deliver {
            let root = self.root.clone();
            let owner = view.read_with(cx, |view, _| view.owner.clone())?;
            let paths = owner.read_with(cx, |source, cx| roots(source, cx))?;
            let availability = cx.background_spawn(async move { agent::collaboration::probe(&root, &paths) }).await;
            let Availability::Ready(selection) = availability else {
                let reason = owner.update(cx, |source, cx| {
                    source.team_capabilities.results.insert(self.root.clone(), availability);
                    source.close_team_panel(cx);
                    cx.notify();
                    source.team_capabilities.reason()
                })?;
                anyhow::bail!("{reason}，未发起模型请求");
            };
            self.files = self.files.with_selection(selection);
        }
        let briefing = if let Some(latest) = self.round.previous.first() {
            ensure!(latest.matches_files(&self.files), "原协作目录或模式已改变，草稿已保留。请确认项目并新建协作");
            let rounds = self.round.previous.clone();
            Some(cx.background_spawn(async move { Round::prepare_briefing(&rounds) }).await
                .context("无法读取上轮协作，草稿已保留。请核对历史或新建协作")?)
        } else { None };
        let (mut content, buffers) = self.content.await?;
        let owner = cx.update(|cx| self.connection.thread(self.parent.read(cx).session_id(), cx))
            .context("主会话已关闭")?.downgrade();
        owner.read_with(cx, |thread, cx| thread.validate_collaboration_parent(cx))??;
        ensure!(!buffers.iter().any(|buffer| buffer.read_with(cx, |buffer, _| buffer.is_dirty())), "附件含有未保存的编辑");
        let mut sizes = Vec::new();
        let mut images = false;
        for block in &content {
            match block {
                acp::ContentBlock::Text(_) => (),
                acp::ContentBlock::Image(image) => {
                    use base64::Engine as _;
                    images = true;
                    ensure!(image.data.len() <= 45_000_000, "图片过大");
                    sizes.push(base64::engine::general_purpose::STANDARD.decode(image.data.as_bytes())?.len());
                }
                acp::ContentBlock::Resource(resource) => match &resource.resource {
                    acp::EmbeddedResourceResource::TextResourceContents(text) => sizes.push(text.text.len()),
                    _ => anyhow::bail!("无法冻结此附件，请提供文件正文"),
                },
                _ => anyhow::bail!("协作不接受未解析的引用、音频或外部附件，请直接提供内容"),
            }
        }
        ensure!(sizes.len() <= 16 && sizes.iter().all(|size| *size <= 32 * 1024 * 1024) && sizes.iter().sum::<usize>() <= 128 * 1024 * 1024, "附件超限：最多 16 个，单个 32 MiB，合计 128 MiB");
        let retry_of = match &self.origin {
            LaunchOrigin::Retry(id) => Some(id.clone()),
            LaunchOrigin::Draft(..) => {
                if sizes.is_empty() {
                    content = vec![self.task.clone().into()];
                } else if let Some(acp::ContentBlock::Text(first)) = content.iter_mut().find(|block| matches!(block, acp::ContentBlock::Text(_))) {
                    first.text = task_text(&first.text).to_owned();
                }
                None
            }
        };
        let prompt = content.clone();
        // Keep the original directory link for the parent and retries, not for isolated workers.
        for block in &mut content {
            if let acp::ContentBlock::Resource(resource) = block
                && let acp::EmbeddedResourceResource::TextResourceContents(text) = &resource.resource
                && matches!(MentionUri::parse(&text.uri, PathStyle::local()), Ok(MentionUri::Directory { .. }))
            {
                *block = text.text.clone().into();
            }
        }
        for message in self.context.iter() {
            content.push(format!("\n\n{message}").into());
        }
        cx.update(|cx| -> Result<()> {
            for choice in &self.models {
                self.connection.validate_member(choice, images, cx)?;
            }
            Ok(())
        })?;
        let (source, parent_model) = view.read_with(cx, |view, _| (view.owner.clone(), view.parent_model.clone()))?;
        let parent_model = parent_model.context("请先选择主代理模型")?;
        let (dispatch, started) = Dispatch::new(self.models.len(), parent_model.clone(), retry_of,
            control.clone(), self.root.clone(), self.files.clone());
        let retry = Retry {
            round: self.round.clone(),
            board: view.upgrade().context("协作视图已关闭")?, root: self.root.clone(), files: self.files.clone(),
            task: self.task.clone(), context: self.context.clone(), inherit_history: self.inherit_history,
            models: self.models.clone(), window: self.window,
        };
        let submission = ParentSubmission {
            connection: self.connection.clone(), dispatch, finished, retry,
        };
        self.window.update(cx, |_, window, cx| {
            source.update(cx, |source, cx| -> Result<()> {
                ensure!(source.thread == self.parent && !control.stopped(), "原会话已改变或协作已停止");
                ensure!(ready_roots(source, cx).contains(&self.root), "协作根目录不再可用，草稿已保留");
                let project = self.parent.read(cx).project().read(cx);
                self.files.ensure_current(project, &self.root, cx)?;
                validate_materials(&self.files, &prompt, project, cx)?;
                self.round.validate(source, &self.root, &self.models, cx)?;
                let native = source.as_native_thread(cx).context("原主会话已关闭")?;
                ensure!(MemberModel::from_parent(native.read(cx))?.id == parent_model, "主代理模型已改变，草稿已保留");
                let parent = self.parent.read(cx);
                ensure!(parent.status() == acp_thread::ThreadStatus::Idle && !parent.plan_mode() && !source.has_queued_messages(), "请等主会话空闲后重试");
                parent.validate_prompt_content(&prompt)?;
                if let LaunchOrigin::Draft(original, draft) = self.origin {
                    let editor = source.message_editor.clone();
                    ensure!(draft_root(source, cx) == Some(&self.root)
                        && editor.read(cx).text(cx) == original
                        && !editor.read(cx).editor().read(cx).read_only(cx)
                        && editor.read(cx).draft_content_blocks_snapshot(cx) == draft, "草稿已改变，请重新发送");
                    source.team_draft_root = None;
                    editor.update(cx, |editor, cx| editor.clear(window, cx));
                    if let Some(id) = self.round.thread_id
                        && let Some(mode) = cx.default_global::<TeamModes>().settings.get_mut(&id)
                        && mode.shared.take().is_some()
                    {
                        mode.reselect = false;
                        persist(id, cx);
                    }
                }
                source.update_message_placeholder(&source.agent_display_name, window, cx);
                source.send_content_inner(Task::ready(Ok(Some((prompt, buffers)))), false, Some(submission), window, cx);
                Ok(())
            })?
        })??;
        *response = Some(started.await.context("主会话未能启动协作，请重新发送")?);
        source.update(cx, |source, _| { source.team_retry = None; })?;
        ensure!(!control.stopped(), "协作已停止");
        if let Err(reason) = self.window.update(cx, |_, window, cx| -> Result<()> {
            let owner = source.upgrade().context("原会话已关闭")?;
            let workspace = owner.read(cx).workspace.upgrade().context("工作区已关闭")?;
            let item = view.upgrade().context("协作视图已关闭")?;
            workspace.update(cx, |workspace, cx| {
                ensure!(workspace.pane_for_item_id(item.entity_id()).is_some()
                    || workspace.insert_center_item(Box::new(item), false, window, cx), "没有可用的中央编辑区");
                Ok(())
            })
        }).and_then(|result| result) {
            log::warn!("未能在后台打开协作标签页：{reason:#}");
        }
        owner.read_with(cx, |thread, cx| -> Result<()> {
            thread.validate_collaboration_parent(cx)?;
            ensure!(MemberModel::from_parent(thread)?.id == parent_model, "主代理模型已改变");
            let project = thread.project().read(cx);
            self.files.ensure_current(project, &self.root, cx)?;
            validate_materials(&self.files, &content, project, cx)?;
            if !agent::collaboration::is_input_root(&self.root) {
                ensure!(!project.opened_buffers(cx).iter().any(|buffer| buffer.read(cx).is_dirty()), "项目有未保存内容，请先处理");
            }
            Ok(())
        })??;
        let models = self.models.iter().map(|model| model.id.to_string()).collect::<Vec<_>>();
        let persistent = self.round.thread_id.is_some();
        let link = if persistent {
            Some(owner.read_with(cx, |thread, _| RoundLink::new(thread, self.root.clone(), &self.files,
                models.clone(), self.round.previous))??)
        } else { None };
        let stop = control.clone();
        let files = self.files;
        let run = cx.background_spawn(async move { Run::start_round(self.root, files, self.task, models, stop, link) }).await?;
        let mut workers = Vec::new();
        let result: Result<()> = async {
        view.update(cx, |view, cx| {
            if persistent && run.previous_rounds().is_empty()
                && let Some(source) = view.owner.upgrade()
                && let Some(workspace) = source.read(cx).workspace.upgrade()
            {
                let key = (workspace.entity_id(), view.session.clone(), run.snapshot().id.clone());
                let weak = cx.weak_entity();
                let boards = &mut cx.default_global::<ChainBoards>().0;
                boards.retain(|_, board| board.upgrade().is_some());
                boards.insert(key, weak);
            }
            view.run = Some(run.clone());
            view.refresh(cx);
        })?;
        let preparation = run.clone();
        cx.background_spawn(async move { preparation.prepare().await }).await?;
        view.update(cx, CollaborationView::refresh)?;
        for (index, model) in self.models.iter().enumerate() {
            ensure!(!control.stopped(), "协作已停止");
            let project = open_project(&self.app, &self.parent, &run, index, cx).await?;
            let session = cx.update(|cx| self.connection.collaboration_session(&self.parent, project, model, run.clone(), index, self.inherit_history, cx))?;
            workers.push(session);
        }
        for worker in &workers {
            let context = cx.update(|cx| {
                let thread = self.connection.thread(worker.read(cx).session_id(), cx)?;
                Some(thread.read(cx).project_context().clone())
            }).context("成员会话已关闭")?;
            wait_for_context(context, &control, run.remaining(), cx).await?;
        }
        ensure!(!control.stopped(), "已停止协作");
        view.update(cx, |view, cx| {
            view.worker_sessions = workers.iter()
                .map(|worker| MemberSession::new(worker, &view.transcript_host, cx))
                .collect();
            view.waiting = workers.iter().map(|worker| unresolved(worker.read(cx))).collect();
            view.worker_observers = workers.iter().enumerate().flat_map(|(index, worker)| {
                let waiting = cx.observe(worker, move |view, worker, cx| {
                    let waiting = unresolved(worker.read(cx));
                    if let Some(previous) = view.waiting.get_mut(index) && *previous != waiting {
                        *previous = waiting;
                        if let Some(control) = &view.control { control.wake_scheduler(); }
                        view.refresh(cx);
                    }
                });
                let activity = cx.subscribe(worker, move |view, worker, event, cx| {
                    let Some(session) = view.worker_sessions.get_mut(index) else { return };
                    // SubagentSpawned may not have installed the view when the board first binds.
                    let attached = matches!(event, acp_thread::AcpThreadEvent::NewEntry)
                        && session.transcript.attach_if_missing(&worker, &view.transcript_host, cx);
                    let changed = session.transcript.on_event(&worker, event, cx);
                    let shows_summary = view.viewing_member == Some(index)
                        || (view.viewing_member.is_none() && view.section == BoardSection::Details);
                    if attached || (changed && shows_summary) {
                        cx.notify();
                    }
                });
                [waiting, activity]
            }).collect();
            view.refresh(cx);
        })?;
        let mut pending = FuturesUnordered::new();
        let mut busy = std::collections::BTreeMap::new();
        loop {
            let state = run.snapshot();
            view.update(cx, CollaborationView::refresh)?;
            ensure!(!control.stopped(), "协作已停止");
            ensure!(!run.remaining().is_zero(), "协作执行超时");
            owner.read_with(cx, |thread, cx| run.validate_owner(thread, cx))??;
            let awaiting_input = state.candidate.is_some() && workers.iter().any(|worker| {
                worker.read_with(cx, |thread, _| unresolved(thread))
            });
            if state.phase == Phase::Running && state.candidate.is_some() && !awaiting_input {
                let current = run.clone();
                let revision = state.revision;
                cx.background_spawn(async move { current.accept_candidate(revision) }).await?;
                continue;
            }
            if state.phase == Phase::Freezing && !awaiting_input {
                let current = run.clone();
                cx.background_spawn(async move { current.stop_processes() }).await?;
                // An approval may have arrived while the managed processes were stopping.
                let stops = cx.update(|cx| {
                    if workers.iter().any(|worker| unresolved(worker.read(cx))) { return None; }
                    Some(workers.iter().map(|worker| self.connection.stop_collaborator(worker, cx)).collect::<Vec<_>>())
                });
                let Some(stops) = stops else { continue };
                for stop in stops { stop.await?; }
                while let Some((_, _, result)) = pending.next().await {
                    if let Err(error) = result { anyhow::bail!("成员未正常停止：{error:#}"); }
                }
                for worker in &workers {
                    ensure!(worker.read_with(cx, |thread, cx| thread.status() == acp_thread::ThreadStatus::Idle && !thread.project().read(cx).opened_buffers(cx).iter().any(|buffer| buffer.read(cx).is_dirty())), "成员尚未停止或工作目录仍有未保存修改");
                }
                let current = run.clone();
                cx.background_spawn(async move { current.freeze().await }).await?;
                view.update(cx, CollaborationView::refresh)?;
                break;
            }
            // Capture the wait before testing readiness so a deadline crossed during dispatch cannot be missed.
            let first_task_wait = state.first_task_wait();
            for (index, worker) in workers.iter().enumerate() {
                if let Some(revision) = busy.get(&index) {
                    if *revision != state.revision || state.draining() {
                        // Finish in-flight tool work before handing this member the new revision.
                        cx.update(|cx| {
                            let thread = self.connection.thread(worker.read(cx).session_id(), cx).context("成员会话已关闭")?;
                            thread.update(cx, |thread, _| thread.set_end_turn_at_next_boundary(true));
                            anyhow::Ok(())
                        })?;
                    }
                    continue;
                }
                if !state.ready(index) { continue; }
                let revision = state.revision;
                let current = run.clone();
                let (turn, prompt) = match cx.background_spawn(async move { current.begin_turn(index, revision) }).await {
                    Ok(started) => started,
                    Err(_) if run.snapshot().revision != revision || !run.snapshot().ready(index) => break,
                    Err(error) => return Err(error),
                };
                let mut input = vec![acp::ContentBlock::from(format!("{prompt}\n"))];
                if state.members.get(index).is_some_and(|member| member.turn == 0) {
                    input.extend(content.iter().cloned());
                    if !state.updates.is_empty() {
                        input.push(format!("\n\nUser updates, oldest first (latest takes precedence):\n{}", state.updates.join("\n\n")).into());
                    }
                    if let Some(briefing) = &briefing {
                        let budget = cx.update(|cx| {
                            let thread = self.connection.thread(worker.read(cx).session_id(), cx).context("成员会话已关闭")?;
                            anyhow::Ok(thread.read(cx).collaboration_history_budget(&input, cx))
                        })?;
                        if let Some(summary) = briefing.prompt(index + 1, budget) { input.insert(0, summary.into()); }
                    }
                }
                owner.read_with(cx, |thread, cx| run.validate_owner(thread, cx))??;
                let execution = cx.update(|cx| self.connection.send_collaboration_turn(worker.clone(), input, run.clone(), turn, cx));
                busy.insert(index, revision);
                pending.push(async move { (index, turn, execution.await) });
            }
            if pending.is_empty() && state.phase == Phase::Running && state.candidate.is_none() {
                let current = run.clone();
                let revision = state.revision;
                cx.background_spawn(async move { current.repair_idle(revision) }).await?;
            }
            let remaining = run.remaining();
            let timeout = first_task_wait.map_or(remaining, |wait| wait.min(remaining));
            let deadline = cx.background_executor().timer(timeout).fuse();
            let changed = control.changed().fuse();
            let completion = async {
                if pending.is_empty() { futures::future::pending::<()>().await; }
                pending.next().await
            }.fuse();
            futures::pin_mut!(deadline, changed, completion);
            futures::select! {
                _ = deadline => continue,
                _ = changed => continue,
                result = completion => if let Some((index, turn, result)) = result {
                    busy.remove(&index);
                    let result = result.and_then(|reason| {
                        ensure!(reason == acp::StopReason::EndTurn, "成员异常结束：{reason:?}");
                        Ok(())
                    });
                    let current = run.clone();
                    cx.background_spawn(async move { current.end_turn(turn, result) }).await?;
                }
            }
        }
        Ok(())
        }.await;
        let cancelled = control.stopped();
        if result.is_err() { control.stop(); }
        let mut shutdown_errors = Vec::new();
        for (index, worker) in workers.iter().enumerate() {
            if let Err(error) = cx.update(|cx| self.connection.stop_collaborator(worker, cx)).await {
                shutdown_errors.push(format!("{error:#}"));
            } else if worker.read_with(cx, |thread, cx| thread.project().read(cx).opened_buffers(cx).iter().any(|buffer| buffer.read(cx).is_dirty())) {
                shutdown_errors.push("成员工作树仍有未保存修改".to_owned());
            }
            cx.update(|cx| {
                if let Some(board) = view.upgrade() {
                    board.update(cx, |board, cx| {
                        // Startup can fail after creating only some sessions, before observers are installed.
                        if board.worker_sessions.len() == index {
                            board.worker_sessions.push(MemberSession::new(worker, &board.transcript_host, cx));
                        }
                        if let Some(session) = board.worker_sessions.get_mut(index) {
                            session.transcript.freeze(worker, cx);
                        }
                        if let Some(waiting) = board.waiting.get_mut(index) { *waiting = false; }
                        cx.notify();
                    });
                }
                self.connection.release_collaborator(&self.parent, worker, cx);
            });
        }
        drop(workers);
        let current = run.clone();
        if let Err(error) = cx.background_spawn(async move { current.stop_processes() }).await {
            shutdown_errors.push(format!("停止受管进程失败：{error:#}"));
        }
        if !shutdown_errors.is_empty() {
            if let Err(error) = result { shutdown_errors.insert(0, format!("{error:#}")); }
            anyhow::bail!("{}", shutdown_errors.join("；"));
        }
        if let Err(error) = result {
            let outcome = if cancelled {
                "协作已取消"
            } else if run.snapshot().phase == Phase::Preparing {
                "协作启动失败"
            } else {
                "协作执行失败"
            };
            let reason = format!("{outcome}：{error:#}");
            owner.read_with(cx, |thread, cx| run.validate_handoff(thread, cx))??;
            cx.background_spawn(async move {
                run.close_after_stop(&reason).await.with_context(|| format!("{reason}；自动收尾失败"))
            }).await?;
            return if cancelled { Ok(()) } else { Err(error) };
        }
        view.update(cx, |_, cx| cx.notify())?;
        run.deliver(owner, cx).await
    }
}

impl CollaborationView {
    fn send_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(run) = self.run.clone() else { return };
        let Some(owner) = self.owner.upgrade() else { return };
        let text = self.update.read(cx).text(cx);
        if text.trim().is_empty() || owner.read(cx).is_sending_team_update { return; }
        let validation = owner.read(cx).as_native_thread(cx).context("原主会话已关闭")
            .and_then(|thread| run.validate_owner(thread.read(cx), cx));
        if let Err(error) = validation {
            self.error = Some(format!("补充需求未送达：{error:#}"));
            cx.notify();
            return;
        }
        owner.update(cx, |source, cx| { source.is_sending_team_update = true; cx.notify(); });
        self.update.update(cx, |editor, cx| editor.set_text(String::new(), window, cx));
        cx.spawn_in(window, async move |view, cx| {
            let request = text.clone();
            let result = cx.background_spawn(async move { run.update(request) }).await;
            owner.update(cx, |source, cx| { source.is_sending_team_update = false; cx.notify(); });
            if let Err(error) = result {
                view.update_in(cx, |view, window, cx| {
                    let draft = view.update.read(cx).text(cx);
                    view.update.update(cx, |editor, cx| editor.set_text(format!("{text}\n{draft}"), window, cx));
                    view.error = Some(format!("补充需求未送达：{error}"));
                    cx.notify();
                })?;
            }
            anyhow::Ok(())
        }).detach_and_log_err(cx);
    }

    fn confirm_share(&mut self, cx: &mut Context<Self>) {
        let Some(owner) = self.owner.upgrade() else {
            self.error = Some("原会话已关闭".into());
            cx.notify();
            return;
        };
        let source = owner.read(cx);
        let id = source.root_thread_id;
        let models = settings(source, cx).and_then(|mode| mode.members(source, cx).ok());
        if let Some(models) = models
            && !is_active(&source.session_id.0, cx)
            && conversation_history(source, cx) == self.history
            && models.iter().map(|model| model.id.to_string()).eq(self.recipients.iter().cloned())
            && let Some(mode) = cx.default_global::<TeamModes>().settings.get_mut(&id)
            && mode.enabled && mode.mode == CollaborationMode::Deliver && mode.root == self.share_root
        {
            let messages: Vec<_> = self.selected.iter().filter_map(|index| self.history.get(*index).cloned()).collect();
            self.error = None;
            self.notice = Some(format!("下一轮仅共享 {} 条历史消息", messages.len()));
            mode.models = models;
            mode.shared = Some(messages);
            mode.reselect = true;
            mode.confirmed = None;
            mode.fresh = true;
            persist(id, cx);
            App::notify(cx, owner.entity_id());
        } else {
            self.error = Some("协作设置已改变，请重新打开共享选择".into());
        }
        cx.notify();
    }

    fn history_action(&mut self, id: Option<String>, cx: &mut Context<Self>) {
        if self.control.is_some() || self.maintenance || self.run.is_some() { return; }
        let Some(root) = self.history_root.clone() else { return };
        let files = self.project.read_with(cx, |project, cx| {
            ensure!(trusted_local_project(project, cx), "请先确认本地项目信任状态");
            if agent::collaboration::is_input_root(&root) {
                FilePolicy::for_analysis(project, &root, cx)
            } else { FilePolicy::for_project(project, &root, cx) }
        }).and_then(|result| result);
        self.maintenance = true;
        self.error = None;
        cx.notify();
        cx.spawn(async move |view, cx| {
            let result = cx.background_spawn(async move {
                let files = files?;
                match id {
                    Some(id) => Run::recover(root, id, files).map(|run| (Vec::new(), Some(run))),
                    None => Run::history(root).map(|records| (records, None)),
                }
            }).await;
            view.update(cx, |view, cx| {
                view.maintenance = false;
                match result {
                    Ok((records, run)) => {
                        view.notice = (records.is_empty() && run.is_none()).then(|| "此项目暂无协作记录".into());
                        view.records = records;
                        view.shared = SharedBoard::default();
                        view.run = run;
                    }
                    Err(error) => view.error = Some(format!("{error:#}")),
                }
                cx.notify();
            })?;
            anyhow::Ok(())
        }).detach_and_log_err(cx);
    }

    fn maintain(&mut self, action: Maintenance, window: &mut Window, cx: &mut Context<Self>) {
        if self.maintenance || self.control.is_some() { return; }
        let Some(run) = self.run.clone() else { return };
        let project = self.project.clone();
        let count = run.clearable_events();
        let confirm = match action {
            Maintenance::Close => Some("结束当前协作并解除项目锁？工作树、原件和恢复记录将保留。".to_owned()),
            Maintenance::Clear => Some(format!("仅移除 {count} 条等待重试记录？保留成果、原件和交付日志。")),
            Maintenance::Reclaim => Some("回收本次协作的临时工作区？保留可导出的成员差异和恢复记录。被忽略的文件、私有文件和依赖环境不会归档，删除后无法恢复。".to_owned()),
            _ => None,
        }.map(|text| window.prompt(gpui::PromptLevel::Warning, &text, None, &[gpui::PromptButton::new("确认"), gpui::PromptButton::cancel("取消")], cx));
        let destination = matches!(action, Maintenance::Export(_)).then(|| cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false, directories: true, multiple: false, prompt: None,
        }));
        self.maintenance = true;
        self.error = None;
        cx.notify();
        cx.spawn(async move |view, cx| {
            let result: Result<Option<String>> = async {
                if let Some(confirm) = confirm && confirm.await? != 0 { return Ok(None); }
                let destination = if let Some(paths) = destination {
                    let Some(path) = paths.await??.and_then(|mut paths| paths.pop()) else { return Ok(None) };
                    Some(path)
                } else { None };
                project.read_with(cx, |project, cx| -> Result<()> {
                    ensure!(trusted_local_project(project, cx), "请先确认本地项目信任状态");
                    if matches!(action, Maintenance::Reconcile | Maintenance::Export(false) | Maintenance::Reclaim) {
                        run.validate_file_policy(project, cx)?;
                    }
                    Ok(())
                })??;
                cx.background_spawn(async move {
                    let message = match action {
                        Maintenance::Reconcile => run.reconcile().await?,
                        Maintenance::Close => { run.preserve_and_close().await?; "已保留成果并结束运行".into() }
                        Maintenance::Clear => { run.clear_events(count)?; format!("已清理 {count} 条等待重试记录") }
                        Maintenance::Reclaim => { run.reclaim_workspace().await?; "已回收临时工作区，恢复记录已保留".into() }
                        Maintenance::Export(diagnostic) => {
                            let path = run.export(destination.context("缺少导出目录")?, diagnostic).await?;
                            format!("已导出至 {}", path.display())
                        }
                    };
                    anyhow::Ok(Some(message))
                }).await
            }.await;
            view.update(cx, |view, cx| {
                view.maintenance = false;
                match result {
                    Ok(message) => view.notice = message,
                    Err(error) => view.error = Some(format!("{error:#}")),
                }
                cx.notify();
            })?;
            anyhow::Ok(())
        }).detach_and_log_err(cx);
    }

    fn current_snapshot(&self) -> Option<Arc<Snapshot>> {
        self.run.as_ref().map(|run| run.snapshot())
            .or_else(|| self.rounds.restored.as_ref().map(|(state, _)| state.clone()))
    }

    fn displayed_snapshot(&self) -> Option<Arc<Snapshot>> {
        self.rounds.viewing.clone().or_else(|| self.current_snapshot())
    }

    fn previous_rounds(&self) -> &[Round] {
        if let Some(run) = &self.run { run.previous_rounds() }
        else { self.rounds.restored.as_ref().map_or(&[], |(_, rounds)| rounds.as_slice()) }
    }

    fn select_round(&mut self, snapshot: Option<Arc<Snapshot>>, cx: &mut Context<Self>) {
        self.rounds.loading = None;
        self.rounds.viewing = snapshot;
        self.shared = SharedBoard::default();
        self.page = 0;
        self.expanded_task = None;
        self.viewing_member = None;
        self.runtime_expanded = false;
        self.details_scroll = gpui::ScrollHandle::new();
        App::notify(cx, self.selection_view.entity_id());
        cx.notify();
    }

    fn load_round(&mut self, round: Round, restore: Option<Vec<Round>>, cx: &mut Context<Self>) {
        let run = self.run.clone().filter(|_| restore.is_none());
        self.rounds.loading = Some(cx.spawn(async move |view, cx| {
            let result = cx.background_spawn(async move {
                if let Some(run) = run { run.previous_snapshot(round.id()) } else { round.read_closed() }
            }).await;
            view.update(cx, |view, cx| {
                view.rounds.loading = None;
                let result = result.and_then(|snapshot| {
                    let project = view.project.upgrade().context("原项目已关闭")?;
                    ensure!(trusted_local_project(project.read(cx), cx), "请先确认项目信任状态");
                    ensure!(snapshot.root == input_root(&view.session) || project.read(cx).visible_worktrees(cx).any(|tree| {
                        util::paths::SanitizedPath::new(&tree.read(cx).abs_path()) == util::paths::SanitizedPath::new(&snapshot.root)
                    }), "原协作目录已关闭");
                    Ok(Arc::new(snapshot))
                });
                match result {
                    Ok(snapshot) => {
                        if let Some(previous) = restore {
                            view.run = None;
                            view.worker_sessions.clear();
                            view.waiting.clear();
                            view.rounds.restored = Some((snapshot, previous));
                            view.select_round(None, cx);
                        } else {
                            view.select_round(Some(snapshot), cx);
                        }
                    }
                    Err(error) => { view.error = Some(format!("无法查看此轮：{error:#}")); cx.notify(); }
                }
            }).log_err();
        }));
        cx.notify();
    }

    fn pending_label(&self) -> &'static str {
        if self.rounds.loading.is_some() { "正在读取协作记录" }
        else if self.error.is_some() { "协作失败" }
        else if self.control.as_ref().is_some_and(Control::stopped) { "停止中" }
        else if self.control.is_none() { "已停止" }
        else { "正在准备协作" }
    }

    fn status(&self, state: &Snapshot) -> &'static str {
        if state.phase == Phase::Recovery { return "待恢复"; }
        if state.phase == Phase::Cancelled { return if self.error.is_some() { "执行失败" } else { "已停止" }; }
        if self.summarizing { return "正在汇总"; }
        if state.mode == CollaborationMode::Investigate {
            if state.phase == Phase::Completed { return "报告已保存"; }
            if matches!(state.phase, Phase::Freezing | Phase::Delivering) { return "正在保存报告"; }
            if state.draining() { return "等待成员结束当前轮次"; }
            if state.reporting() { return "正在撰写报告"; }
        }
        if state.phase == Phase::Completed && state.delivery.as_ref().is_some_and(|delivery| delivery.outputs_unconfirmed) {
            return "产物未确认";
        }
        if self.control.as_ref().is_some_and(Control::stopped) { return "停止中"; }
        if self.waiting.contains(&true) { return "等待授权或回答"; }
        if state.phase == Phase::Running && state.tasks.is_empty() {
            return if !state.members.iter().any(|member| member.active && member.acknowledged == state.revision) {
                "正在启动成员"
            } else if state.first_task_wait().is_some() {
                "拆分任务中"
            } else {
                "探索中"
            };
        }
        phase_name(state.phase)
    }

    fn converge(&mut self, cx: &mut Context<Self>) {
        let Some(run) = self.run.clone() else { return };
        let revision = run.snapshot().revision;
        cx.spawn(async move |view, cx| {
            let result = cx.background_spawn(async move { run.request_converge(revision) }).await;
            view.update(cx, |view, cx| {
                if let Err(error) = result { view.error = Some(format!("无法提前汇总：{error:#}")); }
                view.refresh(cx);
            }).log_err();
        }).detach();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(control) = &self.control {
            control.stop();
            self.owner.update(cx, |source, cx| source.cancel_generation(cx)).log_err();
            self.refresh(cx);
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        if let Some(state) = self.displayed_snapshot() {
            self.shared.update(&state);
        }
        if self.shared.selected.is_some() {
            App::notify(cx, self.selection_view.entity_id());
        }
        if let Some(owner) = self.owner.upgrade() { App::notify(cx, owner.entity_id()); }
        cx.notify();
    }

    fn handoff(&self, run: &Run, parent: &Entity<AcpThread>, cx: &App) -> Result<agent::collaboration::Handoff> {
        let source = self.owner.upgrade().context("原会话已关闭")?;
        let source = source.read(cx);
        ensure!(source.thread == *parent && !parent.read(cx).plan_mode(), "原会话或模式已改变");
        let thread = source.as_native_thread(cx).context("主会话已关闭")?;
        let thread = thread.read(cx);
        run.validate_handoff(thread, cx)?;
        ensure!(self.parent_model.as_ref() == Some(&MemberModel::from_parent(thread)?.id), "主代理模型已改变");
        run.handoff()
    }

    fn start(&mut self, launch: Launch, cx: &mut Context<Self>) {
        self.error = None;
        let control = Control::default();
        self.control = Some(control.clone());
        let previous_run = self.run.take();
        let restored = self.rounds.restored.take();
        self.rounds = RoundBrowser::default();
        self.notice = None;
        self.shared = SharedBoard::default();
        self.section = BoardSection::Tasks;
        self.expanded_task = None;
        self.runtime_expanded = false;
        self.viewing_member = None;
        self.details_scroll = gpui::ScrollHandle::new();
        self.page = 0;
        self.worker_observers.clear();
        self.waiting.clear();
        self.worker_sessions.clear();
        let session = self.session.clone();
        let thread_id = launch.round.thread_id;
        let window = launch.window;
        let connection = launch.connection.clone();
        let project = launch.root.clone();
        let parent = launch.parent.clone();
        let handle = cx.entity();
        cx.default_global::<ActiveTeams>().0.insert(session.clone(), handle.clone());
        self.refresh(cx);
        cx.spawn(async move |view, cx| {
            let (finished, completion) = oneshot::channel();
            let mut response = None;
            let result = launch.execute(&view, control.clone(), finished, &mut response, cx).await;
            let run = handle.read_with(cx, |view, _| view.run.clone());
            let mut error = result.err().map(|error| format!("{error:#}"));
            if let Some(run) = &run {
                let state = run.snapshot();
                if let Some(detail) = &mut error && !matches!(state.phase, Phase::Cancelled | Phase::Completed) {
                    let reason = detail.clone();
                    let current = run.clone();
                    if let Err(error) = cx.background_spawn(async move { current.interrupt(reason) }).await {
                        detail.push_str(&format!("；保存恢复状态失败：{error}"));
                    }
                }
            }
            if let Some(reply) = response {
                let report = match &run {
                    Some(run) if run.snapshot().delivery.is_some() || run.snapshot().phase == Phase::Completed
                        || (error.is_some() && run.snapshot().candidate.as_ref().is_some_and(|candidate| candidate.get("manifest").is_some())) => {
                        handle.read_with(cx, |view, cx| view.handoff(run, &parent, cx)).map_err(|reason| format!("交付报告未发送：{reason:#}"))
                    }
                    _ => Err(error.clone().unwrap_or_else(|| "协作已停止，未交付".into())),
                };
                if let Err(reason) = &report && error.is_none() && !control.stopped() {
                    error = Some(reason.clone());
                }
                if reply.send(report).is_err() { log::debug!("主会话已结束，未接收协作结果"); }
            }
            handle.update(cx, |view, cx| {
                view.error = error.clone();
                view.control = None;
                view.summarizing = run.is_some() && !control.stopped() && error.is_none();
                view.worker_observers.clear();
                view.waiting.clear();
                view.refresh(cx);
            });
            let completion = completion.await;
            cx.update(|cx| {
                cx.default_global::<ActiveTeams>().0.remove(&session);
                if let Some(owner) = handle.read(cx).owner.upgrade() {
                    window.update(cx, |_, window, cx| {
                        owner.update(cx, |source, cx| {
                            source.update_message_placeholder(&source.agent_display_name, window, cx);
                        });
                    }).log_err();
                }
                if let (Some(id), Some(run)) = (thread_id, run.as_ref())
                    && let Some(thread) = connection.thread(parent.read(cx).session_id(), cx)
                    && thread.read(cx).collaboration_rounds(&project).next().is_some_and(|latest| latest.id() == run.snapshot().id)
                    && let Some(mode) = cx.default_global::<TeamModes>().settings.get_mut(&id)
                {
                    mode.fresh = mode.mode == CollaborationMode::Investigate && run.snapshot().target_root.is_none();
                    mode.confirmed = None;
                    persist(id, cx);
                }
            });
            handle.update(cx, |view, cx| {
                view.summarizing = false;
                if view.run.is_none() {
                    view.run = previous_run;
                    view.rounds.restored = restored;
                }
                if matches!(completion, Ok(Ok(acp::StopReason::Cancelled))) {
                    view.error = None;
                    if run.as_ref().is_some_and(|run| run.snapshot().delivery.is_some()) {
                        view.notice = Some("本轮结果已保存，主会话汇总已停止，请查看详情".into());
                    }
                } else if let Some(reason) = error {
                    view.owner.update(cx, |source, cx| source.handle_thread_error(anyhow::anyhow!("{reason}"), cx)).log_err();
                } else if !matches!(completion, Ok(Ok(acp::StopReason::EndTurn))) {
                    view.notice = Some("主 Agent 未完成汇总，可从详情引用摘要。".into());
                }
                view.refresh(cx);
            });
        }).detach();
    }
}

#[derive(Clone, Copy)]
enum Maintenance { Reconcile, Close, Clear, Reclaim, Export(bool) }

impl EventEmitter<()> for CollaborationView {}
impl Focusable for CollaborationView {
    fn focus_handle(&self, _: &App) -> FocusHandle { self.focus.clone() }
}
impl Item for CollaborationView {
    type Event = ();
    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        if let Some(state) = self.current_snapshot() {
            format!("协作 · 第 {} 轮 · {}", state.round_number(), self.status(&state)).into()
        } else if self.history_root.is_none() && self.recipients.is_empty() {
            format!("协作 · {}", self.pending_label()).into()
        } else if self.history_root.is_some() {
            "协作历史".into()
        } else if !self.recipients.is_empty() {
            "共享对话上下文".into()
        } else {
            "协作".into()
        }
    }
}

impl Render for CollaborationView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(current) = self.current_snapshot() {
            if let Some(index) = self.viewing_member
                && let Some(session) = self.worker_sessions.get_mut(index)
            {
                let view = session.transcript.view(&self.transcript_host, &self.project, window, cx);
                let conversation = self.member_conversation(index, view, &current, cx);
                return with_agent_font(conversation, cx);
            }
            return self.board(current, cx);
        }
        v_flex().id("collaboration").track_focus(&self.focus).size_full().overflow_y_scroll().p_4().gap_3()
            .when(self.rounds.loading.is_some() || self.control.is_some(), |view| view.child(caption(self.pending_label())))
            .when_some(self.history_root.as_ref(), |view, root| {
                view.child(Label::new(if agent::collaboration::is_input_root(root) { "仅本轮输入".to_owned() } else { root.display().to_string() }))
                    .when(self.history_roots.len() > 1, |view| {
                        view.children(self.history_roots.iter().enumerate().map(|(index, path)| {
                            let path = path.clone();
                            let label = if agent::collaboration::is_input_root(&path) { "仅本轮输入".to_owned() } else { path.display().to_string() };
                            Button::new(("history-root", index), label)
                                .toggle_state(&path == root)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.maintenance { return; }
                                    this.history_root = Some(path.clone());
                                    this.records.clear();
                                    this.notice = None;
                                    this.history_action(None, cx);
                                }))
                        }))
                    })
                    .child(Button::new("team-history", "刷新协作历史")
                        .on_click(cx.listener(|this, _, _, cx| this.history_action(None, cx))))
            })
            .children(self.records.iter().enumerate().map(|(index, record)| {
                let id = record.id.clone();
                Button::new(("team-record", index), format!("{} · {:?} · {}", if matches!(record.phase, Phase::Cancelled | Phase::Completed) { "查看" } else { "接管并保留" }, record.phase, id))
                    .on_click(cx.listener(move |this, _, _, cx| this.history_action(Some(id.clone()), cx)))
            }))
            .children(self.notice.clone().map(Label::new))
            .when(self.history_root.is_none() && self.recipients.is_empty(), |view| view.child(Label::new(self.pending_label())))
            .when(!self.recipients.is_empty(), |view| view.child(caption("默认同模型团队继承当前对话，跨模型团队不继承。确认后仅共享所选历史消息，不选则本轮不共享历史。")))
            .children(self.history.iter().enumerate().map(|(index, message)| {
                Button::new(("share-message", index), format!("共享第 {} 条：{}", index + 1, message.chars().take(72).collect::<String>()))
                    .toggle_state(self.selected.contains(&index))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.selected.remove(&index) { this.selected.insert(index); }
                        this.notice = None;
                        cx.notify();
                    }))
            }))
            .when(!self.recipients.is_empty(), |view| {
                view.child(Button::new("share-confirm", format!("确认下一轮共享给：{}", self.recipients.join("、")))
                    .on_click(cx.listener(|this, _, _, cx| this.confirm_share(cx))))
            })
            .children(self.error.clone().map(|error| Label::new(error).color(Color::Error)))
            .when(self.control.is_some(), |view| view.child(Button::new("stop-team", "停止本轮")
                .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))))
            .into_any_element()
    }
}

#[derive(Default)]
struct MemberLinks {
    published: Vec<u64>,
    imported: BTreeSet<u64>,
    // A single source can be used more than once, for different tasks or reasons.
    references: BTreeMap<u64, Vec<usize>>,
}

#[derive(Clone, Copy)]
enum SharedItem {
    Finding(usize),
    Publication(usize),
}

impl SharedItem {
    fn record(self, state: &Snapshot) -> Option<&Value> {
        match self {
            Self::Finding(index) => state.findings.get(index),
            Self::Publication(index) => state.publications.get(index),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Finding(_) => "线索",
            Self::Publication(_) => "成果",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BoardNode {
    Shared(u64),
    Member(usize),
    Reference { worker: usize, source: u64 },
}

#[derive(Default)]
struct SharedBoard {
    items: Vec<(u64, SharedItem)>,
    members: BTreeMap<usize, MemberLinks>,
    findings: usize,
    publications: usize,
    journal_len: usize,
    citations: usize,
    source_count: usize,
    columns: usize,
    // Anchor in append order so a pinned card survives new arrivals and column changes.
    anchor: Option<usize>,
    map_scroll: gpui::ScrollHandle,
    item_row: gpui::ScrollHandle,
    member_scroll: gpui::ScrollHandle,
    detail_scroll: gpui::ScrollHandle,
    hovered: Option<BoardNode>,
    selected: Option<BoardNode>,
}

struct BoardSelectionView(WeakEntity<CollaborationView>);

impl Render for BoardSelectionView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(board) = self.0.upgrade() else { return gpui::Empty.into_any_element() };
        board.update(cx, |board, cx| {
            let (Some(selected), Some(state)) = (board.shared.selected, board.displayed_snapshot()) else {
                return gpui::Empty.into_any_element();
            };
            board.selection_details(selected, &state, cx)
        })
    }
}

#[derive(IntoElement)]
struct BoardTabStop {
    node: BoardNode,
    button: gpui::Stateful<Div>,
    map: gpui::ScrollHandle,
    target: BoardScrollTarget,
}

enum BoardScrollTarget {
    Member(gpui::ScrollHandle, usize),
    Detail(gpui::ScrollHandle),
}

impl RenderOnce for BoardTabStop {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let key = SharedString::from(format!("team-focus-{:?}", self.node));
        let state = window.use_keyed_state(key, cx, |_, cx| {
            (cx.focus_handle().tab_stop(true), gpui::ScrollHandle::new(), std::cell::Cell::new(None::<FocusHandle>))
        });
        let (focus, item, previous) = state.read(cx);
        let button = self.button.track_focus(focus);
        let current = focus.contains_focused(window, cx).then(|| window.focused(cx)).flatten();
        // Wheel events don't reset keyboard modality. Reveal only on a focus change so users can still scroll away.
        let changed = previous.replace(current.clone()) != current;
        let reveal = changed && current.is_some() && window.last_input_was_keyboard();
        match self.target {
            BoardScrollTarget::Member(row, index) => {
                if reveal {
                    self.map.scroll_to_item(0);
                    row.scroll_to_item(index);
                }
                button
            }
            BoardScrollTarget::Detail(scroll) => {
                if reveal {
                    self.map.scroll_to_item(1);
                    // Links can be nested inside a citation, not direct children of the scroller.
                    let bounds = item.bounds();
                    let viewport = scroll.bounds();
                    let mut offset = scroll.offset();
                    if bounds.top() < viewport.top() {
                        offset.y += viewport.top() - bounds.top();
                    } else if bounds.bottom() > viewport.bottom() {
                        offset.y -= bounds.bottom() - viewport.bottom();
                    }
                    scroll.set_offset(offset);
                }
                button.track_scroll(item)
            }
        }
    }
}

fn record_worker(record: &Value) -> Option<usize> {
    usize::try_from(record["worker"].as_u64()?).ok().filter(|worker| *worker > 0)
}

fn previous_revision(record: &Value, state: &Snapshot) -> Option<u64> {
    record["revision"].as_u64().filter(|revision| *revision != state.revision)
}

fn shared_title(record: &Value, state: &Snapshot) -> String {
    let summary = record["summary"].as_str().unwrap_or_default();
    let first = summary.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default();
    let title = util::truncate_and_trailoff(first, 32);
    match previous_revision(record, state) {
        Some(revision) => format!("版本 {revision} · {title}"),
        None => title,
    }
}

fn finding_delivery(finding: &Value, state: &Snapshot) -> Option<String> {
    if finding["revision"] != state.revision { return None; }
    let id = finding["id"].as_u64()?;
    let recipients = state.members.iter().enumerate()
        .filter(|(_, member)| member.received_findings.contains(&id))
        .map(|(index, _)| (index + 1).to_string())
        .collect::<Vec<_>>();
    (!recipients.is_empty()).then(|| format!("已送达成员 {}", recipients.join("、")))
}

fn member_accent(worker: usize, cx: &App) -> gpui::Hsla {
    cx.theme().accents().color_for_index((worker - 1) as u32)
}

fn member_badge(worker: usize, cx: &App) -> Div {
    let accent = member_accent(worker, cx);
    h_flex().flex_none().gap_1().px_1p5().py_0p5().rounded_full().bg(accent.opacity(0.12))
        .child(div().size(px(7.)).rounded_full().bg(accent))
        .child(Label::new(format!("成员 {worker}")).size(LabelSize::Small).weight(gpui::FontWeight::MEDIUM))
}

impl BoardNode {
    fn includes(self, worker: usize, source: u64) -> bool {
        match self {
            Self::Shared(id) => id == source,
            Self::Member(number) => number == worker,
            Self::Reference { .. } => self == Self::Reference { worker, source },
        }
    }
}

impl SharedBoard {
    fn active_node(&self) -> Option<BoardNode> {
        self.selected.or(self.hovered)
    }

    fn select(&mut self, node: Option<BoardNode>) {
        self.hovered = None;
        self.detail_scroll.set_offset(Default::default());
        self.selected = node.filter(|node| Some(*node) != self.selected);
        let Some(selected) = self.selected else { return };
        if let BoardNode::Shared(source) | BoardNode::Reference { source, .. } = selected {
            self.anchor = self.position(source);
        } else if self.anchor.is_none() {
            self.anchor = self.items.len().checked_sub(1);
        }
        if let BoardNode::Member(worker) | BoardNode::Reference { worker, .. } = selected {
            self.member_scroll.scroll_to_item(worker - 1);
        }
    }

    fn show_page(&mut self, anchor: Option<usize>) {
        self.anchor = anchor;
        self.hovered = None;
        if !matches!(self.selected, Some(BoardNode::Member(_))) {
            self.selected = None;
        }
    }

    fn update(&mut self, state: &Snapshot) {
        if self.members.is_empty() {
            self.members = (1..=state.members.len()).map(|worker| (worker, MemberLinks::default())).collect();
        }
        // Both lists use the run's sequence IDs. A refresh can span several interleaved writes.
        let findings = state.findings.iter().enumerate().skip(self.findings)
            .map(|(index, row)| (SharedItem::Finding(index), row));
        let publications = state.publications.iter().enumerate().skip(self.publications)
            .map(|(index, row)| (SharedItem::Publication(index), row));
        let mut added = findings.chain(publications)
            .filter_map(|(item, row)| Some((row["id"].as_u64()?, item, record_worker(row))))
            .collect::<Vec<_>>();
        if !added.is_empty() && self.anchor.is_none() && self.active_node().is_some() {
            self.anchor = self.items.len().checked_sub(1);
        }
        added.sort_unstable_by_key(|(id, ..)| *id);
        for (id, item, author) in added {
            self.items.push((id, item));
            if let Some(member) = author.and_then(|worker| self.members.get_mut(&worker)) {
                member.published.push(id);
            }
        }
        for event in state.journal.iter().skip(self.journal_len) {
            if event["confirmed"] != true { continue; }
            let (Some(id), Some(worker)) = (event["publication_id"].as_u64(), record_worker(event)) else { continue };
            let Some(SharedItem::Publication(index)) = self.item(id) else { continue };
            if state.publications.get(index).and_then(record_worker) != Some(worker)
                && let Some(member) = self.members.get_mut(&worker)
            {
                member.imported.insert(id);
            }
        }
        for (index, citation) in state.citations.iter().enumerate().skip(self.citations) {
            self.source_count += citation.sources.len();
            if let Some(member) = self.members.get_mut(&citation.worker) {
                for &source in &citation.sources {
                    member.references.entry(source).or_default().push(index);
                }
            }
        }
        self.findings = state.findings.len();
        self.publications = state.publications.len();
        self.journal_len = state.journal.len();
        self.citations = state.citations.len();
    }

    fn position(&self, id: u64) -> Option<usize> {
        self.items.binary_search_by_key(&id, |(id, _)| *id).ok()
    }

    fn item(&self, id: u64) -> Option<SharedItem> {
        self.items.get(self.position(id)?).map(|(_, item)| *item)
    }

    fn finding<'a>(&self, state: &'a Snapshot, id: u64) -> Option<&'a Value> {
        let SharedItem::Finding(index) = self.item(id)? else { return None };
        state.findings.get(index)
    }

    fn importers(&self, id: u64) -> impl Iterator<Item = usize> + '_ {
        self.members.iter().filter_map(move |(&worker, links)| links.imported.contains(&id).then_some(worker))
    }

    fn visible_edges(&self, cards: &[u64]) -> Vec<(usize, usize)> {
        let mut edges = Vec::new();
        let Some(active) = self.active_node() else { return edges };
        for (column, &source) in cards.iter().enumerate() {
            for (&worker, links) in &self.members {
                if active.includes(worker, source) && (links.imported.contains(&source) || links.references.contains_key(&source)) {
                    edges.push((column, worker));
                }
            }
        }
        edges
    }

    fn counts(&self) -> String {
        let mut counts = Vec::new();
        if self.publications > 0 { counts.push(format!("{} 项成果", self.publications)); }
        if self.findings > 0 { counts.push(format!("{} 条线索", self.findings)); }
        if self.source_count > 0 { counts.push(format!("{} 次引用", self.source_count)); }
        counts.join(" · ")
    }
}

fn caption(text: impl Into<SharedString>) -> Label {
    Label::new(text).size(LabelSize::Small).color(Color::Muted)
}

fn attention(text: impl Into<SharedString>) -> Div {
    h_flex().min_w_0().gap_1p5()
        .child(Icon::new(IconName::Warning).size(IconSize::Small).color(Color::Warning))
        .child(div().min_w_0().child(Label::new(text).size(LabelSize::Small)))
}

struct MemberActivity<'a> {
    status: &'static str,
    warning: bool,
    current: Option<&'a Assignment>,
    others: usize,
    done: usize,
}

impl MemberActivity<'_> {
    fn status_label(&self) -> AnyElement {
        if self.warning {
            attention(self.status).into_any_element()
        } else {
            caption(self.status).into_any_element()
        }
    }
}

fn tool_title(call: &acp_thread::ToolCall, cx: &App) -> SharedString {
    let label = call.label.read(cx).source().trim();
    let name = call.name.as_ref().or(call.tool_name.as_ref());
    match name {
        Some(name) if label.is_empty() => name.clone(),
        Some(name) if !label.starts_with(name.as_ref()) => format!("{name} · {label}").into(),
        _ if label.is_empty() => "工具调用".into(),
        _ => label.to_owned().into(),
    }
}

#[derive(Clone, Default, PartialEq)]
struct MemberSummary {
    tool: Option<SharedString>,
    usage: Option<SharedString>,
}

impl MemberSummary {
    fn from_thread(thread: &AcpThread, cx: &App) -> Self {
        let tool = thread.entries().iter().rev().find_map(|entry| match entry {
            AgentThreadEntry::ToolCall(call) => Some(tool_title(call, cx)),
            _ => None,
        });
        Self { tool, usage: Self::usage(thread) }
    }

    fn usage(thread: &AcpThread) -> Option<SharedString> {
        let usage = thread.token_usage()?;
        Some(format!("输入 {} · 输出 {} 词元", humanize_token_count(usage.input_tokens),
            humanize_token_count(usage.output_tokens)).into())
    }
}

fn event_context(state: &Snapshot, task_id: Option<u64>, revision: Option<u64>, timestamp: Option<i64>) -> Div {
    let task = task_id.and_then(|id| task_by_id(state, id));
    h_flex().flex_wrap().gap_2()
        .when_some(task, |row, task| row.child(caption(format!("任务 #{}", task.number))))
        .when_some(revision.filter(|revision| *revision != state.revision), |row, revision| row.child(caption(format!("需求版本 {revision}"))))
        .when_some(timestamp.and_then(|time| chrono::DateTime::from_timestamp(time, 0)), |row, time| {
            row.child(caption(time.with_timezone(&chrono::Local).format("%H:%M").to_string()))
        })
}

impl CollaborationView {
    fn task_status(&self, task: &Assignment, state: &Snapshot) -> &'static str {
        if task.done { return "已完成"; }
        if state.phase == Phase::Cancelled || (self.rounds.viewing.is_none() && self.control.as_ref().is_some_and(Control::stopped)) { return "已停止"; }
        if state.phase == Phase::Recovery { return "待恢复"; }
        if !state.phase.accepts_updates() { return "未完成"; }
        let Some(owner) = task.owner else { return "待认领" };
        if self.waiting.get(owner) == Some(&true) { return "等待授权或回答"; }
        let Some(member) = state.members.get(owner) else { return "未完成" };
        if state.phase == Phase::Waiting { return "等待输入"; }
        if !task.body["previous_result"].is_null() { return "待复核"; }
        if member.outcome.as_ref().is_some_and(|row| row["outcome"] == "waiting") { return "等待同伴"; }
        "已认领"
    }

    fn viewable_session(&self, index: usize) -> Option<&MemberSession> {
        if self.rounds.viewing.is_some() { return None; }
        self.worker_sessions.get(index).filter(|session| session.transcript.can_open())
    }

    fn open_member(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.viewable_session(index).is_none() { return; }
        self.viewing_member = Some(index);
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn return_to_board(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = self.viewing_member.take()
            && let Some(session) = self.viewable_session(index)
        {
            session.opener.focus(window, cx);
        } else {
            self.focus.focus(window, cx);
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn member_conversation(&self, index: usize, view: Option<Entity<ThreadView>>, state: &Snapshot, cx: &Context<Self>) -> AnyElement {
        let Some(session) = self.worker_sessions.get(index) else { return gpui::Empty.into_any_element() };
        let transcript = &session.transcript;
        let header = h_flex().flex_none().flex_wrap().gap_2().px_3().py_2()
            .child(Button::new("team-back", "返回协作").tab_index(0_isize)
                .start_icon(Icon::new(IconName::ArrowLeft).size(IconSize::Small))
                .on_click(cx.listener(|this, _, window, cx| this.return_to_board(window, cx))))
            .child(member_badge(index + 1, cx))
            .when(!transcript.is_live(), |header| header.child(caption("会话回看").color(Color::Accent)))
            .when_some(state.members.get(index), |header, member| {
                header.child(self.member_activity(index, member, state).status_label())
                    .when(member.turn > 0, |row| row.child(caption(format!("第 {} 轮", member.turn))))
                    .child(div().flex_1().min_w_0().child(caption(member.model.clone()).truncate_middle()))
            })
            .when_some(transcript.summary.usage.clone(), |row, usage| row.child(caption(usage)));
        v_flex().id("team-member-conversation").size_full().min_w_0().track_focus(&self.focus).tab_group()
            .bg(cx.theme().colors().editor_background)
            .on_action(cx.listener(|this, _: &workspace::GoBack, window, cx| this.return_to_board(window, cx)))
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| this.return_to_board(window, cx)))
            .on_action(|_: &menu::SelectNext, window, cx| window.focus_next(cx))
            .on_action(|_: &menu::SelectPrevious, window, cx| window.focus_prev(cx))
            .child(header.border_b_1().border_color(cx.theme().colors().border_variant))
            .when(self.waiting.get(index) == Some(&true), |view| {
                view.child(attention("请在 Agent 面板中处理该成员的授权或问题。").px_3().py_2())
            })
            .when_some(state.members.get(index).and_then(|member| member.outcome.as_ref())
                .filter(|outcome| outcome["outcome"] == "blocked")
                .and_then(|outcome| outcome["summary"].as_str()), |view, reason| {
                view.child(attention(reason.to_owned()).px_3().py_2())
            })
            .children(self.error.clone().map(|error| Label::new(error).color(Color::Error).line_clamp(3)))
            .child(match view {
                Some(view) => view.into_any_element(),
                None => v_flex().flex_1().items_center().justify_center()
                    .child(caption(if transcript.can_open() { "会话不可用" } else { "该成员没有产生会话消息" }))
                    .into_any_element(),
            })
            .into_any_element()
    }

    fn round_picker(&self, current: &Snapshot, cx: &Context<Self>) -> Div {
        let loading = self.rounds.loading.is_some();
        let previous = self.rounds.viewing.as_ref();
        h_flex().gap_2().min_w_0()
            .child(Button::new("team-current-round", if previous.is_some() {
                format!("回到当前轮 · 第 {} 轮", current.round_number())
            } else { format!("第 {} 轮", current.round_number()) })
                .tab_index(0_isize).toggle_state(previous.is_none())
                .on_click(cx.listener(|this, _, _, cx| this.select_round(None, cx))))
            .child(h_flex().id("team-earlier-rounds").min_w_0().gap_1().overflow_x_scroll()
                .children(self.previous_rounds().iter().enumerate().map(|(index, round)| {
                    let round = round.clone();
                    Button::new(("team-round", index), format!("第 {} 轮", round.number()))
                        .tab_index(0_isize).disabled(loading || self.maintenance)
                        .toggle_state(previous.is_some_and(|state| state.id == round.id()))
                        .on_click(cx.listener(move |this, _, _, cx| this.load_round(round.clone(), None, cx)))
                })))
            .when(loading, |row| row.child(caption("读取中…")))
    }

    fn prior_details(&self, state: &Snapshot, cx: &App) -> AnyElement {
        let summary = state.candidate.as_ref().and_then(|candidate| candidate["manifest"]["declaration"]["summary"].as_str());
        v_flex().id("prior-round-details").track_scroll(&self.details_scroll).overflow_y_scroll()
            .flex_1().min_h_0().min_w_0().p_4().gap_3()
            .child(caption(format!("第 {} 轮 · 只读记录 · 需求版本 {}", state.round_number(), state.revision)))
            .child(Label::new(state.detail.clone()))
            .when(state.delivery.as_ref().is_some_and(|delivery| delivery.verification_required), |view| view.child(attention("本轮交付时仍需验证")))
            .when_some(summary, |view, text| view.child(Label::new(text.to_owned())))
            .children(state.updates.iter().map(|update| caption(format!("补充需求：{update}"))))
            .children(state.members.iter().enumerate().map(|(index, member)| {
                let text = state.member_summary(index);
                v_flex().gap_1().flex_none()
                    .child(h_flex().gap_2().child(member_badge(index + 1, cx)).child(caption(member.model.clone())))
                    .child(Label::new(if text.is_empty() { "未记录工作摘要".to_owned() } else { text }))
            }))
            .into_any_element()
    }

    fn board(&mut self, current: Arc<Snapshot>, cx: &Context<Self>) -> AnyElement {
        let historical = self.rounds.viewing.is_some();
        let state = self.rounds.viewing.clone().unwrap_or_else(|| current.clone());
        let phase = if historical { "历史记录 · 只读" } else { self.status(&state) };
        let can_stop = !historical && self.control.as_ref().is_some_and(|control| !control.stopped());
        let analysis = state.mode == CollaborationMode::Investigate;
        let needs_attention = matches!(state.phase, Phase::Recovery | Phase::Waiting) || self.waiting.contains(&true);
        self.shared.update(&state);
        let body = match self.section {
            BoardSection::Tasks | BoardSection::Shared => self.overview(&state, cx),
            BoardSection::Details => match self.run.as_ref().filter(|_| !historical) {
                Some(run) => self.details(run, &state, cx),
                None => self.prior_details(&state, cx),
            },
        };
        let progress = (!state.tasks.is_empty()).then(|| task_progress(&state));
        let sections = [
            (BoardSection::Tasks, "team-tasks", "任务队列".to_owned()),
            (BoardSection::Shared, "team-shared-tab", format!("共享上下文 · {}", self.shared.items.len())),
            (BoardSection::Details, "team-details", "详情与操作".to_owned()),
        ];
        let header = v_flex().flex_none().gap_2().px_4().py_3().border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .when(!self.previous_rounds().is_empty(), |header| header.child(self.round_picker(&current, cx)))
            .when(historical, |header| header.child(caption(format!("当前第 {} 轮 · {} · {}", current.round_number(), self.status(&current), task_counts(&current)))))
            .child(Label::new(state.task.clone()).size(LabelSize::Large).weight(gpui::FontWeight::SEMIBOLD).line_clamp(2))
            .child(h_flex().flex_wrap().gap_2().justify_between()
                .child(h_flex().flex_wrap().gap_2()
                    .child(caption(if analysis { "共享协作" } else { "隔离协作" }))
                    .child(Label::new(phase).when(!needs_attention, |label| label.color(Color::Accent)))
                    .when_some(progress, |row, progress| row.child(caption(progress))))
                .when(can_stop && state.can_request_converge(), |row| row.child(Button::new("converge-team", "立即收敛汇总")
                    .tab_index(0_isize)
                    .tooltip(Tooltip::text("等待当前操作结束，再按已有资料汇总；未完成事项将明确列出"))
                    .on_click(cx.listener(|this, _, _, cx| this.converge(cx)))))
                .when(can_stop, |row| row.child(Button::new("stop-team", "停止")
                    .on_click(cx.listener(|this, _, _, cx| this.stop(cx))))))
            .when(!state.locks.is_empty(), |header| header.child(h_flex().flex_wrap().gap_2().children(state.locks.values().map(|lock| {
                caption(format!("锁：{} · 成员 {}", lock.name, lock.owner))
            }))))
            .child(h_flex().flex_wrap().gap_1().children(sections.into_iter().map(|(section, id, label)| {
                Button::new(id, label).toggle_state(self.section == section).selected_label_color(Color::Accent)
                    .tab_index(0_isize)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.section = section;
                        this.shared.select(None);
                        this.shared.map_scroll.set_offset(Default::default());
                        cx.notify();
                    }))
            })))
            .when_some(state.updates.last().filter(|_| self.section != BoardSection::Details), |header, update| {
                header.child(caption(format!("最新补充：{}", util::truncate_and_trailoff(update, 160))).line_clamp(2))
            })
            .when(needs_attention && !self.waiting.contains(&true), |header| header.child(attention(util::truncate_and_trailoff(&state.detail, 160))))
            .when(self.waiting.contains(&true), |header| header.child(attention("请在 Agent 面板中处理成员的授权或问题。")))
            .when(self.section != BoardSection::Details && state.delivery.as_ref().is_some_and(|delivery| delivery.verification_required), |header| {
                header.child(attention("交付结果需要验证，请查看详情。"))
            })
            .children(self.error.clone().map(|error| Label::new(error).color(Color::Error).line_clamp(3)))
            .children(self.notice.clone().map(caption));
        v_flex().id("team-board").track_focus(&self.focus).size_full().min_w_0()
            .on_action(|_: &menu::SelectNext, window, cx| window.focus_next(cx))
            .on_action(|_: &menu::SelectPrevious, window, cx| window.focus_prev(cx))
            .when(self.section != BoardSection::Details, |board| board
                .on_action(cx.listener(|this, _: &menu::Cancel, _, cx| {
                    if this.shared.selected.is_some() {
                        this.shared.select(None);
                    } else if this.section == BoardSection::Tasks && this.expanded_task.is_some() {
                        this.expanded_task = None;
                    } else {
                        cx.propagate();
                        return;
                    }
                    cx.notify();
                })))
            .child(header).child(body)
            .when(can_stop && !self.worker_sessions.is_empty() && state.phase.accepts_updates()
                && self.run.as_ref().is_some_and(|run| !run.remaining().is_zero()), |board| {
                board.child(h_flex().flex_none().border_t_1().border_color(cx.theme().colors().border_variant)
                    .px_3().py_2().gap_2()
                    .child(div().flex_1().min_w_0().child(self.update.clone()))
                    .child(Button::new("team-update", "补充需求").on_click(cx.listener(|this, _, window, cx| this.send_update(window, cx)))))
            })
            .into_any_element()
    }

    fn node_button(&self, node: BoardNode, title: String, cx: &Context<Self>) -> gpui::Stateful<Div> {
        let colors = cx.theme().colors();
        let active = self.shared.active_node() == Some(node);
        let tag = matches!(node, BoardNode::Reference { .. });
        v_flex().id(SharedString::from(format!("team-node-{node:?}")))
            .role(gpui::Role::Button).aria_label(title).tab_index(0).cursor_pointer()
            .rounded_md().border_1().border_color(if active { colors.text_accent } else { colors.border_variant })
            .bg(if active { colors.element_selected } else if tag { colors.text_accent.opacity(0.06) } else { colors.element_background })
            .when(tag, |tag| tag.block_mouse_except_scroll())
            .when(!active, |button| button.hover(|style| style.bg(colors.element_hover)))
            .focus_visible(|style| style.border_color(colors.border_focused))
            .on_hover(cx.listener(move |this, hovered, _, cx| {
                if this.shared.selected.is_some() { return; }
                if *hovered {
                    this.shared.hovered = Some(node);
                } else if this.shared.hovered == Some(node) {
                    this.shared.hovered = None;
                } else {
                    return;
                }
                cx.notify();
            }))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.shared.select(Some(node));
                cx.notify();
            }))
    }

    fn connections(&self, edges: Vec<(usize, usize)>, cx: &Context<Self>) -> AnyElement {
        let items = self.shared.item_row.clone();
        let members = self.shared.member_scroll.clone();
        gpui::canvas(
            cx.processor(|this, bounds: gpui::Bounds<Pixels>, window, cx| {
                let columns = ((bounds.size.width / window.rem_size() / 15.) as usize).max(1);
                if this.shared.columns != columns {
                    this.shared.columns = columns;
                    cx.on_next_frame(window, |_, _, cx| cx.notify());
                }
            }),
            move |bounds, (), window, cx| {
                let visible = window.content_mask().bounds;
                for (column, worker) in edges {
                    let Some(card) = items.bounds_for_item(column) else { continue };
                    let Some(member) = members.bounds_for_item(worker - 1) else { continue };
                    // Child bounds do not include the scroll offset of their own row.
                    let member = member + members.offset();
                    if !members.bounds().contains(&member.center()) || !visible.intersects(&card) || !visible.intersects(&member) {
                        continue;
                    }
                    let from = gpui::point(card.center().x, bounds.bottom() - px(2.));
                    let to = gpui::point(member.center().x, bounds.top() + px(2.));
                    if !visible.contains(&from) || !visible.contains(&to) { continue; }
                    let middle = bounds.center().y;
                    let mut path = gpui::PathBuilder::stroke(px(1.6));
                    path.move_to(from);
                    path.cubic_bezier_to(to, gpui::point(from.x, middle), gpui::point(to.x, middle));
                    let base = to.y + px(6.);
                    path.move_to(gpui::point(to.x - px(4.), base));
                    path.line_to(to);
                    path.line_to(gpui::point(to.x + px(4.), base));
                    if let Some(path) = path.build().log_err() {
                        window.paint_path(path, member_accent(worker, cx));
                    }
                }
            },
        ).flex_none().w_full().h(rems(2.)).into_any_element()
    }

    fn shared_item(&self, id: u64, item: SharedItem, state: &Snapshot, cx: &Context<Self>) -> Option<AnyElement> {
        let record = item.record(state)?;
        let worker = record_worker(record);
        let status = match item {
            SharedItem::Finding(_) => finding_delivery(record, state),
            SharedItem::Publication(_) => {
                let count = record["files"].as_object().map_or(0, |files| files.len());
                let files = if state.mode == CollaborationMode::Investigate { format!("{count} 份笔记") }
                    else if count == 0 { "仅说明".to_owned() } else { format!("{count} 个文件") };
                let imports = self.shared.importers(id).map(|worker| worker.to_string()).collect::<Vec<_>>();
                if imports.is_empty() { Some(files) }
                else { Some(format!("{files} · 成员 {} 已导入", imports.join("、"))) }
            }
        };
        let kind = match record["finding_kind"].as_str() {
            Some("decision") => "决策",
            Some("rejected") => "已排除",
            Some("unresolved") => "未决问题",
            _ => item.label(),
        };
        let kind = format!("{kind} #{id}");
        let author = worker.map(|worker| format!("成员 {worker} · ")).unwrap_or_default();
        let mut label = format!("{author}{kind} · {}", shared_title(record, state));
        if let Some(status) = &status {
            label.push_str(" · ");
            label.push_str(status);
        }
        let node = BoardNode::Shared(id);
        if self.section == BoardSection::Tasks {
            return Some(self.shared_link(node, format!("最新共享 · {label}"), cx)
                .tab_index(0).mt_2().flex_none().into_any_element());
        }
        let header = h_flex().gap_2().flex_wrap()
            .when_some(worker, |row, worker| row.child(member_badge(worker, cx)))
            .child(caption(kind))
            .when_some(record["topic"].as_str(), |row, topic| row.child(caption(topic.to_owned())))
            .when_some(record["severity"].as_str(), |row, severity| row.child(caption(severity.to_owned()).color(Color::Accent)))
            .when_some(previous_revision(record, state), |row, revision| row.child(caption(format!("版本 {revision}"))));
        let summary = record["summary"].as_str().unwrap_or_default();
        Some(self.node_button(node, label, cx)
            .flex_1().min_w_0().max_w(rems(28.)).min_h(rems(6.)).p_2().gap_1()
            .child(header).child(Label::new(summary.to_owned()).line_clamp(2))
            .when_some(status, |card, text| card.child(caption(text).line_clamp(2)))
            .into_any_element())
    }

    fn relationship_map(&self, state: &Snapshot, cx: &Context<Self>) -> AnyElement {
        let Some(last) = self.shared.items.len().checked_sub(1) else {
            let hint = match state.phase {
                Phase::Preparing => "正在准备独立工作区。",
                Phase::Running => "成员主动分享的线索和发布的成果会显示在这里。",
                Phase::Waiting => "等待补充需求，暂无共享线索或成果。",
                _ => "本轮没有共享线索或成果。",
            };
            return v_flex().flex_none().items_center().py_3().child(caption(hint)).into_any_element();
        };
        let columns = self.shared.columns.max(1);
        let page = last.saturating_sub(self.shared.anchor.unwrap_or(last)) / columns;
        let pages = last / columns + 1;
        let start = page * columns;
        let previous = (page > 1).then(|| last - (start - columns));
        let next = last.saturating_sub(start + columns);
        let controls = h_flex().justify_between().flex_wrap().gap_1().mt_1()
            .child(caption(self.shared.counts()))
            .when(pages > 1, |row| row.child(h_flex().gap_1()
                .when(page > 0, |pager| pager.child(Button::new("latest-shared", "回到最新").tab_index(0_isize)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.shared.show_page(None);
                        cx.notify();
                    }))))
                .child(IconButton::new("previous-shared", IconName::ChevronLeft)
                    .aria_label("上一页共享记录").tab_index(0_isize).disabled(page == 0)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.shared.show_page(previous);
                        cx.notify();
                    })))
                .child(caption(format!("{} / {pages}", page + 1)))
                .child(IconButton::new("next-shared", IconName::ChevronRight)
                    .aria_label("下一页共享记录").tab_index(0_isize).disabled(page + 1 == pages)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.shared.show_page(Some(next));
                        cx.notify();
                    })))));
        let mut cards = div().id("team-shared-items").flex().justify_center().gap_2().min_w_0()
            .track_scroll(&self.shared.item_row);
        let mut visible_cards = Vec::new();
        for &(id, item) in self.shared.items.iter().rev().skip(start).take(columns) {
            if let Some(card) = self.shared_item(id, item, state, cx) {
                visible_cards.push(id);
                cards = cards.child(card);
            }
        }
        v_flex().flex_none().min_w_0()
            .child(self.connections(self.shared.visible_edges(&visible_cards), cx))
            .child(cards)
            .child(controls)
            .into_any_element()
    }

    fn overview(&self, state: &Snapshot, cx: &Context<Self>) -> AnyElement {
        let members = div().id("team-members").flex().flex_none().gap_2().min_w_0()
            .overflow_x_scroll().track_scroll(&self.shared.member_scroll)
            .children(self.shared.members.iter().map(|(&worker, links)| self.member_card(worker, links, state, cx)));
        let mut map = v_flex().id("team-map").tab_group().flex_1().min_h_0().min_w_0().overflow_y_scroll().p_3()
            .track_scroll(&self.shared.map_scroll)
            .child(v_flex().flex_none().min_w_0().child(members)
                .when(self.section == BoardSection::Shared, |view| view.child(self.relationship_map(state, cx))));
        if let Some(selected) = self.shared.selected {
            // Keep hover redraws on the graph from rebuilding every link in the selected node.
            map = map.child(div().id(SharedString::from(format!("team-selection-{selected:?}")))
                .flex_1().min_h(rems(9.)).min_w_0().mt_3()
                .child(self.selection_view.clone().cached_measured(gpui::StyleRefinement::default().size_full())));
        } else if self.section == BoardSection::Tasks {
            if let Some(&(id, item)) = self.shared.items.last()
                && let Some(preview) = self.shared_item(id, item, state, cx)
            {
                map = map.child(preview);
            }
            map = map.child(self.task_queue(state, cx));
        }
        map.into_any_element()
    }

    fn task_queue(&self, state: &Snapshot, cx: &Context<Self>) -> Div {
        let colors = cx.theme().colors();
        let queue = v_flex().flex_none().min_w_0().mt_3().gap_1();
        if state.tasks.is_empty() {
            let hint = match state.phase {
                Phase::Preparing => "正在准备各成员的独立工作区。",
                Phase::Running if state.first_task_wait().is_some() => "成员 1 先拆分任务。其他成员等首个任务发布后加入，最多等待 40 秒。",
                Phase::Running => "成员会根据共同目标创建任务并自主认领。",
                Phase::Waiting => "暂时没有可推进的任务，可在下方补充需求。",
                _ => "本轮没有创建任务。",
            };
            return queue.items_center().py_3().child(caption(hint));
        }

        const PAGE_SIZE: usize = 12;
        let pages = state.tasks.len().div_ceil(PAGE_SIZE);
        let page = self.page.min(pages - 1);
        queue.when(pages > 1, |queue| queue.child(h_flex().justify_end().gap_1()
            .child(IconButton::new("prev-team-tasks", IconName::ChevronLeft)
                .aria_label("上一页任务").tab_index(0_isize).disabled(page == 0)
                .on_click(cx.listener(move |this, _, _, cx| { this.page = page.saturating_sub(1); cx.notify(); })))
            .child(caption(format!("{} / {pages}", page + 1)))
            .child(IconButton::new("next-team-tasks", IconName::ChevronRight)
                .aria_label("下一页任务").tab_index(0_isize).disabled(page + 1 == pages)
                .on_click(cx.listener(move |this, _, _, cx| { this.page = page + 1; cx.notify(); })))))
            .children(state.tasks.iter().skip(page * PAGE_SIZE).take(PAGE_SIZE).map(|task| {
                let id = task.id;
                let expanded = self.expanded_task == Some(id);
                let title = task.body["title"].as_str().unwrap_or_default();
                let status = self.task_status(task, state);
                let color = if task.done { Color::Success }
                    else if task.owner.is_none() && state.phase.accepts_updates() { Color::Accent }
                    else { Color::Muted };
                let owner = task.owner.map(|index| format!("成员 {}，", index + 1)).unwrap_or_default();
                let row = h_flex().id(SharedString::from(format!("team-task-{id}")))
                    .role(gpui::Role::Button).tab_index(0).cursor_pointer()
                    .aria_label(format!("任务 #{}，{title}，{owner}{status}，{}详情", task.number, if expanded { "收起" } else { "展开" }))
                    .gap_2().px_2().py_1().min_w_0().rounded_md()
                    .when(expanded, |row| row.bg(colors.element_selected))
                    .hover(|style| style.bg(colors.element_hover))
                    .focus_visible(|style| style.bg(colors.element_selected))
                    .child(Icon::new(if expanded { IconName::ChevronDown } else { IconName::ChevronRight })
                        .size(IconSize::XSmall).color(Color::Muted))
                    .child(caption(format!("#{}", task.number)))
                    .child(div().min_w_0().flex_1().child(Label::new(title.to_owned()).truncate()))
                    .when_some(task.owner, |row, index| row.child(member_badge(index + 1, cx)))
                    .child(caption(status).color(color))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.expanded_task = (!expanded).then_some(id);
                        cx.notify();
                    }));
                let mut item = v_flex().flex_none().min_w_0().child(row);
                if expanded {
                    let mut body = v_flex().min_w_0().gap_1().px_3().py_2()
                        .child(Label::new(title.to_owned()).weight(gpui::FontWeight::MEDIUM));
                    for (key, label) in [("description", "范围"), ("done_when", "完成条件"), ("interface", "接口"),
                        ("dependencies", "依赖"), ("handoff", "交接"), ("summary", "结果")] {
                        let value = &task.body[key];
                        if !value.is_null() {
                            let text = value.as_str().map(str::to_owned).unwrap_or_else(|| value.to_string());
                            body = body.child(Label::new(format!("{label}：{text}")).size(LabelSize::Small));
                        }
                    }
                    item = item.child(body);
                }
                item
            }))
    }

    fn member_activity<'a>(&self, index: usize, member: &Member, state: &'a Snapshot) -> MemberActivity<'a> {
        let tasks = state.tasks.iter().filter(|task| task.owner == Some(index));
        let done = tasks.clone().filter(|task| task.done).count();
        let mut claimed = tasks.filter(|task| !task.done);
        let current = claimed.next();
        let others = claimed.count();
        let waiting = self.rounds.viewing.is_none() && self.waiting.get(index) == Some(&true);
        let outcome = member.outcome.as_ref().and_then(|row| row["outcome"].as_str());
        let status = if waiting { "等待授权或回答" }
            else if state.phase == Phase::Cancelled { "已停止" }
            else if state.phase == Phase::Recovery { "待恢复" }
            else if self.rounds.viewing.is_none() && self.control.as_ref().is_some_and(Control::stopped) { "停止中" }
            else if outcome == Some("blocked") { "受阻" }
            else if !state.phase.accepts_updates() || outcome == Some("complete") { "已结束" }
            else if state.phase == Phase::Waiting { "等待输入" }
            else if outcome == Some("waiting") { "等待同伴" }
            else if index != 0 && member.turn == 0 && state.first_task_wait().is_some() { "等待首个任务" }
            else if member.turn == 0 { "准备中" }
            else if member.acknowledged != state.revision { "接收需求中" }
            else if index == 0 && state.first_task_wait().is_some() { "拆分任务中" }
            else if member.active && current.is_some() { "执行中" }
            else if let Some(task) = current { self.task_status(task, state) }
            else if member.active && done == 0 { "探索中" }
            else if member.active { "协作中" }
            else { "空闲" };
        MemberActivity { status, warning: waiting || outcome == Some("blocked"), current, others, done }
    }

    fn member_card(&self, worker: usize, links: &MemberLinks, state: &Snapshot, cx: &Context<Self>) -> AnyElement {
        let index = worker - 1;
        let Some(member) = state.members.get(index) else { return gpui::Empty.into_any_element() };
        let activity = self.member_activity(index, member, state);
        let MemberActivity { current, others, done, status, .. } = activity;
        let mut card = self.node_button(BoardNode::Member(worker), format!("成员 {worker}，{}，{status}，任务与共享记录", member.model), cx)
            .flex_1().min_w(rems(12.)).p_2().gap_1()
            .child(h_flex().justify_between().flex_wrap().gap_1()
                .child(member_badge(worker, cx))
                .child(activity.status_label()))
            .child(caption(member.model.clone()).truncate_middle());
        if let Some(task) = current {
            let title = task.body["title"].as_str().unwrap_or_default();
            card = card.child(h_flex().gap_1().min_w_0()
                .child(div().flex_1().min_w_0().child(Label::new(format!("#{} {title}", task.number)).truncate()))
                .when(others > 0, |row| row.child(caption(format!("+{others}")))));
        } else if done > 0 {
            card = card.child(caption(format!("已完成 {done} 项")));
        }
        if self.section == BoardSection::Shared && !links.references.is_empty() {
            let mut tags = v_flex().gap_1().min_w_0();
            for &source in links.references.keys().rev().take(2) {
                let Some(finding) = self.shared.finding(state, source) else { continue };
                let Some(author) = record_worker(finding) else { continue };
                let text = format!("来自 {author} · {}", shared_title(finding, state));
                let label = format!("成员 {worker} 引用成员 {author} 的线索 #{source}");
                tags = tags.child(self.node_button(BoardNode::Reference { worker, source }, label, cx)
                    .px_1().py_0p5().min_w_0()
                    .child(Label::new(text).size(LabelSize::Small).color(Color::Accent).truncate()));
            }
            card = card.child(h_flex().gap_1().min_w_0()
                .child(tags.flex_1())
                .when(links.references.len() > 2, |row| row.child(caption(format!("+{}", links.references.len() - 2)))));
        }
        let footer = h_flex().flex_wrap().gap_2()
            .child(caption("任务与共享记录").color(Color::Accent))
            .when(self.section == BoardSection::Shared && !links.published.is_empty(), |row| {
                row.child(caption(format!("共享 {} 项", links.published.len())))
            })
            .when(self.section == BoardSection::Shared && !links.imported.is_empty(), |row| {
                row.child(caption(format!("导入 {} 项", links.imported.len())))
            });
        BoardTabStop {
            node: BoardNode::Member(worker),
            button: card.child(footer),
            map: self.shared.map_scroll.clone(),
            target: BoardScrollTarget::Member(self.shared.member_scroll.clone(), index),
        }.into_any_element()
    }

    fn shared_link(&self, node: BoardNode, label: String, cx: &Context<Self>) -> gpui::Stateful<Div> {
        let colors = cx.theme().colors();
        h_flex().id(SharedString::from(format!("team-related-{node:?}")))
            .role(gpui::Role::Button).aria_label(label.clone())
            .cursor_pointer().gap_1().min_w_0().py_0p5().rounded_sm()
            .hover(|style| style.bg(colors.element_hover))
            .focus_visible(|style| style.bg(colors.element_selected))
            .child(Label::new(label).size(LabelSize::Small).color(Color::Accent).line_clamp(2))
            .child(Icon::new(IconName::ChevronRight).size(IconSize::XSmall).color(Color::Accent))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.section = BoardSection::Shared;
                this.shared.select(Some(node));
                this.focus.focus(window, cx);
                cx.notify();
            }))
    }

    fn related_node(&self, node: BoardNode, label: String, cx: &Context<Self>) -> BoardTabStop {
        BoardTabStop {
            node,
            button: self.shared_link(node, label, cx),
            map: self.shared.map_scroll.clone(),
            target: BoardScrollTarget::Detail(self.shared.detail_scroll.clone()),
        }
    }

    fn selection_details(&self, node: BoardNode, state: &Snapshot, cx: &Context<Self>) -> AnyElement {
        let (title, content) = match node {
            BoardNode::Member(worker) => (
                format!("成员 {worker} · 任务与共享记录"), self.member_details(worker, state, cx),
            ),
            BoardNode::Shared(source) => {
                let Some(item) = self.shared.item(source) else { return gpui::Empty.into_any_element() };
                let content = match item {
                    SharedItem::Finding(_) => self.finding_details(source, None, state, cx),
                    SharedItem::Publication(index) => {
                        let Some(record) = state.publications.get(index) else { return gpui::Empty.into_any_element() };
                        self.publication_details(source, record, state, cx)
                    }
                };
                (format!("{} #{source}", item.label()), content)
            }
            BoardNode::Reference { worker, source } => (
                format!("成员 {worker} 引用了线索 #{source}"), self.finding_details(source, Some(worker), state, cx),
            ),
        };
        v_flex().size_full().pt_2().gap_1()
            .border_t_1().border_color(cx.theme().colors().border_variant)
            .child(h_flex().flex_none().justify_between().gap_2()
                .child(Label::new(title).weight(gpui::FontWeight::SEMIBOLD))
                .child(IconButton::new("close-team-selection", IconName::Close).aria_label("关闭所选详情").tab_index(0_isize)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.shared.select(None);
                        this.focus.focus(window, cx);
                        cx.notify();
                    }))))
            .child(v_flex().id("team-selection-content")
                .flex_1().min_h_0().overflow_y_scroll().track_scroll(&self.shared.detail_scroll)
                .child(content.flex_none()))
            .into_any_element()
    }

    fn member_details(&self, worker: usize, state: &Snapshot, cx: &Context<Self>) -> Div {
        let mut content = v_flex().min_w_0().gap_2();
        let Some(links) = self.shared.members.get(&worker) else { return content };
        let tasks = state.tasks.iter().filter(|task| task.owner == Some(worker - 1));
        if let Some(member) = state.members.get(worker - 1) {
            content = content.child(caption(member.status.clone()));
        }
        if tasks.clone().next().is_none() {
            content = content.child(caption("尚未认领任务"));
        }
        for task in tasks {
            let title = task.body["title"].as_str().unwrap_or_default();
            let mut item = v_flex().gap_1()
                .child(Label::new(format!("#{} · {title} · {}", task.number, self.task_status(task, state))));
            let previous = &task.body["previous_result"];
            if let Some(summary) = task.body["summary"].as_str() {
                item = item.child(caption(summary.to_owned()));
                if let Some(reason) = task.body["no_findings_reason"].as_str() {
                    item = item.child(caption(format!("未采用同伴线索：{reason}")));
                }
                if let Some(sources) = task.body["source_refs"].as_array() && !sources.is_empty() {
                    item = item.child(caption(format!("源码引用 · {} 处", sources.len())));
                    for source in sources {
                        if let Some(path) = source["path"].as_str() {
                            item = item.child(caption(format!("{path}:{}-{}", source["start_line"], source["end_line"])));
                        }
                    }
                }
            } else if let Some(summary) = previous["summary"].as_str() {
                item = item.child(caption(format!("上次结果（版本 {}）：{summary}", previous["revision"].as_u64().unwrap_or(1))));
            }
            content = content.child(item);
        }
        if !links.published.is_empty() {
            content = content.child(caption(format!("已共享 · {} 项", links.published.len())));
            for &id in links.published.iter().rev() {
                let Some(item) = self.shared.item(id) else { continue };
                let Some(record) = item.record(state) else { continue };
                let label = format!("{} #{id} · {}", item.label(), shared_title(record, state));
                content = content.child(self.related_node(BoardNode::Shared(id), label, cx));
            }
        }
        if !links.imported.is_empty() {
            content = content.child(caption(format!("已导入的成果 · {} 项", links.imported.len())));
            for &id in links.imported.iter().rev() {
                let Some(record) = self.shared.item(id).and_then(|item| item.record(state)) else { continue };
                let label = format!("成果 #{id} · 来自成员 {} · {}", record["worker"], shared_title(record, state));
                content = content.child(self.related_node(BoardNode::Shared(id), label, cx));
            }
        }
        if let Some(member) = state.members.get(worker - 1)
            && !member.received_findings.is_empty()
        {
            content = content.child(caption(format!("本版本已收到 {} 条同伴线索", member.received_findings.len())));
        }
        if !links.references.is_empty() {
            content = content.child(caption(format!("引用的线索 · {}", links.references.len())));
            for (&source, citations) in &links.references {
                let Some(finding) = self.shared.finding(state, source) else { continue };
                let title = shared_title(finding, state);
                let label = format!("来自成员 {} · {title} · {} 次", finding["worker"], citations.len());
                content = content.child(self.related_node(BoardNode::Reference { worker, source }, label, cx));
            }
        }
        content
    }

    fn publication_details(&self, id: u64, record: &Value, state: &Snapshot, cx: &Context<Self>) -> Div {
        let mut content = v_flex().gap_2().min_w_0()
            .child(h_flex().flex_wrap().gap_2()
                .when_some(record_worker(record), |row, worker| {
                    row.child(self.related_node(BoardNode::Member(worker), format!("成员 {worker} 发布"), cx))
                })
                .when_some(previous_revision(record, state), |row, revision| row.child(caption(format!("需求版本 {revision}")))))
            .child(Label::new(record["summary"].as_str().unwrap_or_default().to_owned()));
        for (key, label) in [("interfaces", "接口"), ("unfinished", "待完成")] {
            if let Some(text) = record[key].as_str().filter(|text| !text.trim().is_empty()) {
                content = content.child(caption(format!("{label}：{text}")));
            }
        }
        let Some(files) = record["files"].as_object().filter(|files| !files.is_empty()) else {
            return content.child(caption("本次发布不包含文件。"));
        };
        let mut importers = self.shared.importers(id).peekable();
        if importers.peek().is_none() {
            content = content.child(caption("暂无同伴导入记录。"));
        }
        for worker in importers {
            content = content.child(self.related_node(BoardNode::Member(worker), format!("成员 {worker} 已导入"), cx));
        }
        if state.mode == CollaborationMode::Investigate {
            for (name, note) in files {
                content = content.child(caption(name.clone())).child(Label::new(note.as_str().unwrap_or_default().to_owned()));
            }
            return content;
        }
        const FILE_PREVIEW_LIMIT: usize = 32;
        let count = files.len();
        let heading = if count > FILE_PREVIEW_LIMIT {
            format!("发布文件 · 显示前 {FILE_PREVIEW_LIMIT} 个，共 {count} 个")
        } else {
            format!("发布文件 · {count} 个")
        };
        content.child(caption(heading)).children(files.iter().take(FILE_PREVIEW_LIMIT).map(|(path, version)| {
            let label = if version.is_null() { format!("删除 · {path}") } else { path.clone() };
            caption(label).truncate_middle()
        }))
    }

    fn finding_details(&self, source: u64, only_worker: Option<usize>, state: &Snapshot, cx: &Context<Self>) -> Div {
        let mut content = v_flex().gap_2().min_w_0();
        let Some(finding) = self.shared.finding(state, source) else { return content };
        let author = record_worker(finding);
        content = content.child(h_flex().flex_wrap().gap_2()
            .when_some(author, |row, worker| row.child(self.related_node(BoardNode::Member(worker), format!("成员 {worker} 发现"), cx)))
            .when(only_worker.is_some(), |row| row.child(self.related_node(BoardNode::Shared(source), "查看全部引用".into(), cx))))
            .child(event_context(state, finding["task_id"].as_u64(), finding["revision"].as_u64(), finding["timestamp"].as_i64()))
            .when_some(finding["topic"].as_str(), |view, topic| view.child(caption(format!("主题：{topic}"))))
            .when_some(finding["severity"].as_str(), |view, severity| view.child(caption(format!("重要程度：{severity}"))))
            .when_some(finding["evidence_ref"].as_str(), |view, reference| view.child(caption(format!("依据：{reference}"))))
            .child(Label::new(finding["summary"].as_str().unwrap_or_default().to_owned()));
        if only_worker.is_none() && let Some(delivery) = finding_delivery(finding, state) {
            content = content.child(caption(delivery));
        }
        if only_worker.is_none()
            && let Ok(index) = state.citations.binary_search_by_key(&source, |citation| citation.id)
            && let Some(citation) = state.citations.get(index)
        {
            for &origin in &citation.sources {
                let Some(original) = self.shared.finding(state, origin) else { continue };
                let target = BoardNode::Reference { worker: citation.worker, source: origin };
                let label = format!("同时引用了 #{origin} · {}", shared_title(original, state));
                content = content.child(self.related_node(target, label, cx));
            }
        }
        for (&worker, links) in &self.shared.members {
            if only_worker.is_some_and(|selected| selected != worker) { continue; }
            let Some(citations) = links.references.get(&source) else { continue };
            let target = if only_worker.is_some() { BoardNode::Member(worker) } else { BoardNode::Reference { worker, source } };
            let mut reasons = v_flex().gap_1().pl_2().border_l_2().border_color(member_accent(worker, cx))
                .child(self.related_node(target, format!("成员 {worker} 的引用理由"), cx));
            for &index in citations {
                let Some(citation) = state.citations.get(index) else { continue };
                use agent::collaboration::Assessment;
                let label = match citation.assessment {
                    Some(Assessment::Adopt) => "采用",
                    Some(Assessment::Confirm) => "独立确认",
                    Some(Assessment::Qualify) => "限定条件",
                    Some(Assessment::Refute) => "反驳",
                    Some(Assessment::Unresolved) => "待定",
                    None => "引用",
                };
                let mut usage = v_flex().id(SharedString::from(format!("team-citation-{}", citation.id))).gap_1()
                    .child(event_context(state, citation.task_id, Some(citation.revision), Some(citation.timestamp)))
                    .child(Label::new(format!("{label}：{}", citation.summary))
                        .when(matches!(citation.assessment, Some(Assessment::Refute)), |label| label.color(Color::Warning)));
                for &other in &citation.sources {
                    if other == source { continue; }
                    let Some(original) = self.shared.finding(state, other) else { continue };
                    let target = BoardNode::Reference { worker, source: other };
                    let label = format!("本次还引用了 #{other} · {}", shared_title(original, state));
                    usage = usage.child(self.related_node(target, label, cx));
                }
                if self.shared.finding(state, citation.id).is_some() {
                    usage = usage.child(self.related_node(BoardNode::Shared(citation.id), format!("同时发布的线索 #{}", citation.id), cx));
                }
                reasons = reasons.child(usage);
            }
            content = content.child(reasons);
        }
        content
    }

    fn conversation_link() -> Div {
        h_flex().flex_none().gap_0p5()
            .child(caption("查看会话").color(Color::Accent))
            .child(Icon::new(IconName::ChevronRight).size(IconSize::XSmall).color(Color::Accent))
    }

    fn no_session_label(&self) -> &'static str {
        if self.history_root.is_some() || self.rounds.viewing.is_some() || self.rounds.restored.is_some() { "历史记录未保存会话" }
        else if self.worker_sessions.is_empty() && self.control.as_ref().is_some_and(|control| !control.stopped()) { "会话准备中" }
        else { "无会话记录" }
    }

    fn member_row(&self, index: usize, member: &Member, state: &Snapshot, cx: &Context<Self>) -> AnyElement {
        let worker = index + 1;
        let activity = self.member_activity(index, member, state);
        let session = self.viewable_session(index);
        let summary = session.map(|session| session.transcript.summary.clone()).unwrap_or_default();
        let action = summary.tool.or_else(|| {
            let task = activity.current?;
            Some(format!("#{} {}", task.number, task.body["title"].as_str()?).into())
        });
        let identity = h_flex().flex_wrap().gap_2()
            .child(member_badge(worker, cx))
            .child(activity.status_label())
            .when(member.turn > 0, |row| row.child(caption(format!("成员回合 {}", member.turn))));
        let content = v_flex().flex_1().min_w_0().gap_1()
            .child(h_flex().flex_wrap().gap_2().min_w_0()
                .child(identity)
                .when_some(action, |row, action| row.child(div().flex_1().flex_basis(rems(10.)).min_w_0()
                    .child(Label::new(action).render_code_spans().size(LabelSize::Small).truncate()))))
            .child(h_flex().flex_wrap().gap_1p5().min_w_0()
                .child(div().flex_1().flex_basis(rems(12.)).min_w_0().child(caption(member.model.clone()).truncate_middle()))
                .when_some(summary.usage, |row, usage| row.child(caption(usage))));
        let colors = cx.theme().colors();
        h_flex().id(("team-member-row", index)).min_w_0().gap_2().p_2().rounded_md()
            .bg(colors.element_background).border_1().border_color(colors.border_variant)
            .child(content)
            .when_some(session, |row, session| {
                row.role(gpui::Role::Button).aria_label(format!("查看成员 {worker} 的会话，{}，{}", activity.status, member.model))
                    .track_focus(&session.opener).tab_index(0).cursor_pointer()
                    .hover(|style| style.bg(colors.element_hover))
                    .focus_visible(|style| style.border_color(colors.text_accent))
                    .child(Self::conversation_link())
                    .on_click(cx.listener(move |this, _, window, cx| this.open_member(index, window, cx)))
            })
            .when(session.is_none(), |row| row.child(caption(self.no_session_label())))
            .into_any_element()
    }

    fn runtime_info(&self, run: &Run, state: &Snapshot, cx: &Context<Self>) -> Div {
        let expanded = self.runtime_expanded;
        v_flex().min_w_0().gap_2().pt_2().border_t_1().border_color(cx.theme().colors().border_variant)
            .child(h_flex().min_w_0().gap_2()
                .child(Button::new("team-runtime", "运行信息").tab_index(0_isize)
                    .start_icon(Icon::new(if expanded { IconName::ChevronDown } else { IconName::ChevronRight }).size(IconSize::Small))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.runtime_expanded = !this.runtime_expanded;
                        cx.notify();
                    })))
                .child(div().flex_1().min_w_0().child(caption(project_name(&state.root)).truncate())))
            .when(expanded, |info| info.child(v_flex().min_w_0().pl_2().gap_1p5()
                .child(caption(format!("需求版本 {}", state.revision)))
                .children(state.updates.iter().enumerate().rev().take(12).map(|(index, text)| {
                    Label::new(format!("补充需求 {}：{}", index + 1, util::truncate_and_trailoff(text, 512)))
                }))
                .when(matches!(state.phase, Phase::Preparing | Phase::Running), |info| info.child(caption(state.detail.clone())))
                .when_some(state.target_root.as_ref(), |info, root| info.child(caption(format!("项目：{}", root.display()))))
                .child(caption(format!("恢复目录：{}", run.directory.display())))
                .when(state.mode == CollaborationMode::Deliver && (state.delivery.is_none() || state.can_reclaim_workspace()), |info| info.children(state.members.iter().enumerate().map(|(index, _)| {
                    caption(format!("成员 {}：{}", index + 1, run.member_path(index).display()))
                })))))
    }

    fn details(&self, run: &Run, state: &Snapshot, cx: &Context<Self>) -> AnyElement {
        let summary = format!("协作目标：{}\n状态：{}。{}", state.task, self.status(state), state.detail);
        let members = v_flex().gap_1().min_w_0()
            .child(Label::new(format!("成员动态 · {}", state.members.len())).weight(gpui::FontWeight::SEMIBOLD))
            .children(state.members.iter().enumerate().map(|(index, member)| self.member_row(index, member, state, cx)));
        let analysis = state.mode == CollaborationMode::Investigate;
        let counts = if analysis {
            format!("{} 条线索 · {} 次复核 · {} 次笔记发布", state.findings.len(), state.citations.len(), state.publications.len())
        } else if state.publications.is_empty() && state.checks.is_empty() && state.services.is_empty() {
            "暂无发布、检查或服务".to_owned()
        } else {
            format!("发布 {} · 检查 {} · 服务 {}", state.publications.len(), state.checks.len(), state.services.len())
        };
        let mut details = v_flex().gap_1p5().min_w_0().pt_3().border_t_1().border_color(cx.theme().colors().border_variant)
            .child(h_flex().flex_wrap().gap_2()
                .child(Label::new(if analysis { "分析报告" } else { "成果与交付" }).weight(gpui::FontWeight::SEMIBOLD))
                .child(caption(counts)))
            .when(!matches!(state.phase, Phase::Preparing | Phase::Running) && !state.detail.is_empty(), |details| {
                details.child(Label::new(state.detail.clone()).size(LabelSize::Small))
            })
            .when(analysis && state.phase == Phase::Completed, |details| {
                details.child(Label::new(state.analysis_summary().to_owned()))
                    .child(caption("导出包含本版共享线索、复核、发布及明确选入报告的笔记，不含其余私人草稿。"))
            })
            .when(!analysis && state.delivery.as_ref().is_some_and(|delivery| !delivery.outputs_unconfirmed && !delivery.verification_required), |details| {
                details.child(caption("无需额外验证"))
            });
        for (label, rows) in [("发布", &state.publications), ("检查", &state.checks)] {
            for row in rows.iter().rev().take(12) {
                let status = if row["finished"] == false { "待结算" } else if row["reusable"] == true { "已通过" }
                    else if !row["reusable"].is_null() { "不可复用" } else { "" };
                details = details.child(Label::new(format!("{label} {} {status}：{}", row["id"], row["summary"].as_str().unwrap_or_default())));
            }
        }
        for (name, service) in &state.services {
            let status = match service["state"].as_str() {
                Some("stopped") => "已停止",
                Some("stale") => "已失效",
                _ if service["ready"] == true => "就绪",
                _ => "准备中",
            };
            details = details.child(Label::new(format!("{name} · 成员 {} · {status}", service["owner"])));
        }
        if let Some(reason) = state.journal.iter().find_map(|event| event["reason"].as_str())
            && reason != state.detail.as_str()
        {
            details = details.child(attention(format!("中断原因：{reason}")));
        }
        for event in state.journal.iter().rev().filter(|event| event["confirmed"] == true).take(12) {
            details = details.child(Label::new(format!("成员 {} 已导入发布 {}", event["worker"], event["publication_id"])));
        }
        if let Some(candidate) = &state.candidate && let Some(files) = candidate["manifest"]["changes"].as_array() {
            details = details.child(Label::new(format!("候选差异 · {} 项", files.len())))
                .children(files.iter().take(24).map(|file| Label::new(format!("{} {}", if file["after"].is_null() { "删除" } else if file["before"].is_null() { "新增" } else { "修改" }, file["name"]))));
        }
        let mut board = v_flex().id("team-details-body").tab_group().track_scroll(&self.details_scroll)
            .flex_1().min_h_0().min_w_0().overflow_y_scroll().p_4().gap_3()
            .child(members.flex_none())
            .when_some(state.delivery.as_ref(), |board, delivery| {
                board.when(delivery.outputs_unconfirmed, |board| {
                    board.child(attention("未声明产物清单，存在未交付的忽略项，不能确认完整交付"))
                }).when(delivery.verification_required, |board| {
                    board.child(attention(format!("需要针对性验证：合并并发修改 {} 项，依赖清单变更 {} 项，未交付依赖环境 {} 个",
                        delivery.merged_paths.len(), delivery.environment_files_changed.len(), delivery.environment_directories_omitted.len())))
                }).when(!delivery.cleanup_complete && state.phase != Phase::Cleaning, |board| {
                    board.child(attention("临时副本未完全清理，手动回收前请先核对需要保留的产物"))
                })
            })
            .child(details.flex_none())
            .child(h_flex().child(Button::new("team-reference", "引用摘要到主会话草稿").tab_index(0_isize)
                .on_click(cx.listener(move |this, _, window, cx| {
                    if let Some(owner) = this.owner.upgrade() {
                        let editor = owner.read(cx).message_editor.clone();
                        if editor.read(cx).is_empty(cx) {
                            let content = match &this.run {
                                Some(run) if run.snapshot().delivery.is_some() || run.snapshot().phase == Phase::Recovery => run.snapshot().delivery_report(),
                                _ => summary.clone(),
                            };
                            editor.update(cx, |editor, cx| editor.append_message(vec![content.into()], None, window, cx));
                            this.notice = Some("摘要已写入草稿，尚未发送".into());
                        } else { this.notice = Some("主会话已有草稿，未覆盖".into()); }
                    } else { this.notice = Some("原会话已关闭".into()); }
                    cx.notify();
                }))));
        if self.control.is_none() && !self.maintenance {
            let mut actions = h_flex().flex_wrap().gap_2();
            for (id, label, action) in [("team-reconcile", "核对磁盘", Maintenance::Reconcile), ("team-close", "保留成果并结束", Maintenance::Close),
                ("team-export", "导出各成员差异", Maintenance::Export(false)), ("team-report", "导出脱敏报告", Maintenance::Export(true)),
                ("team-clean", "清理重试日志", Maintenance::Clear), ("team-reclaim", "回收临时工作区", Maintenance::Reclaim)] {
                if analysis && matches!(action, Maintenance::Reconcile | Maintenance::Reclaim) { continue; }
                let label = if analysis && matches!(action, Maintenance::Export(false)) { "导出分析报告" } else { label };
                if matches!(action, Maintenance::Reclaim) {
                    if !state.can_reclaim_workspace() { continue; }
                } else if state.phase != Phase::Recovery && !matches!(action, Maintenance::Export(_)) { continue; }
                if matches!(action, Maintenance::Reconcile | Maintenance::Export(false)) && state.preparation_only() { continue; }
                if matches!(action, Maintenance::Clear) && run.clearable_events() == 0 { continue; }
                actions = actions.child(Button::new(id, label).on_click(cx.listener(move |this, _, window, cx| this.maintain(action, window, cx))));
            }
            board = board.child(actions);
        }
        board.child(self.runtime_info(run, state, cx).flex_none()).into_any_element()
    }
}
