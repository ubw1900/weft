//! In-process code search built on a port of microsoft/tgrep.
//!
//! `matching` and `glob_filter` are ported verbatim from `tgrep-cli` (MIT, see
//! `LICENSE-MIT`). `search` and `worktree_index` replace the CLI's search
//! dispatch and `tgrep serve` lifecycle for use inside Zed: no subprocess, no
//! TCP server, and file changes come from the caller instead of a watcher.

pub mod glob_filter;
pub mod matching;
mod search;
mod worktree_index;

pub use search::*;
pub use worktree_index::*;

use std::sync::OnceLock;

/// Worker pool shared by index builds and searches. Like `tgrep serve`'s
/// default `--max-cpu 50`, it uses half of the logical cores so indexing a
/// large tree does not starve the editor.
pub(crate) fn thread_pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get());
        rayon::ThreadPoolBuilder::new()
            .num_threads((cores / 2).max(1))
            .thread_name(|index| format!("tgrep-{index}"))
            .build()
            .expect("failed to create the tgrep thread pool")
    })
}
