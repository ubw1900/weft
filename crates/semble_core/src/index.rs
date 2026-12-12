//! In-memory keyword and definition statistics of matched chunks.

mod bm25;
mod lexical;

use crate::Chunk;

#[cfg(test)]
pub(crate) use bm25::lexical_document;
pub(crate) use bm25::{Bm25Index, chunk_document};
pub use lexical::{Spelled, SymbolIndex, extract_definitions, tokenize};
pub(crate) use lexical::{
    joined_compounds, last_segment, normalize_word, split_identifier, visit_tokens,
};

/// The chunks of one file and what their statistics are built from.
pub struct IndexedFile {
    pub path: String,
    pub chunks: Vec<Chunk>,
    pub definitions: Vec<IndexedDefinition>,
    pub lexical_documents: Vec<IndexedLexicalDocument>,
}

pub struct IndexedLexicalDocument {
    pub length: u32,
    pub terms: Vec<IndexedTermFrequency>,
}

pub struct IndexedTermFrequency {
    pub term: String,
    pub frequency: u32,
}

pub struct IndexedDefinition {
    pub symbol: String,
    pub chunk: usize,
}
