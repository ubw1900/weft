//! Relevance ranking of files that already matched a text search.

pub mod chunk;
pub mod embedding;
pub mod error;
pub mod index;
pub mod language;
pub mod search;
pub mod types;

pub use embedding::StaticEmbedder;
pub use error::{Error, Result};
pub use types::Chunk;
