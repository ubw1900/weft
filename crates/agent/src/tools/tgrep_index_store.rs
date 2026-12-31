use collections::{HashMap, HashSet};
use gpui::{App, AppContext as _, Context, Entity, EntityId, Global, Subscription};
use project::{PathChange, Project, UpdatedEntriesSet, Worktree, WorktreeId, WorktreeSettings};
use std::{path::PathBuf, sync::Arc};
use tgrep::{PathExclusions, WorktreeIndex};
use util::{paths::PathMatcher, rel_path::RelPath};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct GrepExclusions(Vec<PathMatcher>);

impl GrepExclusions {
    pub(crate) fn new(global: &WorktreeSettings, local: &WorktreeSettings) -> Self {
        let mut matchers = vec![
            global.file_scan_exclusions.clone(),
            global.private_files.clone(),
        ];
        if local.file_scan_exclusions != global.file_scan_exclusions {
            matchers.push(local.file_scan_exclusions.clone());
        }
        if local.private_files != global.private_files {
            matchers.push(local.private_files.clone());
        }
        Self(matchers)
    }
}

impl PathExclusions for GrepExclusions {
    fn is_excluded(&self, relative_path: &str) -> bool {
        RelPath::from_unix_str(relative_path).map_or(true, |path| {
            path.ancestors()
                .any(|ancestor| self.0.iter().any(|matcher| matcher.is_match(ancestor)))
        })
    }
}

struct GlobalTgrepIndexStore(Entity<TgrepIndexStore>);

impl Global for GlobalTgrepIndexStore {}

/// The tgrep indexes used by the `grep` tool, one per local worktree root and
/// shared by every project and thread that searches it.
///
/// An index is created and loaded in the background the first time a root is
/// searched. Afterwards it follows the worktree's file events, which replace
/// the file watcher of `tgrep serve`.
pub struct TgrepIndexStore {
    indexes: HashMap<PathBuf, SharedIndex>,
    projects: HashMap<EntityId, [Subscription; 2]>,
}

struct SharedIndex {
    index: Arc<WorktreeIndex>,
    exclusions: Arc<GrepExclusions>,
    owners: HashSet<(EntityId, WorktreeId)>,
}

impl TgrepIndexStore {
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(store) = cx.try_global::<GlobalTgrepIndexStore>() {
            return store.0.clone();
        }
        let store = cx.new(|_| Self {
            indexes: HashMap::default(),
            projects: HashMap::default(),
        });
        cx.set_global(GlobalTgrepIndexStore(store.clone()));
        store
    }

    pub(crate) fn index_for_worktree(
        &mut self,
        project: &Entity<Project>,
        worktree: &Entity<Worktree>,
        exclusions: Arc<GrepExclusions>,
        cx: &mut Context<Self>,
    ) -> Arc<WorktreeIndex> {
        self.observe_project(project, cx);
        let worktree = worktree.read(cx);
        let root = worktree.abs_path().to_path_buf();
        // The process that held the lock may have exited since, so load again.
        let mut owners = HashSet::default();
        if self
            .indexes
            .get(&root)
            .is_some_and(|entry| entry.exclusions != exclusions || entry.index.is_locked())
            && let Some(previous) = self.indexes.remove(&root)
        {
            owners = previous.owners;
        }
        let shared = self.indexes.entry(root.clone()).or_insert_with(|| {
            let index = Arc::new(WorktreeIndex::new(
                root,
                paths::search_index_dir(),
                exclusions.clone(),
            ));
            // Building a large index can take a while, so it gets its own
            // thread instead of holding a background executor thread.
            let loading = index.clone();
            if let Err(error) = std::thread::Builder::new()
                .name("tgrep-index".to_string())
                .spawn(move || loading.load())
            {
                log::error!("failed to start loading the tgrep index: {error}");
            }
            SharedIndex {
                index,
                exclusions,
                owners,
            }
        });
        shared.owners.insert((project.entity_id(), worktree.id()));
        shared.index.clone()
    }

    fn observe_project(&mut self, project: &Entity<Project>, cx: &mut Context<Self>) {
        let project_id = project.entity_id();
        if self.projects.contains_key(&project_id) {
            return;
        }
        let events = cx.subscribe(project, move |this, project, event, cx| match event {
            project::Event::WorktreeUpdatedEntries(worktree_id, changes) => {
                this.worktree_changed(&project, *worktree_id, changes, cx);
            }
            project::Event::WorktreeRemoved(id) => {
                this.indexes.retain(|_, entry| {
                    entry.owners.remove(&(project_id, *id));
                    !entry.owners.is_empty()
                });
            }
            _ => {}
        });
        let release = cx.observe_release(project, move |this, _, _| {
            this.projects.remove(&project_id);
            this.indexes.retain(|_, entry| {
                entry.owners.retain(|(owner, _)| *owner != project_id);
                !entry.owners.is_empty()
            });
        });
        self.projects.insert(project_id, [events, release]);
    }

    fn worktree_changed(
        &mut self,
        project: &Entity<Project>,
        worktree_id: WorktreeId,
        changes: &UpdatedEntriesSet,
        cx: &mut Context<Self>,
    ) {
        let Some(worktree) = project.read(cx).worktree_for_id(worktree_id, cx) else {
            return;
        };
        let worktree = worktree.read(cx);
        let Some(shared) = self.indexes.get(worktree.abs_path().as_ref()) else {
            return;
        };
        let paths = changes
            .iter()
            .filter_map(|(path, entry_id, change)| {
                // `Loaded` reports the initial scan, not a change.
                if *change == PathChange::Loaded
                    || path.as_unix_str().split('/').any(|part| part == ".git")
                {
                    return None;
                }
                if *change != PathChange::Removed {
                    let entry = worktree.entry_for_id(*entry_id)?;
                    if entry.is_dir() || entry.is_ignored || entry.is_external {
                        return None;
                    }
                }
                Some(path.as_unix_str().to_string())
            })
            .collect::<Vec<_>>();
        if paths.is_empty() {
            return;
        }
        let index = shared.index.clone();
        cx.background_spawn(async move { index.apply_changes(paths) })
            .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use project::FakeFs;
    use util::path;

    #[gpui::test]
    async fn shared_index_lives_until_last_owner_leaves(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), serde_json::json!({"lib.rs": ""}))
            .await;
        let first = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
        let second = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let store = cx.update(TgrepIndexStore::global);
        let (id, index) = store.update(cx, |store, cx| {
            let worktree = first
                .read(cx)
                .visible_worktrees(cx)
                .next()
                .expect("worktree");
            let root = worktree.read(cx).abs_path().to_path_buf();
            let exclusions = Arc::new(GrepExclusions(Vec::new()));
            let index = Arc::new(WorktreeIndex::new(root.clone(), &root, exclusions.clone()));
            let weak = Arc::downgrade(&index);
            store.indexes.insert(
                root,
                SharedIndex {
                    index,
                    exclusions: exclusions.clone(),
                    owners: HashSet::default(),
                },
            );
            for project in [&first, &second] {
                let worktree = project
                    .read(cx)
                    .visible_worktrees(cx)
                    .next()
                    .expect("worktree");
                let index = store.index_for_worktree(project, &worktree, exclusions.clone(), cx);
                assert!(weak.ptr_eq(&Arc::downgrade(&index)));
            }
            (worktree.read(cx).id(), weak)
        });
        first.update(cx, |project, cx| project.remove_worktree(id, cx));
        cx.run_until_parked();
        assert!(index.upgrade().is_some());
        store.read_with(cx, |store, _| {
            let shared = store.indexes.values().next().expect("shared index");
            assert_eq!(shared.owners.len(), 1);
        });
        cx.update(|_| drop(second));
        cx.run_until_parked();
        assert!(index.upgrade().is_none());
    }
}
