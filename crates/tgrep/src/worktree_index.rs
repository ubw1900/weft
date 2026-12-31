use std::collections::HashSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context as _, Result};
use fs2::FileExt as _;
use tgrep_core::builder::{self, BuildOptions};
use tgrep_core::hybrid::HybridIndex;
use tgrep_core::live::LiveIndex;
use tgrep_core::meta::{self, IndexMeta};
pub use tgrep_core::walker::PathExclusions;
use tgrep_core::walker::{self, MetaWalkOptions, PathFilter};

use crate::search::{Backend, PreparedSearch, SearchOutput, SearchRequest};

/// Writers of one index directory hold this lock, as `tgrep index` and
/// `tgrep serve` do.
const LOCK_FILE_NAME: &str = "serve.lock";

/// Reopening an index with more stale files than this rebuilds it instead of
/// replaying every change into the live overlay. Matches the default
/// `tgrep serve --auto-save-mutations` threshold.
const MAX_RECONCILED_CHANGES: usize = 5000;

enum State {
    /// The index is being opened or built; changes are replayed afterwards.
    Loading {
        pending: Vec<String>,
    },
    Ready(HybridIndex),
    /// Another process, such as a second instance of the app, holds the
    /// index lock. Searches scan the filesystem.
    Locked,
    /// The index cannot be used, e.g. it failed to build. Searches scan the
    /// filesystem.
    Unavailable,
}

/// The trigram index of one local folder.
///
/// Built or reopened by [`WorktreeIndex::load`], kept current by
/// [`WorktreeIndex::apply_changes`], and stored under its own directory below
/// the index root passed to [`WorktreeIndex::new`]. Until it is ready,
/// searches scan the filesystem.
pub struct WorktreeIndex {
    root: PathBuf,
    index_dir: PathBuf,
    exclusions: Arc<dyn PathExclusions>,
    state: RwLock<State>,
    lock: Mutex<Option<File>>,
}

impl WorktreeIndex {
    /// An index of `root` stored in a directory below `index_root` that is
    /// derived from the root path. Call [`Self::load`] to build or open it.
    pub fn new(root: PathBuf, index_root: &Path, exclusions: Arc<dyn PathExclusions>) -> Self {
        let key = blake3::hash(root.to_string_lossy().as_bytes()).to_hex();
        let index_dir = index_root.join(&key.as_str()[..16]);
        Self {
            root,
            index_dir,
            exclusions,
            state: RwLock::new(State::Loading {
                pending: Vec::new(),
            }),
            lock: Mutex::new(None),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn path_filter(&self) -> PathFilter {
        PathFilter {
            root: self.root.clone(),
            exclusions: self.exclusions.clone(),
        }
    }

    pub fn is_ready(&self) -> bool {
        matches!(*self.state.read().unwrap(), State::Ready(_))
    }

    pub fn is_locked(&self) -> bool {
        matches!(*self.state.read().unwrap(), State::Locked)
    }

    /// Open the existing index or build a new one. Blocks; call it on a
    /// background thread.
    pub fn load(&self) {
        let loaded = self.open_or_build();
        // Replay under the same lock that publishes the index, so no change
        // can arrive between the two.
        let mut state = self.state.write().unwrap();
        let pending = match &mut *state {
            State::Loading { pending } => std::mem::take(pending),
            _ => Vec::new(),
        };
        *state = match loaded {
            Ok(Some(mut index)) => {
                for path in pending {
                    update_path(&mut index.live, &self.root, &path);
                }
                State::Ready(index)
            }
            Ok(None) => {
                log::info!(
                    "tgrep: index for {} is in use by another process",
                    self.root.display()
                );
                State::Locked
            }
            Err(error) => {
                log::warn!(
                    "tgrep: index for {} is unavailable: {error:#}",
                    self.root.display()
                );
                State::Unavailable
            }
        };
    }

    /// Bring changed paths up to date. `paths` are `/`-separated and relative
    /// to the root; each one is re-read, or removed when it no longer exists.
    /// Blocks while reading files; call it on a background thread.
    pub fn apply_changes(&self, mut paths: Vec<String>) {
        paths.retain(|path| !self.exclusions.is_excluded(path));
        match &mut *self.state.write().unwrap() {
            State::Loading { pending } => pending.extend(paths),
            State::Ready(index) => {
                for path in paths {
                    update_path(&mut index.live, &self.root, &path);
                }
            }
            State::Locked | State::Unavailable => {}
        }
    }

    /// Isolated providers supply a confined inventory; never discover ignore files
    /// above their roots or build a persistent index over projected content.
    pub fn search_inventory(
        &self,
        request: &SearchRequest,
        mut paths: Vec<String>,
        cancel: &AtomicBool,
    ) -> Result<SearchOutput> {
        let search = PreparedSearch::new(request)?;
        paths.retain(|path| search.admits(path, &|name| self.exclusions.is_excluded(name)));
        search.search(&self.root, &paths, Backend::Scan, cancel)
    }

    /// Search this folder, using the index when it is ready and scanning the
    /// filesystem otherwise. `exclude` rejects root-relative paths the caller
    /// must not reveal. Blocks; call it on a background thread.
    pub fn search(
        &self,
        request: &SearchRequest,
        exclude: &(dyn Fn(&str) -> bool + Sync),
        cancel: &AtomicBool,
    ) -> Result<SearchOutput> {
        let search = PreparedSearch::new(request)?;
        let indexed = match &*self.state.read().unwrap() {
            State::Ready(index) if !matches!(request.scope, crate::SearchScope::File(_)) => {
                Some(search.index_candidates(index, &|path| {
                    self.exclusions.is_excluded(path) || exclude(path)
                })?)
            }
            _ => None,
        };
        match indexed {
            Some(candidates) => search.search(&self.root, &candidates, Backend::Index, cancel),
            None => {
                let candidates = search.scan_candidates(
                    &self.root,
                    std::slice::from_ref(&self.index_dir),
                    self.path_filter(),
                    exclude,
                );
                search.search(&self.root, &candidates, Backend::Scan, cancel)
            }
        }
    }

    /// `None` when another process holds the index lock.
    fn open_or_build(&self) -> Result<Option<HybridIndex>> {
        std::fs::create_dir_all(&self.index_dir)
            .with_context(|| format!("creating {}", self.index_dir.display()))?;
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.index_dir.join(LOCK_FILE_NAME))?;
        if let Err(error) = lock.try_lock_exclusive() {
            if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() {
                return Ok(None);
            }
            return Err(error).context("locking the index");
        }
        *self.lock.lock().unwrap() = Some(lock);

        if let Some(index) = self.reopen() {
            return Ok(Some(index));
        }
        self.rebuild().map(Some)
    }

    /// Reopen a complete index and replay what changed since it was written.
    fn reopen(&self) -> Option<HybridIndex> {
        let index_meta = IndexMeta::load(&self.index_dir).ok()?;
        if !index_meta.complete
            || !index_meta.hidden_complete
            || index_meta.version != meta::INDEX_FORMAT_VERSION
        {
            return None;
        }
        let mut index = HybridIndex::open(&self.index_dir, &self.root).ok()?;
        let evidence = meta::read_file_evidence(&self.index_dir).ok()?;
        let walk = walker::walk_file_metadata(
            &self.root,
            &MetaWalkOptions {
                exclude_dirs: builder::index_exclude_dirs(&[], false),
                exclude_paths: vec![self.index_dir.clone()],
                path_filter: Some(self.path_filter()),
                ..MetaWalkOptions::default()
            },
        );

        let mut seen = HashSet::with_capacity(walk.files.len());
        let mut changed = Vec::new();
        for file in &walk.files {
            seen.insert(file.relative_path.as_str());
            let unchanged = evidence.stamp(&file.relative_path).is_some_and(|stamp| {
                stamp.mtime == file.mtime
                    && stamp.size == file.size
                    && file.version.is_some()
                    && evidence.versions.get(&file.relative_path) == file.version.as_ref()
            });
            if !unchanged {
                changed.push(file.relative_path.clone());
            }
        }
        let deleted = evidence
            .stamps
            .keys()
            .filter(|path| !seen.contains(path.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        // Reclaim postings for newly excluded paths rather than just hiding them in memory.
        if changed.len() + deleted.len() > MAX_RECONCILED_CHANGES
            || deleted.iter().any(|path| self.exclusions.is_excluded(path))
        {
            return None;
        }
        for path in &changed {
            update_path(&mut index.live, &self.root, path);
        }
        for path in &deleted {
            index.live.delete_file(path);
        }
        Some(index)
    }

    fn rebuild(&self) -> Result<HybridIndex> {
        // The directory only caches this index, so anything left behind by an
        // interrupted or incompatible build is discarded.
        for entry in std::fs::read_dir(&self.index_dir)? {
            let entry = entry?;
            if entry.file_name() == LOCK_FILE_NAME {
                continue;
            }
            if entry.file_type()?.is_dir() {
                std::fs::remove_dir_all(entry.path())?;
            } else {
                std::fs::remove_file(entry.path())?;
            }
        }
        crate::thread_pool().install(|| {
            builder::build_index_with_options(
                &self.root,
                Some(&self.index_dir),
                &BuildOptions {
                    exclude_paths: vec![self.index_dir.clone()],
                    path_exclusions: Some(self.exclusions.clone()),
                    ..BuildOptions::default()
                },
            )
        })?;
        Ok(HybridIndex::open(&self.index_dir, &self.root)?)
    }
}

/// Re-read one path into the overlay, applying the index build's admission
/// rules: binary extensions and oversized files are left out.
fn update_path(live: &mut LiveIndex, root: &Path, rel_path: &str) {
    let abs_path = root.join(rel_path);
    match std::fs::metadata(&abs_path) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(metadata)
            if metadata.is_file()
                && metadata.len() <= crate::MAX_FILE_SIZE
                && !walker::is_binary_extension(&abs_path) =>
        {
            live.update_from_disk(root, rel_path);
        }
        _ => live.delete_file(rel_path),
    }
}
