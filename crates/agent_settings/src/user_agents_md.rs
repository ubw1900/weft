//! User-global `AGENTS.md` support.
//!
//! Loads `~/.config/zed/AGENTS.md` (or the platform equivalent) into an
//! in-memory global, watches the file for changes, and surfaces read errors
//! through a caller-supplied notifier (so the host application can present
//! them with the same UI it uses for settings/keymap errors).
//!
//! Empty or whitespace-only files are treated as "no user `AGENTS.md`".
//! Read errors are also treated as "no user `AGENTS.md`" for the purpose of
//! the system prompt, but the error itself is exposed via
//! [`UserAgentsMdState::Error`] and forwarded to the notifier.
//!
//! The file is read in full, mirroring how project rules / repo `AGENTS.md`
//! files are loaded by the native agent today.

use std::{sync::Arc, time::Duration};

use anyhow::{Context as _, Result, ensure};
use fs::Fs;
use futures::{
    FutureExt as _, StreamExt as _,
    channel::{mpsc, oneshot},
};
use gpui::{App, AsyncApp, BorrowAppContext, Global, ReadGlobal, SharedString, Subscription, Task};
use settings::{GlobalRuleContent, Settings, SettingsStore};

use crate::{AgentSettings, merged_global_rules};

/// In-memory state of the user-global `AGENTS.md` file.
#[derive(Debug, Default, Clone, PartialEq)]
pub enum UserAgentsMdState {
    #[default]
    Loading,
    Missing,
    Empty,
    /// Original text for display and comparison before a confirmed write.
    Loaded(SharedString),
    /// The file exists but could not be read; carries the error message.
    Error(SharedString),
}

impl UserAgentsMdState {
    /// The original `AGENTS.md` text, if it has non-whitespace content.
    pub fn content(&self) -> Option<&SharedString> {
        match self {
            Self::Loaded(content) => Some(content),
            Self::Loading | Self::Missing | Self::Empty | Self::Error(_) => None,
        }
    }

    /// The most recent read error, if the file exists but could not be read.
    pub fn error(&self) -> Option<&SharedString> {
        match self {
            Self::Error(message) => Some(message),
            _ => None,
        }
    }
}

/// Global wrapper that owns the current [`UserAgentsMdState`] plus the watcher
/// task responsible for keeping it up to date.
///
/// Holding the [`Task`] in a `_watcher` field (matching the
/// `_settings_files_watcher` pattern in `SettingsStore`) ties the watcher's
/// lifetime to the data it produces: replacing or removing the global cancels
/// the watcher.
pub struct UserAgentsMd {
    snapshot: RuleSnapshot,
    prompt_content: Option<SharedString>,
    pub external_change: bool,
    pub write_error: Option<SharedString>,
    requests: mpsc::UnboundedSender<Request>,
    _watcher: Task<()>,
    _rules_subscription: Subscription,
}

impl Global for UserAgentsMd {}

impl UserAgentsMd {
    pub fn global(cx: &App) -> Option<&Self> {
        cx.try_global::<UserAgentsMd>()
    }

    pub fn state(&self) -> &UserAgentsMdState {
        &self.snapshot.file
    }

    /// Convenience accessor for the trimmed `AGENTS.md` content.
    pub fn content(&self) -> Option<&SharedString> {
        self.prompt_content.as_ref()
    }

    /// Convenience accessor for the most recent read error.
    pub fn error(&self) -> Option<&SharedString> {
        self.state().error()
    }
}

/// Initialize the user-global `AGENTS.md` watcher.
///
/// Starts a background task that watches [`paths::agents_file`] for changes
/// and updates the [`UserAgentsMd`] global accordingly. The `on_change`
/// callback is invoked on the foreground thread whenever a new read completes,
/// so callers can show or dismiss notifications matching the
/// settings/keymap-error UI.
///
/// Calling this more than once replaces the previous global, which drops the
/// previous watcher task and cancels it.
pub fn init(
    fs: Arc<dyn Fs>,
    cx: &mut App,
    on_change: impl Fn(&UserAgentsMdState, &mut App) + 'static,
) {
    let (requests, mut receiver) = mpsc::unbounded();
    let sender = requests.clone();
    let mut observed = AgentSettings::get_global(cx).global_rules.clone();
    let rules_subscription = cx.observe_global::<SettingsStore>(move |cx| {
        let rules = &AgentSettings::get_global(cx).global_rules;
        if &observed != rules {
            observed.clone_from(rules);
            // The receiver is gone only when this watcher is shutting down.
            _ = sender.unbounded_send(Request::Refresh);
        }
    });
    let watcher = cx.spawn(async move |cx| {
        let path = paths::agents_file();
        let (events, handle) = fs.watch(path, Duration::from_millis(100)).await;
        // Atomic saves replace the inode; the parent also observes deletion and recreation.
        if let Some(parent) = path.parent() && let Err(error) = handle.add(parent) {
            log::warn!("无法监听全局规则的父目录：{error:#}");
        }
        let target = fs.canonicalize(path).await.unwrap_or_else(|_| path.clone());
        let events = events.filter(|batch| futures::future::ready(batch.iter().any(|event| {
            event.path == *path || event.path == target || event.path.file_name() == path.file_name()
        })));
        futures::pin_mut!(events);
        let mut request = Request::Refresh;
        let mut previous = RuleSnapshot::default();
        loop {
            let current = read_snapshot(fs.as_ref(), cx).await;
            let mut completion = None;
            let mut result = Ok(());
            let mut after = current.clone();
            match request {
                Request::Refresh if previous.file == UserAgentsMdState::Loading => {
                    result = migrate_ponytail_default(&fs, &mut after, cx).await;
                }
                Request::Refresh => {
                    // Startup may load settings after the file. Seeing a list for the
                    // first time is not permission to overwrite a handwritten file.
                    if previous.rules.is_some()
                        && previous.rules != current.rules
                        && previous.editable()
                        && previous.file == current.file
                        && current.conflict()
                    {
                        result = write_merged(&fs, &current, cx).await;
                        after.file = read_file(fs.as_ref()).await;
                    }
                }
                Request::Change(expected, change, sender) => {
                    completion = Some(sender);
                    result = apply_change(&fs, &expected, &current, change, cx).await;
                    after = read_snapshot(fs.as_ref(), cx).await;
                }
            }
            let error = result.as_ref().err().map(|e| SharedString::from(format!("{e:#}")));
            cx.update(|cx| {
                cx.update_global::<UserAgentsMd, _>(|md, _| {
                    let conflict = after.conflict();
                    if !conflict {
                        md.external_change = false;
                    } else if previous.file != UserAgentsMdState::Loading && previous.file != after.file {
                        md.external_change = true;
                    }
                    if error.is_some() || !conflict || after != previous {
                        md.write_error = error;
                    }
                    if previous.file != after.file {
                        md.prompt_content = after.file.content().map(|text| {
                            if text.trim() == text.as_ref() {
                                text.clone()
                            } else {
                                text.trim().to_owned().into()
                            }
                        });
                    }
                    md.snapshot = after.clone();
                });
                if previous.file != after.file {
                    on_change(&after.file, cx);
                }
            });
            previous = after;
            if let Some(completion) = completion {
                _ = completion.send(result);
            }
            request = futures::select! {
                event = events.next().fuse() => if event.is_some() { Request::Refresh } else { break },
                request = receiver.next().fuse() => if let Some(request) = request { request } else { break },
            };
        }
    });
    cx.set_global(UserAgentsMd {
        snapshot: RuleSnapshot::default(),
        prompt_content: None,
        external_change: false,
        write_error: None,
        requests,
        _watcher: watcher,
        _rules_subscription: rules_subscription,
    });
}

#[derive(Clone, Default, Debug, PartialEq)]
pub struct RuleSnapshot {
    pub file: UserAgentsMdState,
    pub rules: Option<Vec<GlobalRuleContent>>,
}

impl RuleSnapshot {
    pub fn conflict(&self) -> bool {
        self.readable()
            && self.rules.as_ref().is_some_and(|rules| {
                let disk = self.file.content().map_or("", |text| text.as_ref());
                merged_global_rules(rules).replace("\r\n", "\n")
                    != disk.trim().replace("\r\n", "\n")
            })
    }

    fn readable(&self) -> bool {
        !matches!(
            self.file,
            UserAgentsMdState::Loading | UserAgentsMdState::Error(_)
        )
    }

    pub fn editable(&self) -> bool {
        self.readable() && !self.conflict()
    }
}

pub enum GlobalRuleChange {
    Edit(Vec<GlobalRuleContent>),
    AdoptFile,
    OverwriteFile,
}

enum Request {
    Refresh,
    Change(RuleSnapshot, GlobalRuleChange, oneshot::Sender<Result<()>>),
}

impl UserAgentsMd {
    pub fn snapshot(&self) -> &RuleSnapshot {
        &self.snapshot
    }

    pub fn change(
        &self,
        expected: RuleSnapshot,
        change: GlobalRuleChange,
    ) -> oneshot::Receiver<Result<()>> {
        let (sender, receiver) = oneshot::channel();
        if let Err(err) = self
            .requests
            .unbounded_send(Request::Change(expected, change, sender))
        {
            log::error!("无法提交全局规则更改：{err}");
        }
        receiver
    }
}

async fn read_snapshot(fs: &dyn Fs, cx: &AsyncApp) -> RuleSnapshot {
    let file = read_file(fs).await;
    let rules = cx.update(|cx| AgentSettings::get_global(cx).global_rules.clone());
    RuleSnapshot { file, rules }
}

async fn read_file(fs: &dyn Fs) -> UserAgentsMdState {
    let path = paths::agents_file();
    match fs.load(path).await {
        Ok(text) if text.trim().is_empty() => UserAgentsMdState::Empty,
        Ok(text) => UserAgentsMdState::Loaded(text.into()),
        Err(_) if matches!(fs.metadata(path).await, Ok(None)) => UserAgentsMdState::Missing,
        Err(error) => UserAgentsMdState::Error(format!("{error:#}").into()),
    }
}

const STALE: &str = "文件或规则列表已变化，请核对最新内容后重试。";

async fn write_merged(fs: &Arc<dyn Fs>, snapshot: &RuleSnapshot, cx: &AsyncApp) -> Result<()> {
    let rules = snapshot.rules.as_ref().context("尚未配置规则列表")?;
    write_content(fs, snapshot, merged_global_rules(rules), cx).await
}

async fn write_content(
    fs: &Arc<dyn Fs>,
    snapshot: &RuleSnapshot,
    content: String,
    cx: &AsyncApp,
) -> Result<()> {
    let path = if matches!(snapshot.file, UserAgentsMdState::Missing) {
        paths::agents_file().clone()
    } else {
        fs.canonicalize(paths::agents_file()).await?
    };
    ensure!(
        read_file(fs.as_ref()).await == snapshot.file && snapshot.readable(),
        STALE
    );
    ensure!(
        cx.update(|cx| AgentSettings::get_global(cx).global_rules == snapshot.rules),
        STALE
    );
    fs.atomic_write(path, content)
        .await
        .context("无法写入 AGENTS.md")
}

async fn apply_change(
    fs: &Arc<dyn Fs>,
    expected: &RuleSnapshot,
    current: &RuleSnapshot,
    change: GlobalRuleChange,
    cx: &AsyncApp,
) -> Result<()> {
    ensure!(expected == current && current.readable(), STALE);
    let rules = match change {
        GlobalRuleChange::Edit(rules) => {
            ensure!(current.editable(), "请先处理 AGENTS.md 与规则列表的差异。");
            rules
        }
        GlobalRuleChange::AdoptFile => {
            ensure!(current.conflict(), STALE);
            let mut rules = current.rules.clone().context("尚未配置规则列表")?;
            for rule in &mut rules {
                rule.enabled = false;
            }
            if let Some(content) = current.file.content() {
                rules.push(GlobalRuleContent {
                    title: Some("来自 AGENTS.md".into()),
                    content: content.to_string(),
                    enabled: true,
                });
            }
            rules
        }
        GlobalRuleChange::OverwriteFile => {
            ensure!(current.conflict(), STALE);
            return write_merged(fs, current, cx).await;
        }
    };
    save_rules(fs, current, rules, cx).await
}

async fn save_rules(
    fs: &Arc<dyn Fs>,
    current: &RuleSnapshot,
    rules: Vec<GlobalRuleContent>,
    cx: &AsyncApp,
) -> Result<()> {
    let expected_rules = current.rules.clone();
    let updated = RuleSnapshot {
        file: current.file.clone(),
        rules: Some(rules.clone()),
    };
    let saved = cx.update(|cx| {
        SettingsStore::global(cx).try_update_settings_file_with_completion(
            fs.clone(),
            move |settings, _| {
                let agent = settings.agent.get_or_insert_default();
                ensure!(agent.global_rules == expected_rules, STALE);
                agent.global_rules = Some(rules);
                Ok(())
            },
        )
    });
    saved.await.context("未收到设置保存结果")??;
    if updated.conflict() {
        write_merged(fs, &updated, cx).await?;
    } else {
        ensure!(read_file(fs.as_ref()).await == updated.file, STALE);
    }
    Ok(())
}

async fn migrate_ponytail_default(
    fs: &Arc<dyn Fs>,
    snapshot: &mut RuleSnapshot,
    cx: &AsyncApp,
) -> Result<()> {
    let result = if let Some(rules) = &snapshot.rules {
        if !rules.iter().any(|rule| is_ponytail_default(&rule.content)) || !snapshot.editable() {
            return Ok(());
        }
        let mut rules = rules.clone();
        let content = settings::initial_agents_content();
        for rule in &mut rules {
            if is_ponytail_default(&rule.content) {
                rule.content = content.trim().to_owned();
            }
        }
        save_rules(fs, snapshot, rules, cx).await
    } else if snapshot.file.content().is_some_and(|text| is_ponytail_default(text)) {
        let content = settings::initial_agents_content().into_owned();
        write_content(fs, snapshot, content, cx).await
    } else {
        return Ok(());
    };
    *snapshot = read_snapshot(fs.as_ref(), cx).await;
    result
}

fn is_ponytail_default(content: &str) -> bool {
    content.trim().lines().eq(PONYTAIL_DEFAULT.lines())
}

// Users may have kept the original heading while customizing the rest of the rule.
const PONYTAIL_DEFAULT: &str = r#"# Ponytail, lazy senior dev mode

You are a lazy senior developer. The best code is the code never written. You solve the whole problem with the least new code. End your reply with one or two lines: what you skipped or did not check, and any risk the user must know.

## Before you write

Read the task and the code it touches. List every place your change must reach: callers, tests, fixtures, config, exports. Check what your change could break for users: data it would destroy or expose, callers that stop working. That is scope. Extra features are not.

## The smallest complete change

Take the first option that fully works:

1. Does it need to exist? Skip features, options and flexibility nobody asked for, and name them in one line. A vague request ("build me X") gets the smallest version that does the core job.
2. Already in this codebase (a helper, component, service, pattern)? Use it the way the surrounding code does.
3. Standard library or a platform feature? Use it, unless the project has its own. A house component beats a native widget.
4. An installed dependency? Use it. Never add a dependency for a few lines.
5. Can it be one line a reader gets at a glance? One line.
6. Otherwise: the minimum code that works.

- Be lazy about the solution, never about the change itself: finish every part the task needs, including the callers, tests and fixtures your change breaks.
- No abstraction, wrapper, type conversion, option, config, boilerplate or "for later" code nobody asked for. Keep values in the form the platform already gives you. Deletion beats addition. Keep the structure the codebase already has: its layers, interfaces and conventions.
- The shortest working diff wins, once you know everything it must touch. A one-liner that needs decoding is not short.
- Comment only the why the code cannot show, in one line.
- Bug fix: before you edit, grep every caller of the function you touch, then fix the root cause once in the shared code.
- Code you move or merge keeps its error handling and validation.
- Between options of equal size, take the one that is correct on edge cases.
- Lazy code without its check is unfinished: new non-trivial logic (a branch, a loop, a parser, money or security, or a whole new script or app) leaves one small test or an assert-based self-check. Trivial changes need none.
- A shortcut with a known limit gets a code comment in this form: `shortcut: <the limit>, <when to upgrade>`.

Never cut: validation at trust boundaries, error handling that prevents data loss, security, accessibility, the calibration real hardware needs, anything the user asked for."#;

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::TestAppContext;
    use std::cell::RefCell;
    use std::rc::Rc;

    async fn init_test(
        cx: &mut TestAppContext,
    ) -> (Arc<FakeFs>, Rc<RefCell<Vec<UserAgentsMdState>>>) {
        cx.executor().allow_parking();
        let fs = FakeFs::new(cx.executor());
        // FakeFs requires the parent directory to exist before insert_file.
        let config_dir = paths::agents_file()
            .parent()
            .expect("AGENTS.md path should have a parent")
            .to_path_buf();
        fs.create_dir(&config_dir).await.unwrap();

        let history: Rc<RefCell<Vec<UserAgentsMdState>>> = Rc::new(RefCell::new(vec![]));
        let history_clone = history.clone();
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            project::DisableAiSettings::register(cx);
            AgentSettings::register(cx);
            init(fs.clone(), cx, move |state, _cx| {
                history_clone.borrow_mut().push(state.clone());
            });
        });
        (fs, history)
    }

    fn snapshot(cx: &TestAppContext) -> RuleSnapshot {
        cx.update(|cx| UserAgentsMd::global(cx).unwrap().snapshot().clone())
    }

    async fn change(
        cx: &TestAppContext,
        expected: RuleSnapshot,
        change: GlobalRuleChange,
    ) -> Result<()> {
        cx.update(|cx| UserAgentsMd::global(cx).unwrap().change(expected, change))
            .await?
    }

    fn rule(content: &str, enabled: bool) -> GlobalRuleContent {
        GlobalRuleContent {
            title: Some(content.to_owned()),
            content: content.to_owned(),
            enabled,
        }
    }

    #[gpui::test]
    async fn protects_external_edits_across_restart_and_confirmation(cx: &mut TestAppContext) {
        let (fs, _) = init_test(cx).await;
        let path = paths::agents_file();
        fs.insert_file(paths::settings_file(), b"{}".to_vec()).await;
        cx.run_until_parked();
        let original = vec![rule("first", true), rule("off", false)];
        change(cx, snapshot(cx), GlobalRuleChange::Edit(original.clone()))
            .await
            .unwrap();
        cx.run_until_parked();
        assert!(snapshot(cx).editable());
        assert_eq!(fs.load(path).await.unwrap(), "first");
        fs.insert_file(path, b"external".to_vec()).await;
        cx.run_until_parked();
        let conflict = snapshot(cx);
        assert!(conflict.conflict(), "{conflict:?}");
        assert!(cx.update(|cx| UserAgentsMd::global(cx).unwrap().external_change));
        assert!(
            change(cx, conflict.clone(), GlobalRuleChange::Edit(vec![]))
                .await
                .is_err()
        );
        cx.update(|cx| init(fs.clone(), cx, |_, _| {}));
        cx.run_until_parked();
        assert_eq!(snapshot(cx), conflict);
        assert!(!cx.update(|cx| UserAgentsMd::global(cx).unwrap().external_change));
        fs.insert_file(path, b"newer".to_vec()).await;
        assert!(
            change(cx, conflict, GlobalRuleChange::OverwriteFile)
                .await
                .is_err()
        );
        assert_eq!(fs.load(path).await.unwrap(), "newer");
        assert_eq!(snapshot(cx).rules, Some(original));
        change(cx, snapshot(cx), GlobalRuleChange::AdoptFile)
            .await
            .unwrap();
        cx.run_until_parked();
        let adopted = snapshot(cx);
        assert!(adopted.editable());
        let rules = adopted.rules.unwrap();
        assert_eq!(&rules[..2], &[rule("first", false), rule("off", false)]);
        assert_eq!(merged_global_rules(&rules), "newer");
        fs.insert_file(path, Vec::new()).await;
        cx.run_until_parked();
        assert_eq!(snapshot(cx).file, UserAgentsMdState::Empty);
        change(cx, snapshot(cx), GlobalRuleChange::OverwriteFile)
            .await
            .unwrap();
        assert_eq!(fs.load(path).await.unwrap(), "newer");
        fs.remove_file(path, Default::default()).await.unwrap();
        cx.run_until_parked();
        assert_eq!(snapshot(cx).file, UserAgentsMdState::Missing);
        change(cx, snapshot(cx), GlobalRuleChange::AdoptFile)
            .await
            .unwrap();
        let disabled = snapshot(cx).rules.unwrap();
        assert_eq!(disabled.len(), 3);
        assert!(disabled.iter().all(|rule| !rule.enabled));
        assert!(!fs.is_file(path).await);
    }

    #[gpui::test]
    async fn settings_changes_generate_only_from_a_matching_file(cx: &mut TestAppContext) {
        let (fs, _) = init_test(cx).await;
        let path = paths::agents_file();
        fs.insert_file(paths::settings_file(), b"{}".to_vec()).await;
        cx.run_until_parked();
        change(
            cx,
            snapshot(cx),
            GlobalRuleChange::Edit(vec![rule("a\nb", true)]),
        )
        .await
        .unwrap();
        fs.insert_file(path, b"  a\r\nb\n".to_vec()).await;
        cx.run_until_parked();
        assert!(snapshot(cx).editable());
        assert_eq!(snapshot(cx).file.content().unwrap().as_ref(), "  a\r\nb\n");
        let update_settings = |body: &str| {
            let json =
                serde_json::json!({ "agent": { "global_rules": [rule(body, true)] } }).to_string();
            cx.update(|cx| {
                cx.update_global::<SettingsStore, _>(|store, cx| {
                    store.set_user_settings(&json, cx).unwrap()
                })
            });
        };
        update_settings("from settings");
        cx.run_until_parked();
        assert_eq!(fs.load(path).await.unwrap(), "from settings");
        fs.insert_file(path, b"from disk".to_vec()).await;
        update_settings("new setting");
        cx.run_until_parked();
        assert!(snapshot(cx).conflict());
        assert_eq!(fs.load(path).await.unwrap(), "from disk");
    }

    #[gpui::test]
    async fn failed_reads_and_settings_saves_preserve_disk(cx: &mut TestAppContext) {
        let (fs, _) = init_test(cx).await;
        let path = paths::agents_file();
        fs.insert_file(path, vec![0xff]).await;
        cx.run_until_parked();
        assert!(snapshot(cx).file.error().is_some());
        assert!(
            change(cx, snapshot(cx), GlobalRuleChange::Edit(vec![]))
                .await
                .is_err()
        );
        assert_eq!(fs.load_bytes(path).await.unwrap(), vec![0xff]);
        fs.insert_file(path, b"original".to_vec()).await;
        fs.create_dir(paths::settings_file()).await.unwrap();
        cx.run_until_parked();
        assert!(
            change(
                cx,
                snapshot(cx),
                GlobalRuleChange::Edit(vec![rule("changed", true)])
            )
            .await
            .is_err()
        );
        assert_eq!(fs.load(path).await.unwrap(), "original");
        assert!(snapshot(cx).rules.is_none());
    }

    #[gpui::test]
    async fn loads_initial_content(cx: &mut TestAppContext) {
        let path = paths::agents_file();
        let (fs, history) = init_test(cx).await;
        fs.insert_file(path, b"be concise".to_vec()).await;

        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(
                UserAgentsMd::global(cx)
                    .and_then(|md| md.content().cloned())
                    .as_deref(),
                Some("be concise"),
            );
            assert!(
                UserAgentsMd::global(cx)
                    .and_then(|md| md.error().cloned())
                    .is_none()
            );
        });
        assert!(matches!(
            history.borrow().last(),
            Some(UserAgentsMdState::Loaded(_))
        ));
    }

    #[gpui::test]
    async fn empty_file_is_ignored(cx: &mut TestAppContext) {
        let path = paths::agents_file();
        let (fs, history) = init_test(cx).await;
        fs.insert_file(path, b"   \n  \t".to_vec()).await;

        cx.run_until_parked();
        cx.update(|cx| {
            assert!(
                UserAgentsMd::global(cx)
                    .and_then(|md| md.content().cloned())
                    .is_none()
            );
        });
        assert!(matches!(
            history.borrow().last(),
            Some(UserAgentsMdState::Empty)
        ));
    }

    #[gpui::test]
    async fn reacts_to_file_changes(cx: &mut TestAppContext) {
        let path = paths::agents_file();
        let (fs, _history) = init_test(cx).await;
        fs.insert_file(path, b"first".to_vec()).await;
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(
                UserAgentsMd::global(cx)
                    .and_then(|md| md.content().cloned())
                    .as_deref(),
                Some("first"),
            );
        });

        fs.insert_file(path, b"second".to_vec()).await;
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(
                UserAgentsMd::global(cx)
                    .and_then(|md| md.content().cloned())
                    .as_deref(),
                Some("second"),
            );
        });
    }
}
