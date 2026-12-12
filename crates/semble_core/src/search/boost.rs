//! Query-type boosts, each expressed as a fraction of the best fused score so results share one scale.

use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    path::Path,
    sync::LazyLock,
};

use regex::Regex;

use crate::{
    Chunk,
    index::{
        Bm25Index, Spelled, SymbolIndex, last_segment, normalize_word, split_identifier, tokenize,
    },
};

/// Added to each file's best chunk, scaled by the file's share of the candidate score mass.
const FILE_COHERENCE: f32 = 0.2;
/// Added to chunks that define the queried symbol.
const DEFINITION: f32 = 3.0;
/// Overload signatures keep this share of the boost their implementation gets.
const OVERLOAD_SCALE: f32 = 0.5;
/// Natural-language queries only lean on embedded identifiers, which may be incidental.
const EMBEDDED_DEFINITION_SCALE: f32 = 0.5;
/// Added for natural-language query words that name the file or its directory. Upstream uses 1.0,
/// but here every match is boosted, not only the best candidates, so files that merely share a
/// word with the query would outrank closer code.
const PATH_WORDS: f32 = 0.5;
/// Added to definitions whose long compound name the query spells out as a phrase.
const PHRASE_NAME: f32 = 1.0;
const PHRASE_NAME_MIN_WORDS: usize = 3;
/// Added to the `base<Operation>` definition of the query's leading word.
const BASE_OPERATION: f32 = 0.5;

pub(super) const STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "do", "does", "for", "from", "has", "have",
    "how", "if", "in", "is", "it", "not", "of", "on", "or", "the", "to", "was", "what", "when",
    "where", "which", "who", "why", "with",
];

/// Bare or namespace-qualified identifiers; plain lowercase words stay natural language.
static SYMBOL_QUERY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:[A-Za-z_][A-Za-z0-9_]*(?:(?:::|\\|->|\.)[A-Za-z_][A-Za-z0-9_]*)+|_[A-Za-z0-9_]*|[A-Za-z][A-Za-z0-9]*[A-Z_][A-Za-z0-9_]*|[A-Z][A-Za-z0-9]*)$",
    )
    .expect("static symbol query regex")
});

static DEFINITION_QUERY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:definitions?|declarations?|implementations?|defined|declared|implemented|defines|declares|implements)\b")
        .expect("static definition query regex")
});

static WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[a-zA-Z_][a-zA-Z0-9_]*").expect("static word regex"));

/// Upstream's identifier shapes, plus plain words the index knows as a declared name (`reactive`).
pub fn is_symbol_query(query: &str, symbols: &SymbolIndex) -> bool {
    let query = query.trim();
    SYMBOL_QUERY.is_match(query) || !symbols.defining_chunks(query).is_empty()
}

pub fn apply(
    scores: &mut HashMap<usize, f32>,
    chunks: &[Chunk],
    symbols: &SymbolIndex,
    bm25: &Bm25Index,
    query: &str,
) {
    if scores.is_empty() {
        return;
    }
    let symbol = is_symbol_query(query, symbols);
    let definition = symbol || DEFINITION_QUERY.is_match(query);
    if definition {
        boost_file_coherence(scores, chunks);
    }
    let max = scores.values().copied().fold(0.0_f32, f32::max);
    if symbol {
        let name = last_segment(query).to_owned();
        boost_definitions(scores, chunks, symbols, &[name], max * DEFINITION);
    } else {
        boost_path_words(scores, chunks, bm25, query, max);
        if !definition {
            return;
        }
        let names = WORD
            .find_iter(query)
            .filter(|found| SYMBOL_QUERY.is_match(found.as_str()))
            .map(|found| found.as_str().to_owned())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let prose = WORD
            .find_iter(query)
            .any(|word| STOPWORDS.contains(&word.as_str().to_ascii_lowercase().as_str()));
        if !names.is_empty() {
            let unit = max * DEFINITION * EMBEDDED_DEFINITION_SCALE;
            boost_definitions(scores, chunks, symbols, &names, unit);
        }
        if names.len() >= 2 && !prose {
            // A code fragment naming several identifiers points at the code using them together.
            let terms = names
                .iter()
                .map(|name| name.to_ascii_lowercase())
                .collect::<Vec<_>>();
            for chunk in bm25.containing_all(&terms) {
                if let Some(score) = scores.get_mut(&chunk) {
                    *score += max * DEFINITION;
                }
            }
        } else {
            let spelled = symbols.spelled_out(query);
            boost_phrase_names(scores, chunks, symbols, &spelled, max);
            boost_base_operation(scores, chunks, symbols, query, max);
            promote_spelled_definitions(scores, chunks, symbols, &spelled, query);
        }
    }
}

/// Compound names of several content words that the query spells out completely and in their
/// own order ("schedule an update on a Fiber" -> `scheduleUpdateOnFiber`) are specific enough to
/// lift their defining candidates across files.
fn boost_phrase_names(
    scores: &mut HashMap<usize, f32>,
    chunks: &[Chunk],
    symbols: &SymbolIndex,
    spelled: &[Spelled<'_>],
    max: f32,
) {
    for spelled in spelled
        .iter()
        .filter(|spelled| spelled.unmatched == 0 && spelled.in_order)
    {
        let content_words = split_identifier(spelled.symbol)
            .into_iter()
            .skip(1)
            .filter(|word| !STOPWORDS.contains(&word.as_str()))
            .collect::<HashSet<_>>()
            .len();
        if content_words < PHRASE_NAME_MIN_WORDS {
            continue;
        }
        let defining = symbols.defining_chunks(spelled.symbol);
        for (position, &chunk) in defining.iter().enumerate() {
            if let (false, Some(score)) = (
                is_overload(defining, position, chunks),
                scores.get_mut(&chunk),
            ) {
                *score += max * PHRASE_NAME;
            }
        }
    }
}

/// An imperative query's leading word names the operation, and `base<Operation>` is the
/// conventional name of its core implementation (`baseCompile` or `base_compile` behind `compile`). Such a
/// definition rises above its file's best candidate; the definition index is exhaustive, so it
/// joins the candidates even when retrieval missed its file.
fn boost_base_operation(
    scores: &mut HashMap<usize, f32>,
    chunks: &[Chunk],
    symbols: &SymbolIndex,
    query: &str,
    max: f32,
) {
    let Some(operation) = tokenize(query).into_iter().next() else {
        return;
    };
    let mut capitalized = operation.clone();
    capitalized[..1].make_ascii_uppercase();
    let names = [format!("base{capitalized}"), format!("base_{operation}")];
    if names
        .iter()
        .all(|name| symbols.defining_chunks(name).is_empty())
    {
        return;
    }
    let file_best = file_best(scores, chunks);
    for name in &names {
        let defining = symbols.defining_chunks(name);
        for (position, &chunk) in defining.iter().enumerate() {
            if !is_overload(defining, position, chunks) {
                let best = file_best.get(chunks[chunk].file_path.as_str()).copied();
                let score = scores.entry(chunk).or_default();
                *score = score.max(best.unwrap_or_default()) + max * BASE_OPERATION;
            }
        }
    }
}

/// Within each candidate file, lifts the definition the query names to the file's best score.
/// Preference: the file's eponymous definition when the query uses the file name as a word
/// ("watch ..." -> `watch` in watch.ts), then the compound name the query spells out best
/// ("create a DOM root" -> `createRoot`). File order is unchanged; only the chunk representing
/// the file moves.
fn promote_spelled_definitions<'a>(
    scores: &mut HashMap<usize, f32>,
    chunks: &'a [Chunk],
    symbols: &SymbolIndex,
    spelled: &[Spelled<'_>],
    query: &str,
) {
    let best = file_best(scores, chunks);
    // Per file, the lowest key wins: eponymous first, then the name that starts earliest in the
    // query (identifiers read like the phrase; a verbatim mention counts at its own position),
    // covers more of it, misses fewer words, is lowercase like prose (the `defineComponent`
    // function over the `DefineComponent` type), and scores higher on its own.
    type Key = (u8, usize, Reverse<usize>, usize, bool, f32);
    let mut promoted = HashMap::<&str, (Key, usize)>::new();
    let mut offer = |path: &'a str, chunk: usize, key: Key| {
        let entry = promoted.entry(path).or_insert((key, chunk));
        if (key, chunk) < *entry {
            *entry = (key, chunk);
        }
    };
    let own = |chunk: usize| -scores.get(&chunk).copied().unwrap_or_default();
    let words = tokenize(query)
        .iter()
        .map(|word| normalize_word(word))
        .collect::<Vec<_>>();
    for &path in best.keys() {
        let stem = normalize_word(&file_stem(path));
        if let (Some(at), Some(chunk)) = (
            words.iter().position(|word| *word == stem),
            symbols.eponymous_chunk(path),
        ) {
            offer(path, chunk, (0, at, Reverse(1), 0, false, own(chunk)));
        }
    }
    for spelled in spelled {
        let verbatim = normalize_word(&spelled.symbol.to_ascii_lowercase());
        let first = words
            .iter()
            .position(|word| *word == verbatim)
            .unwrap_or(spelled.first);
        let defining = symbols.defining_chunks(spelled.symbol);
        for (position, &chunk) in defining.iter().enumerate() {
            let path = chunks[chunk].file_path.as_str();
            // A name equal to its file's (`EqualsBuilder` in EqualsBuilder.java) identifies the
            // file, which ranking already chose, not a place in it.
            let names_file = spelled.symbol.eq_ignore_ascii_case(&file_stem(path));
            if best.contains_key(path) && !names_file && !is_overload(defining, position, chunks) {
                let capitalized = spelled.symbol.starts_with(|c: char| c.is_ascii_uppercase());
                let key = (
                    1,
                    first,
                    Reverse(spelled.matched),
                    spelled.unmatched,
                    capitalized,
                    own(chunk),
                );
                offer(path, chunk, key);
            }
        }
    }
    for (path, (_, chunk)) in promoted {
        let score = scores.entry(chunk).or_default();
        // The slight excess makes the definition rank first within its file.
        *score = score.max(best[path] * 1.0001);
    }
}

/// Whether `defining[position]` is a TypeScript overload signature: a later declaration of the
/// same name follows in its file (chunks of one file are contiguous, `defining` is in index
/// order). Elsewhere repeated names are separate definitions (C++ specializations, reopened
/// Ruby modules).
fn is_overload(defining: &[usize], position: usize, chunks: &[Chunk]) -> bool {
    let chunk = &chunks[defining[position]];
    matches!(chunk.language.as_deref(), Some("typescript" | "tsx"))
        && defining
            .get(position + 1)
            .is_some_and(|&next| chunks[next].file_path == chunk.file_path)
}

fn boost_file_coherence(scores: &mut HashMap<usize, f32>, chunks: &[Chunk]) {
    let max = scores.values().copied().fold(0.0_f32, f32::max);
    let mut file_sum = HashMap::<&str, f32>::new();
    let mut best = HashMap::<&str, usize>::new();
    // Ordered, because summing floats in a varying order can swap nearly equal results.
    let mut ordered = scores
        .iter()
        .map(|(&index, &score)| (index, score))
        .collect::<Vec<_>>();
    ordered.sort_unstable_by_key(|(index, _)| *index);
    for (index, score) in ordered {
        let path = chunks[index].file_path.as_str();
        *file_sum.entry(path).or_default() += score;
        best.entry(path)
            .and_modify(|current| {
                if score > scores[current] {
                    *current = index;
                }
            })
            .or_insert(index);
    }
    let max_sum = file_sum
        .values()
        .copied()
        .fold(0.0_f32, f32::max)
        .max(f32::EPSILON);
    for (path, index) in best {
        *scores.entry(index).or_default() += max * FILE_COHERENCE * file_sum[path] / max_sum;
    }
}

/// Adds `unit` to every chunk defining one of `names`; the definition index is exhaustive, so
/// declarations outside the candidates join them. A file's leading definition (its best own
/// score) stands for the file, so it starts from the file's best candidate score.
fn boost_definitions(
    scores: &mut HashMap<usize, f32>,
    chunks: &[Chunk],
    symbols: &SymbolIndex,
    names: &[String],
    unit: f32,
) {
    let file_best = file_best(scores, chunks);
    let mut tiers = HashMap::<usize, f32>::new();
    for name in names {
        let defining = symbols.defining_chunks(name);
        for (position, &chunk) in defining.iter().enumerate() {
            let stem = file_stem(&chunks[chunk].file_path);
            let tier = if stem_matches(&stem, &name.to_ascii_lowercase()) {
                1.5
            } else {
                1.0
            } * if is_overload(defining, position, chunks) {
                OVERLOAD_SCALE
            } else {
                1.0
            };
            let current = tiers.entry(chunk).or_default();
            *current = current.max(tier);
        }
    }
    let own = |chunk: usize| scores.get(&chunk).copied().unwrap_or_default();
    let mut leaders = HashMap::<&str, usize>::new();
    for &chunk in tiers.keys() {
        let leader = leaders
            .entry(chunks[chunk].file_path.as_str())
            .or_insert(chunk);
        if (own(chunk), Reverse(chunk)) > (own(*leader), Reverse(*leader)) {
            *leader = chunk;
        }
    }
    for (chunk, tier) in tiers {
        let path = chunks[chunk].file_path.as_str();
        let score = scores.entry(chunk).or_default();
        if leaders[path] == chunk {
            *score = score.max(file_best.get(path).copied().unwrap_or_default());
        }
        *score += unit * tier;
    }
}

fn file_best<'a>(scores: &HashMap<usize, f32>, chunks: &'a [Chunk]) -> HashMap<&'a str, f32> {
    let mut best = HashMap::<&str, f32>::new();
    for (&index, &score) in scores {
        let file = best.entry(chunks[index].file_path.as_str()).or_default();
        *file = file.max(score);
    }
    best
}

fn boost_path_words(
    scores: &mut HashMap<usize, f32>,
    chunks: &[Chunk],
    bm25: &Bm25Index,
    query: &str,
    max: f32,
) {
    let keywords = WORD
        .find_iter(query)
        .map(|word| word.as_str().to_ascii_lowercase())
        .chain(crate::index::joined_compounds(query))
        .filter(|word| word.len() > 2 && !STOPWORDS.contains(&word.as_str()))
        // A word shared by all matches is not evidence for a particular file.
        .filter(|word| !bm25.in_every_chunk(&normalize_word(word)))
        .collect::<HashSet<_>>();
    if keywords.is_empty() {
        return;
    }
    let mut cache = HashMap::<&str, f32>::new();
    for (&index, score) in scores.iter_mut() {
        let path = chunks[index].file_path.as_str();
        let ratio = *cache.entry(path).or_insert_with(|| {
            let path = Path::new(path);
            let mut parts = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .map(split_identifier)
                .unwrap_or_default()
                .into_iter()
                .collect::<HashSet<_>>();
            if let Some(parent) = path
                .parent()
                .and_then(|parent| parent.file_name())
                .and_then(|name| name.to_str())
            {
                parts.extend(split_identifier(parent));
            }
            keyword_matches(&keywords, &parts) as f32 / keywords.len() as f32
        });
        if ratio >= 0.1 {
            *score += max * PATH_WORDS * ratio;
        }
    }
}

/// Counts keywords equal to a path part, sharing a prefix of at least three characters, or using
/// a longer word for a short plural path abbreviation (`argument` for `args`).
fn keyword_matches(keywords: &HashSet<String>, parts: &HashSet<String>) -> usize {
    keywords
        .iter()
        .filter(|keyword| {
            parts.contains(*keyword)
                || parts.iter().any(|part| {
                    let (shorter, longer) = if keyword.len() <= part.len() {
                        (keyword.as_str(), part.as_str())
                    } else {
                        (part.as_str(), keyword.as_str())
                    };
                    shorter.len() >= 3 && longer.starts_with(shorter)
                        || part.strip_suffix('s').is_some_and(|singular| {
                            part.len() <= 4 && singular.len() >= 3 && keyword.starts_with(singular)
                        })
                })
        })
        .count()
}

fn stem_matches(stem: &str, name: &str) -> bool {
    let normalized = stem.replace('_', "");
    stem == name
        || normalized == name
        || stem.trim_end_matches('s') == name
        || normalized.trim_end_matches('s') == name
}

fn file_stem(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_symbol_queries_like_upstream() {
        let none = SymbolIndex::default();
        assert!(is_symbol_query("SearchEngine", &none));
        assert!(is_symbol_query("Sinatra::Base", &none));
        assert!(is_symbol_query("_private", &none));
        assert!(is_symbol_query("Client", &none));
        assert!(!is_symbol_query("session", &none));
        assert!(!is_symbol_query("find the search engine", &none));
    }

    #[test]
    fn a_files_leading_definition_starts_from_the_files_best_score() {
        let chunk = |path: &str, content: &str| Chunk {
            file_path: path.into(),
            start_line: 1,
            end_line: 1,
            language: Some("rust".into()),
            content: content.into(),
            enclosing_function: None,
        };
        let chunks = [
            chunk("a.rs", "foo();"),
            chunk("a.rs", "struct Foo {}"),
            chunk("a.rs", "struct Foo {}"),
            chunk("b.rs", "struct Foo {}"),
        ];
        let symbols = SymbolIndex::from_files(&mut [crate::index::IndexedFile {
            path: "a.rs".into(),
            definitions: crate::index::extract_definitions(&chunks),
            lexical_documents: Vec::new(),
            chunks: chunks.to_vec(),
        }]);
        let mut scores = HashMap::from([(0, 1.0), (3, 0.5)]);
        boost_definitions(&mut scores, &chunks, &symbols, &["Foo".into()], 3.0);
        assert_eq!(
            scores,
            HashMap::from([(0, 1.0), (1, 4.0), (2, 3.0), (3, 3.5)])
        );
    }

    #[test]
    fn path_keywords_allow_prefix_variants() {
        let keywords = ["router", "inject"].map(String::from).into();
        let parts = ["routers", "utils"].map(String::from).into();
        assert_eq!(keyword_matches(&keywords, &parts), 1);
        assert_eq!(
            keyword_matches(&["argument".into()].into(), &["args".into()].into()),
            1
        );
        assert!(stem_matches("handlers", "handler"));
        assert!(stem_matches("path_router", "pathrouter"));
    }
}
