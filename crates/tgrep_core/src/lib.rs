#![deny(unnameable_test_items)]
// Upstream code paths kept for the unported shared daemon are unreachable here.
#![allow(dead_code)]

//! Zed port of microsoft/tgrep's `tgrep-core` (MIT, see `LICENSE-MIT`).
//!
//! The shared repository daemon (`managed`, `shared`, `worktrees`,
//! `generations`) is not ported; `managed` keeps only the stubs the ordinary
//! index code refers to.

pub mod builder;
pub mod encoding;
pub mod error;
pub(crate) mod external;
pub mod filetypes;
pub mod git_index;
pub mod gitignore;
pub mod hybrid;
pub mod live;
pub mod managed;
pub mod meta;
pub(crate) mod ondisk;
mod output;
pub mod path_index;
pub mod query;
pub mod reader;
pub mod rooted;
pub mod trigram;
pub mod visibility;
pub mod walker;

pub use error::{Error, Result};
pub use ondisk::PostingEntry;
