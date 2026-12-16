use crate::{ExtensionSettings, ExtensionStore, capability_granter::CapabilityGranter};
use crate::wasm_host::{editor::{EditorInstance, Registration}, editor_io::EditorState};
use collections::{HashMap, HashSet};
use anyhow::{Context as _, Result};
use extension::ExtensionManifest;
use futures::{FutureExt, StreamExt, channel::mpsc, select_biased};
use gpui::{App, AppContext as _, Context, EntityId, EventEmitter, Task};
use gpui_tokio::Tokio;
use project::{Project, buffer_store::LocalBufferSaved, trusted_worktrees::TrustedWorktrees};
use settings::{Settings, SettingsStore};
use std::{path::{Path, PathBuf}, sync::Arc, time::{Duration, Instant}};
use util::ResultExt;

pub struct EditorNotification {
    pub project: Option<EntityId>,
    pub message: String,
    pub error: bool,
}

impl EventEmitter<EditorNotification> for ExtensionStore {}

pub struct EditorStatus {
    pub label: String,
    pub connected: bool,
    pub tooltip: String,
    messages: HashMap<EntityId, (String, Task<()>)>,
}

impl EditorStatus {
    pub fn message(&self, project: EntityId) -> Option<&str> {
        self.messages.get(&project).map(|(message, _)| message.as_str())
    }

    fn show_message(
        &mut self,
        id: Arc<str>,
        project: EntityId,
        message: String,
        cx: &mut Context<ExtensionStore>,
    ) {
        let dismiss = cx.spawn(async move |store, cx| {
            cx.background_executor().timer(Duration::from_secs(3)).await;
            store.update(cx, |store, cx| {
                if let Some(status) = store.editor_extensions.get_mut(&id)
                    .and_then(|session| session.status.as_mut())
                {
                    status.messages.remove(&project);
                    cx.notify();
                }
            }).log_err();
        });
        self.messages.insert(project, (message, dismiss));
        cx.notify();
    }
}

struct Save {
    project: EntityId,
    root: Arc<Path>,
    path: PathBuf,
    language: String,
    text: language::Rope,
}

struct SaveQueue {
    languages: Vec<String>,
    sender: mpsc::Sender<Save>,
}

pub(super) struct PendingInstall {
    queue: SaveQueue,
    receiver: mpsc::Receiver<Save>,
}

impl PendingInstall {
    fn new(languages: Vec<String>) -> Self {
        let (sender, receiver) = mpsc::channel(32);
        Self { queue: SaveQueue { languages, sender }, receiver }
    }
}

fn report_unsent(id: &str, receiver: &mut mpsc::Receiver<Save>, cx: &mut Context<ExtensionStore>) {
    let mut projects = HashSet::default();
    while let Some(Some(save)) = receiver.next().now_or_never() {
        if projects.insert(save.project) {
            cx.emit(EditorNotification {
                project: Some(save.project),
                error: true,
                message: format!("{id} 初始化或运行失败，排队的保存未发送，请恢复后重新保存"),
            });
        }
    }
}

pub(super) struct Session {
    queue: SaveQueue,
    menu: Vec<(String, Arc<str>)>,
    status: Option<EditorStatus>,
    _task: Task<()>,
}

pub(super) fn init(cx: &mut App) {
    cx.observe_new::<Project>(|project, _, cx| {
        if !project.is_local() { return; }
        cx.subscribe(project.buffer_store(), |project, _, saved: &LocalBufferSaved, cx| {
            let Some(store) = ExtensionStore::try_global(cx) else { return };
            let extensions = store.read(cx);
            if extensions.editor_extensions.is_empty() && extensions.editor_installs.is_empty() {
                return;
            }
            let language = match &saved.language {
                Some(language) => language.to_string(),
                None => {
                    let file: Arc<dyn language::File> = saved.file.clone();
                    let registry = project.languages();
                    let Some(name) = registry.language_for_file(&file, Some(&saved.text), cx)
                        .and_then(|id| registry.language_name_for_id(id)) else { return };
                    name.to_string()
                }
            };
            let targets = extensions.editor_installs.iter()
                .map(|(id, install)| (id, &install.queue))
                .chain(extensions.editor_extensions.iter()
                    .filter(|(id, _)| !extensions.editor_installs.contains_key(*id))
                    .map(|(id, session)| (id, &session.queue)))
                .filter(|(_, queue)| queue.languages.contains(&language))
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            if targets.is_empty() {
                return;
            }
            let worktree = saved.file.worktree.read(cx);
            if !worktree.is_visible() { return; }
            let worktree_id = worktree.id();
            let root = worktree.abs_path();
            let path = worktree.absolutize(&saved.file.path);
            let Some(trust) = TrustedWorktrees::try_get_global(cx) else { return };
            if !trust.update(cx, |trust, cx| trust.can_trust(&project.worktree_store(), worktree_id, cx)) {
                return;
            }
            let project_id = cx.entity_id();
            store.update(cx, |store, cx| {
                for id in targets {
                    let queue = if let Some(install) = store.editor_installs.get_mut(&id) {
                        &mut install.queue
                    } else if let Some(session) = store.editor_extensions.get_mut(&id) {
                        &mut session.queue
                    } else {
                        continue;
                    };
                    if queue.sender.try_send(Save {
                        project: project_id,
                        root: root.clone(),
                        path: path.clone(),
                        language: language.clone(),
                        text: saved.text.clone(),
                    }).is_err() {
                        cx.emit(EditorNotification {
                            project: Some(project_id), error: true,
                            message: format!("{id}：保存队列已满或扩展已停止，本次未发送"),
                        });
                    }
                }
            });
        }).detach();
    }).detach();

    let mut previous = ExtensionSettings::get_global(cx).editor_extensions.clone();
    cx.observe_global::<SettingsStore>(move |cx| {
        let current = &ExtensionSettings::get_global(cx).editor_extensions;
        if *current == previous { return; }
        let old = std::mem::replace(&mut previous, current.clone());
        ExtensionStore::global(cx).update(cx, |store, cx| {
            let entries = store.extension_index.extensions.values().filter(|entry| {
                let id = &entry.manifest.id;
                !entry.dev && entry.manifest.editor.is_some() && !store.editor_installs.contains_key(id)
                    && old.get(id) != previous.get(id)
            }).map(|entry| entry.manifest.clone()).collect::<Vec<_>>();
            for manifest in entries {
                store.start_editor_extension(manifest, cx);
            }
        });
    }).detach();
}

impl ExtensionStore {
    pub fn install_editor_extension(
        &mut self,
        manifest: ExtensionManifest,
        wasm: Vec<u8>,
        grant: settings::EditorExtensionGrant,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let id = manifest.id.clone();
        if self.outstanding_operations.contains_key(&id) {
            return Task::ready(Err(anyhow::anyhow!("扩展 {id} 正在更新")));
        }
        let destination = self.installed_dir.join(id.as_ref());
        let staging = self.staging_dir.clone();
        let fs = self.fs.clone();
        let host = self.wasm_host.clone();
        let settings = ExtensionSettings::get_global(cx).editor_extensions.get(&id).cloned().unwrap_or_default();
        self.editor_installs.insert(id.clone(), PendingInstall::new(grant.languages.clone()));
        self.outstanding_operations.insert(id.clone(), crate::ExtensionOperation::Install);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let _finish = cx.on_drop(&this, {
                let id = id.clone();
                move |store, cx| {
                    store.outstanding_operations.remove(&id);
                    if let Some(mut pending) = store.editor_installs.remove(&id) {
                        report_unsent(&id, &mut pending.receiver, cx);
                    }
                    cx.notify();
                }
            });
            manifest.validate_editor()?;
            let editor = manifest.editor.as_ref().context("请选择已编译的编辑器扩展目录")?;
            anyhow::ensure!(
                crate::requested_editor_grant(editor, &wasm, &settings)? == grant,
                "安装期间扩展权限发生变化，请重新确认"
            );
            fs.create_dir(&staging).await?;
            let temporary = tempfile::tempdir_in(&staging)?;
            let package = temporary.path().join("package");
            let previous = temporary.path().join("previous");
            fs.create_dir(&package).await?;
            fs.atomic_write(package.join("extension.toml"), toml::to_string(&manifest)?).await?;
            let mut body = futures::io::Cursor::new(wasm.as_slice());
            let body = std::pin::Pin::new(&mut body);
            fs.create_file_with(&package.join("extension.wasm"), body).await?;

            // The previous files, grant and running instance stay in place until initialize succeeds.
            let port = grant.port;
            let state = EditorState::new(grant.clone(), settings.options.to_string());
            let ready = host.load_editor(wasm, &manifest, state, cx).await?;
            let current = cx.update(|cx| ExtensionSettings::get_global(cx)
                .editor_extensions.get(&id).cloned().unwrap_or_default());
            anyhow::ensure!(settings == current, "初始化期间扩展设置已变化，请重试安装");
            let replacing = fs.metadata(&destination).await?.is_some();
            if replacing {
                let old = ExtensionManifest::load(fs.clone(), &destination).await?;
                anyhow::ensure!(old.id == id && old.editor.is_some(), "已有同名的非编辑器扩展，请先卸载");
                fs.rename(&destination, &previous, Default::default()).await?;
            }
            if let Err(error) = fs.rename(&package, &destination, fs::RenameOptions {
                create_parents: true, ..Default::default()
            }).await {
                if replacing && let Err(restore) = fs.rename(&previous, &destination, Default::default()).await {
                    let backup = temporary.keep();
                    anyhow::bail!("安装失败: {error}，恢复失败: {restore}，原扩展保存在 {backup:?}");
                }
                return Err(error);
            }
            let save_grant = cx.update(|cx| {
                let current = ExtensionSettings::get_global(cx).editor_extensions.get(&id);
                if current.and_then(|settings| settings.approved.as_ref()) == Some(&grant) {
                    return None;
                }
                let id = id.clone();
                Some(settings::update_settings_file_with_completion(fs.clone(), cx, move |settings, _| {
                    settings.extension.editor_extensions.entry(id).or_default().approved = Some(grant);
                }))
            });
            if let Some(write) = save_grant
                && let Err(error) = write.await.context("授权写入已取消").and_then(|result| result)
            {
                let restore = async {
                    fs.rename(&destination, &package, Default::default()).await?;
                    if replacing {
                        fs.rename(&previous, &destination, Default::default()).await?;
                    }
                    anyhow::Ok(())
                }.await;
                if let Err(restore) = restore {
                    let backup = temporary.keep();
                    anyhow::bail!("写入授权失败: {error}，恢复失败: {restore}，备份位置: {backup:?}");
                }
                return Err(error);
            }
            this.update(cx, |store, cx| store.reload(Some(id.clone()), cx))?.await;
            this.update(cx, |store, cx| {
                let queue = store.editor_installs.remove(&id).context("安装已取消")?;
                store.run_editor_extension(id.clone(), queue, port, Task::ready(Ok(ready)), cx);
                cx.emit(crate::Event::ExtensionInstalled(id));
                anyhow::Ok(())
            })??;
            Ok(())
        })
    }

    pub fn editor_statuses(&self) -> impl Iterator<Item = &EditorStatus> {
        self.editor_extensions.values().filter_map(|session| session.status.as_ref())
    }

    pub fn editor_menu(&self, language: &str) -> Vec<(String, Arc<str>)> {
        self.editor_extensions.values()
            .filter(|session| session.queue.languages.iter().any(|name| name == language))
            .flat_map(|session| session.menu.iter().cloned()).collect()
    }

    pub(super) fn start_editor_extension(&mut self, manifest: Arc<ExtensionManifest>, cx: &mut Context<Self>) {
        let Some(editor) = manifest.editor.clone() else { return };
        let id = manifest.id.clone();
        let settings = ExtensionSettings::get_global(cx).editor_extensions.get(&id).cloned().unwrap_or_default();
        let directory = self.installed_dir.join(id.as_ref());
        let fs = self.fs.clone();
        let host = self.wasm_host.clone();
        // Only host memory sees queued snapshots until the binary hash and full grant match.
        let approved = settings.approved.as_ref();
        let languages = approved.filter(|grant| grant.languages == editor.languages)
            .map(|grant| grant.languages.clone()).unwrap_or_default();
        let port = approved.and_then(|grant| grant.port);
        let loading = cx.spawn(async move |_, cx| {
            let wasm = fs.load_bytes(&directory.join("extension.wasm")).await?;
            let grant = CapabilityGranter::grant_editor(&editor, &wasm, &settings)?;
            let state = EditorState::new(grant, settings.options.to_string());
            host.load_editor(wasm, &manifest, state, cx).await
        });
        self.run_editor_extension(id, PendingInstall::new(languages), port, loading, cx);
    }

    fn run_editor_extension(
        &mut self,
        id: Arc<str>,
        pending: PendingInstall,
        port: Option<u16>,
        loading: Task<Result<(EditorInstance, Registration)>>,
        cx: &mut Context<Self>,
    ) {
        let session_id = id.clone();
        let PendingInstall { queue, mut receiver } = pending;
        let task = cx.spawn(async move |this, cx| {
            let result: Result<()> = async {
                let (mut instance, Registration { status_label, menu, probe_interval_ms }) = loading.await?;
                let interval = probe_interval_ms.filter(|_| port.is_some())
                    .map(|ms| Duration::from_millis(u64::from(ms.max(1000))));
                this.update(cx, |store, cx| {
                    if let Some(session) = store.editor_extensions.get_mut(&id) {
                        session.menu = menu.into_iter().map(|item| (item.label, item.insert_text.into())).collect();
                        if !status_label.is_empty() {
                            session.status = Some(EditorStatus {
                                label: status_label,
                                connected: false,
                                tooltip: "尚未连接".into(),
                                messages: HashMap::default(),
                            });
                        }
                        cx.notify();
                    }
                })?;
                let mut next_probe = Instant::now();
                loop {
                    let save = if interval.is_some() {
                        let delay = next_probe.saturating_duration_since(Instant::now());
                        select_biased! {
                            save = receiver.next().fuse() => Some(save.context("扩展已卸载")?),
                            _ = cx.background_executor().timer(delay).fuse() => None,
                        }
                    } else {
                        Some(receiver.next().await.context("扩展已卸载")?)
                    };
                    let probing = save.is_none();
                    let (returned, status, notification) = Tokio::spawn_result(cx, async move {
                        let (connected, notification) = if let Some(save) = save {
                            let project = Some(save.project);
                            let result = instance.deliver(save).await;
                            let connected = instance.store.data_mut().finish_save();
                            let (error, message) = match result {
                                Ok(message) => (false, message),
                                Err(error) => (true, format!("{error:#}")),
                            };
                            (connected, Some(EditorNotification { project, message, error }))
                        } else {
                            (Some(instance.store.data_mut().probe_local_tcp().await), None)
                        };
                        let status = if let Some(connected) = connected {
                            Some((connected, instance.bindings.call_on_probe(&mut instance.store, connected).await?))
                        } else { None };
                        Ok((instance, status, notification))
                    }).await?;
                    instance = returned;
                    if probing && let Some(interval) = interval {
                        next_probe = Instant::now() + interval;
                    }
                    this.update(cx, |store, cx| {
                        let mut editor_status = store.editor_extensions.get_mut(&id)
                            .and_then(|session| session.status.as_mut());
                        if let Some((connected, update)) = status {
                            if let Some(status) = editor_status.as_deref_mut()
                                && (status.connected != connected || status.tooltip != update.tooltip) {
                                status.connected = connected;
                                status.tooltip = update.tooltip;
                                if !connected {
                                    status.messages.clear();
                                }
                                cx.notify();
                            }
                            if let Some(message) = update.notification {
                                cx.emit(EditorNotification { project: None, message, error: false });
                            }
                        }
                        if let Some(notification) = notification {
                            if let Some(status) = editor_status
                                && let Some(project) = notification.project
                                && status.connected
                            {
                                if !notification.error {
                                    status.show_message(id.clone(), project, notification.message, cx);
                                    return;
                                }
                                if status.messages.remove(&project).is_some() {
                                    cx.notify();
                                }
                            }
                            cx.emit(notification);
                        }
                    })?;
                }
            }.await;
            if let Err(error) = result {
                log::error!("编辑器扩展 {id}: {error:#}");
                this.update(cx, |store, cx| {
                    store.editor_extensions.remove(&id);
                    report_unsent(&id, &mut receiver, cx);
                    cx.emit(crate::Event::ExtensionFailedToLoad(id.clone()));
                    cx.emit(EditorNotification { project: None, error: true, message: format!("{id}: {error:#}") });
                    cx.notify();
                }).log_err();
            }
        });
        self.editor_extensions.insert(session_id, Session {
            queue, status: None, menu: Vec::new(), _task: task,
        });
        cx.notify();
    }
}

impl EditorInstance {
    async fn deliver(&mut self, save: Save) -> Result<String> {
        let path = self.store.data_mut().begin_save(save.root, save.path).await?;
        self.bindings.call_on_document_saved(&mut self.store, &path, &save.language, &save.text.to_string())
            .await?.map_err(anyhow::Error::msg)
    }
}
