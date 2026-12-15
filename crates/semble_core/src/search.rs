//! Reciprocal Rank Fusion, query-type boosts, and path priors for text search matches.

mod boost;
mod rank;
mod rerank;
mod rrf;

pub use rank::{MatchSource, MatchedFile, RankedChunk, RankedChunks, ReadRange, rank_chunks};
