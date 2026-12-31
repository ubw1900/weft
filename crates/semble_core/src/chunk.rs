//! Code-aware Tree-sitter chunking with a deterministic line-based fallback.

mod boundary;
mod line_fallback;
mod tree_sitter;

pub use boundary::ChunkBoundary;
pub use line_fallback::line_boundaries;
pub use tree_sitter::chunk_source;
pub(crate) use tree_sitter::{
    MatchRole, ReadIntent, ReadScopes, call_context, chunk_source_with_tree, match_role,
    read_scopes, test_scope,
};
