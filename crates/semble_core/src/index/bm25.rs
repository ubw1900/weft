//! BM25 document data and a compact inverted index.

use std::{
    collections::{BTreeMap, HashMap},
    path::{Component, Path},
};

use super::{IndexedFile, IndexedLexicalDocument, IndexedTermFrequency};
use crate::{Chunk, index::tokenize};

const K1: f32 = 1.5;
const B: f32 = 0.75;

struct Posting {
    document: usize,
    frequency: u32,
}

pub struct Bm25Index {
    document_lengths: Vec<u32>,
    average_document_length: f32,
    postings: HashMap<String, Vec<Posting>>,
}

impl Bm25Index {
    pub fn from_files(files: &mut [IndexedFile]) -> Self {
        let document_count = files
            .iter()
            .map(|file| file.lexical_documents.len())
            .sum::<usize>();
        let mut document_lengths = Vec::with_capacity(document_count);
        let mut postings = HashMap::<String, Vec<Posting>>::new();
        for file in files {
            for document in std::mem::take(&mut file.lexical_documents) {
                let position = document_lengths.len();
                document_lengths.push(document.length);
                for term in document.terms {
                    let posting = Posting {
                        document: position,
                        frequency: term.frequency,
                    };
                    postings.entry(term.term).or_default().push(posting);
                }
            }
        }
        let total_length = document_lengths
            .iter()
            .map(|length| u64::from(*length))
            .sum::<u64>();
        let average_document_length = if document_lengths.is_empty() {
            0.0
        } else {
            total_length as f32 / document_lengths.len() as f32
        };
        Self {
            document_lengths,
            average_document_length,
            postings,
        }
    }

    pub(crate) fn in_every_chunk(&self, term: &str) -> bool {
        self.postings
            .get(term)
            .is_some_and(|postings| postings.len() == self.document_lengths.len())
    }

    pub(crate) fn inverse_document_frequency(documents: usize, frequency: usize) -> f32 {
        let frequency = frequency as f32;
        (1.0 + (documents as f32 - frequency + 0.5) / (frequency + 0.5)).ln()
    }

    // Each candidate has the same number of fields, so no length adjustment is needed.
    pub(crate) fn field_frequency(fields: usize) -> f32 {
        let frequency = fields as f32;
        frequency / (K1 + frequency)
    }

    /// Document indices and their positive BM25 scores, best first.
    pub(crate) fn search(&self, query: &str) -> Vec<(usize, f32)> {
        // Ordered, because summing floats in a varying order can swap nearly equal results.
        let mut query_terms = BTreeMap::<String, f32>::new();
        // The individual words also contribute, so give their joined spelling less weight.
        for compound in super::joined_compounds(query) {
            *query_terms.entry(compound).or_default() += 0.5;
        }
        for term in tokenize(query) {
            // Prose often inflects a verb that appears uninflected in identifiers.
            if let Some(stem) = term.strip_suffix("ing").or_else(|| term.strip_suffix('s'))
                && stem.len() >= 4
                && self.postings.contains_key(stem)
            {
                *query_terms.entry(stem.to_owned()).or_default() += 1.0;
            }
            *query_terms.entry(term).or_default() += 1.0;
        }
        let corpus_size = self.document_lengths.len();
        let average_length = self.average_document_length.max(f32::EPSILON);
        let mut scores = HashMap::<usize, f32>::new();
        for (term, query_frequency) in query_terms {
            let Some(postings) = self.postings.get(&term) else {
                continue;
            };
            let inverse_document_frequency =
                Self::inverse_document_frequency(corpus_size, postings.len());
            for posting in postings {
                let term_frequency = posting.frequency as f32;
                let document_length = self.document_lengths[posting.document] as f32;
                let normalized_frequency = term_frequency
                    / (K1 * (1.0 - B + B * document_length / average_length) + term_frequency);
                *scores.entry(posting.document).or_default() +=
                    query_frequency * inverse_document_frequency * normalized_frequency;
            }
        }
        let mut ranked = scores
            .into_iter()
            .filter(|(_, score)| *score > 0.0)
            .collect::<Vec<_>>();
        ranked.sort_by(|left, right| {
            right
                .1
                .total_cmp(&left.1)
                .then_with(|| left.0.cmp(&right.0))
        });
        ranked
    }

    /// Documents containing every one of `terms` (already tokenized, e.g. lowercased identifiers).
    pub(crate) fn containing_all(&self, terms: &[String]) -> Vec<usize> {
        let mut lists = terms
            .iter()
            .map(|term| self.postings.get(term).map_or(&[][..], Vec::as_slice))
            .collect::<Vec<_>>();
        lists.sort_by_key(|list| list.len());
        let Some((shortest, rest)) = lists.split_first() else {
            return Vec::new();
        };
        // Postings are built in document order, so each list is sorted by document.
        shortest
            .iter()
            .map(|posting| posting.document)
            .filter(|document| {
                rest.iter().all(|list| {
                    list.binary_search_by_key(document, |posting| posting.document)
                        .is_ok()
                })
            })
            .collect()
    }
}

/// BM25 text for a chunk: its source, the file stem twice, the last three directory names, and
/// the symbols it declares, so queries naming a file, module, or definition match it.
pub fn chunk_document(chunk: &Chunk, symbols: &[&str]) -> IndexedLexicalDocument {
    let path = Path::new(&chunk.file_path);
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    let directories = path
        .parent()
        .into_iter()
        .flat_map(Path::components)
        .filter_map(|component| match component {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>();
    let directories = directories[directories.len().saturating_sub(3)..].join(" ");
    lexical_document(&format!(
        "{} {stem} {stem} {directories} {} {}",
        chunk.content,
        symbols.join(" "),
        chunk.enclosing_function.as_deref().unwrap_or_default()
    ))
}

pub fn lexical_document(content: &str) -> IndexedLexicalDocument {
    let tokens = tokenize(content);
    let length = u32::try_from(tokens.len()).unwrap_or(u32::MAX);
    let mut counts = HashMap::<String, u32>::new();
    for token in tokens {
        *counts.entry(token).or_default() += 1;
    }
    let mut terms = counts
        .into_iter()
        .map(|(term, frequency)| IndexedTermFrequency { term, frequency })
        .collect::<Vec<_>>();
    terms.sort_by(|left, right| left.term.cmp(&right.term));
    IndexedLexicalDocument { length, terms }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn indexed_file(contents: &[&str]) -> IndexedFile {
        let chunks = contents
            .iter()
            .enumerate()
            .map(|(index, content)| Chunk {
                file_path: "src/lib.rs".into(),
                start_line: index + 1,
                end_line: index + 1,
                language: Some("rust".into()),
                content: (*content).into(),
                enclosing_function: None,
            })
            .collect::<Vec<_>>();
        IndexedFile {
            path: "src/lib.rs".into(),
            lexical_documents: chunks
                .iter()
                .map(|chunk| lexical_document(&chunk.content))
                .collect(),
            chunks,
            definitions: Vec::new(),
        }
    }

    fn documents(matches: Vec<(usize, f32)>) -> Vec<usize> {
        matches.into_iter().map(|(document, _)| document).collect()
    }

    #[test]
    fn ranks_identifier_aware_lexical_matches_and_excludes_zero_scores() {
        let file = indexed_file(&[
            "fn parseConfig() { parse_config(); }",
            "fn authenticate() { verify_token(); }",
            "fn parse_document() {}",
        ]);
        let index = Bm25Index::from_files(&mut [file]);
        assert_eq!(documents(index.search("parse config")), vec![0, 2]);
        assert!(index.search("missing_identifier").is_empty());
        assert_eq!(
            index.containing_all(&["parse".into(), "config".into()]),
            [0]
        );
    }

    #[test]
    fn hyphenated_queries_also_match_joined_identifiers() {
        let file = indexed_file(&["fn prefetch() {}"]);
        let index = Bm25Index::from_files(&mut [file]);
        assert_eq!(documents(index.search("pre-fetch")), [0]);
    }

    #[test]
    fn chunk_documents_index_file_stem_and_trailing_directories() {
        let chunk = Chunk {
            file_path: "a/b/c/d/path_router.rs".into(),
            start_line: 1,
            end_line: 1,
            language: None,
            content: "fn add() {}".into(),
            enclosing_function: None,
        };
        let index = Bm25Index::from_files(&mut [IndexedFile {
            lexical_documents: vec![chunk_document(&chunk, &[])],
            ..indexed_file(&["unused"])
        }]);
        assert_eq!(documents(index.search("router")), vec![0]);
        assert_eq!(documents(index.search("b")), vec![0]);
        assert!(index.search("a").is_empty());
    }

    #[test]
    fn lexical_documents_store_sorted_term_frequencies() {
        let document = lexical_document("parseConfig parse_config");
        assert_eq!(document.length, 6);
        assert!(
            document
                .terms
                .windows(2)
                .all(|terms| terms[0].term < terms[1].term)
        );
        assert_eq!(
            document
                .terms
                .iter()
                .find(|term| term.term == "parse")
                .map(|term| term.frequency),
            Some(2)
        );
    }
}
