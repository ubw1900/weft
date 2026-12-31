//! Relevance ranking of files that already matched a text search. The lexical statistics cover
//! only the matches and are dropped afterwards.

use std::{
    borrow::Cow,
    ops::RangeInclusive,
    path::{Path, PathBuf},
    sync::{
        LazyLock,
        atomic::{AtomicBool, Ordering},
    },
};

use rayon::prelude::*;
use regex::Regex;

use crate::{
    Chunk, Error, Result, StaticEmbedder,
    chunk::{MatchRole, ReadIntent, ReadScopes, chunk_source_with_tree, match_role, read_scopes},
    index::{
        Bm25Index, IndexedDefinition, IndexedFile, SymbolIndex, chunk_document, extract_definitions,
    },
    language::detect_language,
};

use super::{boost, rerank::path_penalty, rrf};

const DESIRED_CHUNK_BYTES: usize = 750;
const MAX_CHUNKED_FILE_BYTES: usize = 1_000_000;
/// Lines kept on each side of a match that has no chunk.
const WINDOW_LINES: usize = 10;
/// The share of the fused score given to semantic ranks; the rest goes to lexical ranks.
const NATURAL_LANGUAGE_SEMANTIC_WEIGHT: f32 = 0.6;
const SYMBOL_SEMANTIC_WEIGHT: f32 = 0.3;
// shortcut: fused rank scores fall slowly, so this mostly drops chunks left far behind by query boosts; lower it if relevant code goes missing.
const MIN_RELATIVE_SCORE: f32 = 0.4;
const REFERENCE_DEPTH: usize = 32;
const MAX_RERANK_DEPTH: usize = 256;
const CONTEXT_RADIUS: usize = 16;
const CONTEXT_LINES: usize = 2 * CONTEXT_RADIUS + 1;
const RETRIEVAL_WEIGHT: f32 = 5.6;

pub enum MatchSource<'a> {
    Text(&'a str),
    /// The search backend supplies its own decoder when it cannot keep the source.
    Reload(fn(&Path) -> std::io::Result<String>),
}

pub struct MatchedFile<'a> {
    pub source: MatchSource<'a>,
    /// Embedded along with the code.
    pub relative_path: String,
    pub absolute_path: PathBuf,
    /// 1-based matching lines in ascending order.
    pub lines: Vec<usize>,
    /// Byte range of the hit used for ranking each line, in the same order as `lines`.
    pub spans: Vec<Option<(usize, usize)>>,
}

impl MatchedFile<'_> {
    fn read_source(&self) -> Result<Cow<'_, str>> {
        let source = match &self.source {
            MatchSource::Text(text) => Cow::Borrowed(*text),
            MatchSource::Reload(read) => Cow::Owned(
                read(&self.absolute_path).map_err(|error| Error::io(&self.absolute_path, error))?,
            ),
        };
        if source.contains("\r\n") {
            return Ok(Cow::Owned(source.replace("\r\n", "\n")));
        }
        Ok(source)
    }

    /// Matches with syntax-based, 1-based inclusive read bounds, without loading the model.
    pub fn snippet_ranges(&self, query: &str) -> Result<Vec<(usize, ReadRange)>> {
        let intent = Intent::new(&ranking_query(query));
        let source = self.read_source()?;
        let source_lines = source.lines().collect::<Vec<_>>();
        let mut ranges = Vec::with_capacity(self.lines.len());
        for (matched, _) in candidates(self, &source, &source_lines, &intent) {
            for (line, choice) in &matched.read_ranges {
                if let Some(range) = read_range(choice, &intent, None)? {
                    ranges.push((*line, range));
                }
            }
        }
        Ok(ranges)
    }
}

/// Complete for the requested scope (including a requested signature), or a local excerpt.
/// A raw search chunk has neither and carries no recommendation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadRange {
    Complete(RangeInclusive<usize>),
    Local(RangeInclusive<usize>),
}

impl ReadRange {
    pub fn bounds(&self) -> &RangeInclusive<usize> {
        match self {
            Self::Complete(range) | Self::Local(range) => range,
        }
    }
}

enum ReadChoice {
    Fixed(ReadRange),
    Compare(Vec<ReadCandidate>),
}

struct ReadCandidate {
    range: ReadRange,
    evidence: String,
}

fn read_range(
    choice: &ReadChoice,
    intent: &Intent,
    model: Option<(&StaticEmbedder, &[f32])>,
) -> Result<Option<ReadRange>> {
    let candidates = match choice {
        ReadChoice::Fixed(range) => return Ok(Some(range.clone())),
        ReadChoice::Compare(candidates) => candidates,
    };
    let mut selected = None;
    let mut best = f32::NEG_INFINITY;
    for candidate in candidates {
        let coverage = intent.term_mask(&candidate.evidence).count_ones();
        let mut score = 0.05 * coverage as f32;
        if let Some((embedder, query)) = model {
            // Charge by doubling rather than line count so size only breaks close semantic scores.
            let bounds = candidate.range.bounds();
            let length = bounds.end() - bounds.start() + 1;
            score +=
                similarity(embedder, query, &candidate.evidence)? - 0.01 * (length as f32).log2();
        }
        if score > best {
            best = score;
            selected = Some(candidate.range.clone());
        }
    }
    Ok(selected)
}

pub struct RankedChunk {
    /// Position in the ranked slice of files.
    pub file: usize,
    /// 1-based inclusive bounds of the ranked snippet, not necessarily a whole function.
    pub start_line: usize,
    pub end_line: usize,
    /// Suggested 1-based inclusive syntax bounds. A search chunk alone is not a read scope.
    pub read_range: Option<ReadRange>,
    /// The best matching line for the query's intent, the first one on ties.
    pub line: usize,
    /// All of the chunk's matching lines in ascending order, `line` among them.
    pub lines: Vec<usize>,
    pub score: f32,
}

pub struct RankedChunks {
    /// Requested page in descending score order across all files.
    pub chunks: Vec<RankedChunk>,
    pub has_more: bool,
    /// Matching chunks before the ones far less relevant than the best were dropped.
    pub total: usize,
}

/// The matching lines of a candidate chunk.
struct ChunkMatches {
    /// The first eligible line until a closer match is found.
    closest: usize,
    /// 1-based, in ascending order.
    lines: Vec<usize>,
    read_ranges: Vec<(usize, ReadChoice)>,
    preferred: Vec<usize>,
    role: MatchRole,
    inline_test: bool,
    contexts: Vec<LineContext>,
    methods: Vec<MethodContext>,
}

#[derive(PartialEq)]
struct MethodContext {
    documentation_start: usize,
    signature: std::ops::Range<usize>,
}

impl MethodContext {
    fn from_scope(scope: tree_sitter::Node<'_>) -> Option<Self> {
        let body = scope.child_by_field_name("body")?;
        let mut first = scope;
        for sibling in
            std::iter::successors(scope.prev_named_sibling(), |node| node.prev_named_sibling())
                .take(12)
        {
            if !sibling.kind().ends_with("comment")
                || sibling.end_position().row + 1 < first.start_position().row
            {
                break;
            }
            first = sibling;
        }
        Some(Self {
            documentation_start: first.start_byte(),
            signature: scope.start_byte()..body.start_byte(),
        })
    }

    fn text(&self, source: &str) -> String {
        let documentation = &source[self.documentation_start..self.signature.start];
        let signature = &source[self.signature.clone()];
        format!(
            "{}\n{}",
            &documentation[..documentation.floor_char_boundary(DESIRED_CHUNK_BYTES)],
            &signature[..signature.floor_char_boundary(DESIRED_CHUNK_BYTES)]
        )
    }
}

struct LineContext {
    line: usize,
    role: MatchRole,
    owner: Option<std::ops::Range<usize>>,
    on_header: bool,
    scope_rows: std::ops::Range<usize>,
    branch: Option<std::ops::Range<usize>>,
    condition_hits: u32,
    test: Option<(usize, usize)>,
}

impl ChunkMatches {
    fn choices(&self) -> &[usize] {
        if self.preferred.is_empty() {
            &self.lines
        } else {
            &self.preferred
        }
    }
}

#[derive(Default)]
struct UniqueLeader<K, V> {
    best: K,
    winner: Option<V>,
}

impl<K: PartialOrd, V> UniqueLeader<K, V> {
    fn consider(&mut self, key: K, value: V) {
        if key > self.best {
            self.best = key;
            self.winner = Some(value);
        } else if key == self.best {
            self.winner = None;
        }
    }
}

#[derive(Default)]
struct Neighborhood {
    nearby: u64,
    local: u64,
    scoped: u64,
}

struct MethodChoice {
    line: usize,
    score: f32,
    text: String,
}

struct ScoredChunk {
    lines: Vec<usize>,
    read_ranges: Vec<(usize, ReadChoice)>,
    methods: Vec<MethodChoice>,
    role: MatchRole,
    inline_test: bool,
    coverage: usize,
    nearby_terms: u64,
    focus_coverage: [u32; 3],
    fields: [u64; 3],
    lexical_score: f32,
    display_line: usize,
    refined_line: usize,
    focus_role: MatchRole,
    focus_owner_hits: usize,
}

impl ScoredChunk {
    fn select_line(&self, embedder: &StaticEmbedder, query: &[f32]) -> Result<usize> {
        let mut line = self.refined_line;
        let mut best = f32::NEG_INFINITY;
        if self.methods.len() > 1 {
            for method in &self.methods {
                let words = crate::index::tokenize(&method.text).join(" ");
                let raw = similarity(embedder, query, &method.text)?;
                let split = similarity(embedder, query, &words)?;
                let score = method.score + 0.2 * (raw + split);
                if score > best {
                    best = score;
                    line = method.line;
                }
            }
        }
        Ok(line)
    }

    fn refine(
        &self,
        intent: &Intent,
        path: &str,
        similarity: f32,
        score: f32,
        agreement: f32,
        distinctiveness: f32,
    ) -> f32 {
        let priority = match self.role {
            MatchRole::Call | MatchRole::PartialCall => 1.6,
            MatchRole::Comment | MatchRole::String => -1.2,
            MatchRole::Definition
            | MatchRole::PartialDefinition
            | MatchRole::Parameter
            | MatchRole::Implementation => 0.2,
            _ => 0.0,
        };
        let role = match self.focus_role {
            MatchRole::Call | MatchRole::PartialCall => 0.8,
            MatchRole::Definition | MatchRole::PartialDefinition | MatchRole::Implementation => {
                if intent.definition {
                    1.8
                } else {
                    1.0
                }
            }
            _ => 0.0,
        };
        let partial = matches!(
            self.focus_role,
            MatchRole::PartialCall | MatchRole::PartialDefinition | MatchRole::PartialIdentifier
        );
        // The fit weighted queries with a correct first-stage winner twice, rather than
        // reserving its position when stronger evidence favors another chunk.
        RETRIEVAL_WEIGHT * score.ln() + 11.0 * similarity + priority + role
            - 1.4 * f32::from(partial)
            + agreement
            + 0.5 * self.coverage as f32
            + 0.4 * distinctiveness
            + 0.9 * intent.coverage(path) as f32
            + 0.3 * self.focus_owner_hits as f32
            + 0.4 * (self.lines.len() as f32).ln()
    }
}

struct Intent {
    terms: Vec<String>,
    by_initial: [u64; 128],
    header_weight: f32,
    definition: bool,
    calls: bool,
    code: bool,
    tests: bool,
    whole_scope: bool,
    local_scope: bool,
    signature_only: bool,
    read: ReadIntent,
}

impl Intent {
    fn new(query: &str) -> Self {
        let definition = wants_definition(query);
        let mut terms = crate::index::tokenize(query);
        let code = !terms.iter().any(|word| {
            matches!(
                word.as_str(),
                "example"
                    | "examples"
                    | "docs"
                    | "documentation"
                    | "comment"
                    | "comments"
                    | "docstring"
                    | "literal"
                    | "strings"
            )
        });
        let calls = code
            && !definition
            && (terms
                .windows(2)
                .any(|pair| pair[0] == "where" && !matches!(pair[1].as_str(), "is" | "are"))
                || terms
                    .iter()
                    .any(|word| matches!(word.as_str(), "call" | "calls" | "invocation")));
        let tests = terms
            .iter()
            .any(|word| matches!(word.as_str(), "test" | "tests"));
        let conditional = terms.iter().any(|word| matches!(word.as_str(), "when" | "if"));
        terms.retain(|word| {
            !boost::STOPWORDS.contains(&word.as_str())
                && !matches!(word.as_str(), "find" | "that" | "show" | "locate" | "this")
        });
        let mentions = |words: &[&str]| terms.iter().any(|term| words.contains(&term.as_str()));
        let names_declaration = mentions(&["definition", "declaration", "type"])
            || mentions(&["class", "struct", "trait", "interface"])
            || mentions(&["method", "function", "property"]);
        let usage = calls
            || !code
            || mentions(&["invocation", "call", "calls", "usage", "use", "uses"])
            || mentions(&["delegate", "delegates", "delegation"])
            || mentions(&["assertion", "assertions", "assert"])
            || mentions(&["verifies", "check", "verify", "checks"]);
        let control_flow = terms
            .windows(2)
            .any(|pair| pair[0] == "control" && pair[1] == "flow");
        let whole_scope = definition
            || tests
            || control_flow
            || mentions(&[
                "declaration",
                "implementation",
                "overview",
                "workflow",
                "example",
                "examples",
            ]);
        let local_scope = mentions(&[
            "usage", "uses", "invocation", "caller", "called", "callsite", "branch", "condition",
            "validation", "validate", "initialization", "initialize", "retry", "retries", "retried",
            "error", "errors", "exception",
        ]);
        let multiple_branches = mentions(&["else", "otherwise", "both", "branches"]);
        let wants_condition = code
            && !whole_scope
            && (conditional || mentions(&["condition", "conditions", "branch"]))
            && !multiple_branches;
        let read = ReadIntent {
            condition: wants_condition,
            branches: code
                && (control_flow
                    || multiple_branches
                    || mentions(&["fallback", "alternatives", "elif"])),
            guards: code
                && (wants_condition
                    || control_flow
                    || mentions(&["guard", "guards", "precondition", "early"])
                    || mentions(&["validation", "validate", "invalid"])
                    || mentions(&["break", "continue", "skip"])),
            handlers: code
                && (control_flow
                    || mentions(&["try", "catch", "except", "finally"])
                    || mentions(&["exception", "exceptions", "handler", "handlers"])
                    || mentions(&["throw", "throws", "rethrow", "raise", "error", "errors"])
                    || mentions(&["failure", "fails", "retry", "retries", "retried"])
                    || mentions(&["cleanup", "release", "rollback"])),
        };
        let signature_only = !usage
            && !tests
            && !local_scope
            && !conditional
            && (mentions(&["signature", "signatures", "parameters"])
                || terms.windows(2).any(|pair| pair[0] == "return" && pair[1] == "type"))
            && !mentions(&[
                "implementation", "implemented", "body", "behavior", "workflow", "flow",
                "overview", "verification", "signing", "full", "entire",
            ]);
        let mut by_initial = [0; 128];
        for (position, term) in terms.iter().take(u64::BITS as usize).enumerate() {
            by_initial[term.as_bytes()[0] as usize] |= 1 << position;
        }
        Self {
            terms,
            by_initial,
            header_weight: 0.04 * (f32::from(names_declaration) - f32::from(usage)),
            definition,
            calls,
            code,
            tests,
            whole_scope,
            local_scope,
            signature_only,
            read,
        }
    }

    fn read_choice(
        &self,
        line: usize,
        role: MatchRole,
        test: Option<(usize, usize)>,
        scopes: ReadScopes,
        source_lines: &[&str],
    ) -> Option<ReadChoice> {
        if scopes.incomplete {
            return None;
        }
        if let Some((first, last)) = test {
            return Some(ReadChoice::Fixed(ReadRange::Complete(first..=last)));
        }
        let declaration = matches!(
            role,
            MatchRole::Definition | MatchRole::PartialDefinition | MatchRole::Implementation
        );
        if let Some(range) = scopes.related
            && (scopes.enclosing.is_none() || (!self.whole_scope && !declaration))
        {
            return Some(ReadChoice::Fixed(ReadRange::Complete(range)));
        }
        let mut blocks = scopes.blocks;
        if let Some(range) = &scopes.enclosing {
            if self.signature_only
                && let Some(body) = scopes.signature_end
                && let Some(prefix) = source_lines
                    .get(body.row)
                    .and_then(|text| text.get(..body.column))
            {
                // Python bodies start at the first statement; braces may also open on their own line.
                let last = body.row + usize::from(!prefix.trim().is_empty());
                if line <= last && last < *range.end() {
                    return Some(ReadChoice::Fixed(ReadRange::Complete(
                        *range.start()..=last,
                    )));
                }
            }
            if blocks.is_empty() || self.whole_scope || declaration {
                return Some(ReadChoice::Fixed(ReadRange::Complete(range.clone())));
            }
            let local = self.local_scope
                || (self.calls && matches!(role, MatchRole::Call | MatchRole::PartialCall));
            // On a tie prefer the enclosing definition unless the query targets local behavior.
            if !local && blocks.last() != Some(range) {
                blocks.insert(0, range.clone());
            }
        }
        let classify = |range| {
            if scopes.enclosing.as_ref() == Some(&range) {
                ReadRange::Complete(range)
            } else {
                ReadRange::Local(range)
            }
        };
        if blocks.len() <= 1 {
            return blocks.pop().map(classify).map(ReadChoice::Fixed);
        }

        // Store two opening lines and up to three lines around the hit, not a copy of
        // every nested body. Give each line its own budget so a long signature cannot hide the hit.
        let mut alternatives = Vec::with_capacity(blocks.len());
        for range in blocks {
            let start = range.start() - 1;
            let header_end = (start + 2).min(line - 1);
            let nearby = line.saturating_sub(2).max(header_end)..(*range.end()).min(line + 1);
            let mut evidence = String::new();
            for row in (start..header_end).chain(nearby) {
                let text = source_lines.get(row)?.trim();
                let end = text.floor_char_boundary(DESIRED_CHUNK_BYTES / 5 - 1);
                evidence.push_str(&text[..end]);
                evidence.push('\n');
            }
            alternatives.push(ReadCandidate {
                range: classify(range),
                evidence,
            });
        }
        Some(ReadChoice::Compare(alternatives))
    }

    fn coverage(&self, text: &str) -> usize {
        let words = crate::index::tokenize(&text[..text.floor_char_boundary(DESIRED_CHUNK_BYTES)]);
        self.terms
            .iter()
            .filter(|term| words.contains(term))
            .count()
    }

    // Only the extra context signals are bounded to a machine word. Retrieval and
    // exact coverage still see the full query. Tokenization yields nonempty ASCII words.
    fn term_mask(&self, text: &str) -> u64 {
        self.term_masks(text).0
    }

    #[inline]
    fn term_masks(&self, text: &str) -> (u64, u64) {
        let mut mask = 0;
        let mut abbreviations = 0;
        let text = &text[..text.floor_char_boundary(DESIRED_CHUNK_BYTES)];
        crate::index::visit_tokens(text, |word| {
            let initial = word.as_bytes()[0].to_ascii_lowercase() as usize;
            let mut candidates = self.by_initial[initial] & !mask;
            while candidates != 0 {
                let index = candidates.trailing_zeros() as usize;
                let term = &self.terms[index];
                // Allow related inflections but never expand short names like `id`.
                let length = term.len().min(word.len()).min(5);
                if (length >= 4 || term.len() == word.len())
                    && word[..length].eq_ignore_ascii_case(&term[..length])
                {
                    mask |= 1 << index;
                } else if length == 3 && word[..3].eq_ignore_ascii_case(&term[..3]) {
                    abbreviations |= 1 << index;
                }
                candidates &= candidates - 1;
            }
        });
        (mask, abbreviations & !mask)
    }

    fn display_score(&self, role: MatchRole, on_header: bool, terms: u64, similarity: f32) -> f32 {
        let adjustment = match role {
            MatchRole::Call => 0.06,
            MatchRole::PartialCall => -0.04,
            MatchRole::PartialDefinition | MatchRole::PartialIdentifier => -0.1,
            _ => 0.0,
        };
        let declaration = on_header
            || matches!(
                role,
                MatchRole::Definition | MatchRole::PartialDefinition | MatchRole::Implementation
            );
        similarity
            + adjustment
            + 0.05 * terms.count_ones() as f32
            + self.header_weight * f32::from(declaration)
    }

    fn nearby_terms(
        &self,
        lines: &[&str],
        line: usize,
        context: Option<&LineContext>,
        recent: &mut [(usize, u64); CONTEXT_LINES],
    ) -> Neighborhood {
        let start = line.saturating_sub(CONTEXT_RADIUS + 1);
        let mut terms = Neighborhood::default();
        for (row, text) in lines
            .iter()
            .enumerate()
            .take(line + CONTEXT_RADIUS)
            .skip(start)
        {
            let slot = &mut recent[row % CONTEXT_LINES];
            if slot.0 != row + 1 {
                *slot = (row + 1, self.term_mask(text));
            }
            terms.nearby |= slot.1;
            if context.is_none_or(|context| context.scope_rows.contains(&row)) {
                terms.scoped |= slot.1;
                if (row + 1).abs_diff(line) <= 3 {
                    terms.local |= slot.1;
                }
            }
        }
        terms
    }

    fn names_modifier(&self, name: &str, hit: &str) -> bool {
        name.strip_prefix(hit)
            .or_else(|| name.strip_suffix(hit))
            .is_some_and(|extra| {
                self.terms
                    .iter()
                    .any(|word| word.eq_ignore_ascii_case(extra))
            })
    }

    fn priority(&self, role: MatchRole) -> MatchRole {
        match role {
            MatchRole::Implementation if self.terms.iter().any(|term| term == "implementation") => {
                role
            }
            MatchRole::Definition | MatchRole::PartialDefinition | MatchRole::Parameter
                if self.definition =>
            {
                role
            }
            MatchRole::Call | MatchRole::PartialCall if self.calls => role,
            MatchRole::PartialIdentifier
            | MatchRole::PartialCall
            | MatchRole::PartialDefinition
                if self.tests =>
            {
                MatchRole::PartialIdentifier
            }
            MatchRole::Comment | MatchRole::String if self.code => role,
            _ => MatchRole::Code,
        }
    }
}

fn wants_definition(query: &str) -> bool {
    static FUNCTION_QUERY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:definitions?|defined|implemented|implementation\s+of|",
            r"(?:function|method|overload|implementation|accessor|constructor|helper|decorator|utility|class|type|struct|structure|trait|interface)\s+(?:that|which|for|defining|rather than)|",
            r"overload\s+accepting|exported\b[^.?!]*\bthat)\b",
        ))
        .expect("static function query regex")
    });
    // In “a call that constructs a class”, the class is not the search target.
    FUNCTION_QUERY.is_match(query.split_inclusive(" that ").next().unwrap_or(query))
}

// Neither mean pooling nor BM25 treats a negated term as negative evidence.
// Keep it from also disabling the default test/example path penalty.
fn ranking_query(query: &str) -> Cow<'_, str> {
    static EXCLUDED_PATHS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:exclude|excluding|except|without|outside|not|rather than|instead of)",
            r"\s+(?:the\s+)?(?:tests|test files|examples|specs|demos)\b",
            r"(?:\s+and\s+(?:documentation\s+)?(?:examples|demos|specs|tests)\b)?",
        ))
        .expect("static path exclusion regex")
    });
    let positive = EXCLUDED_PATHS.replace_all(query, "");
    if positive.trim().is_empty() {
        Cow::Borrowed(query)
    } else {
        positive
    }
}

/// Orders the matching chunks of the files by how well they fit the query, one entry per chunk,
/// leaving out chunks far less relevant than the best one. The result is incomplete once
/// `cancelled` is set.
pub fn rank_chunks(
    embedder: &StaticEmbedder,
    query: &str,
    files: &[MatchedFile<'_>],
    page: std::ops::Range<usize>,
    cancelled: &AtomicBool,
) -> Result<RankedChunks> {
    let positive = ranking_query(query);
    let path_penalty = path_penalty(&positive, positive != query);
    let query = positive.as_ref();
    let query_vector = embedder.encode_one(query)?;
    let intent = Intent::new(query);
    let matched = files
        .par_iter()
        .enumerate()
        .filter(|_| !cancelled.load(Ordering::Relaxed))
        .map(|(position, file)| {
            let (indexed, matches) =
                index_matches(embedder, &query_vector, position, file, &intent, cancelled)?;
            Ok((position, indexed, matches))
        })
        .collect::<Result<Vec<_>>>()?;

    let mut indexed = Vec::with_capacity(matched.len());
    let mut origins = Vec::new();
    let mut similarities = Vec::new();
    for (position, file, matches) in matched {
        indexed.push(file);
        for (chunk_matches, similarity) in matches {
            origins.push((position, chunk_matches));
            similarities.push(similarity);
        }
    }
    let symbols = SymbolIndex::from_files(&mut indexed);
    let bm25 = Bm25Index::from_files(&mut indexed);
    let source_chunks = indexed
        .into_iter()
        .flat_map(|file| file.chunks)
        .collect::<Vec<_>>();

    let mut semantic = (0..similarities.len()).collect::<Vec<_>>();
    semantic.sort_by(|left, right| {
        similarities[*right]
            .total_cmp(&similarities[*left])
            .then_with(|| left.cmp(right))
    });
    let lexical = bm25
        .search(query)
        .into_iter()
        .map(|(chunk, score)| {
            origins[chunk].1.lexical_score = score;
            chunk
        })
        .collect::<Vec<_>>();
    let semantic_weight = if boost::is_symbol_query(query, &symbols) {
        SYMBOL_SEMANTIC_WEIGHT
    } else {
        NATURAL_LANGUAGE_SEMANTIC_WEIGHT
    };
    let mut scores = rrf::fuse(&semantic, &lexical, semantic_weight);
    boost::apply(&mut scores, &source_chunks, &symbols, &bm25, query);

    let best = scores.values().copied().fold(0.0_f32, f32::max);
    for (index, (_, matched)) in origins.iter().enumerate() {
        if let Some(score) = scores.get_mut(&index) {
            match matched.role {
                MatchRole::Definition | MatchRole::Implementation | MatchRole::Parameter => {
                    *score += best
                }
                MatchRole::PartialDefinition => *score += best * 0.9,
                MatchRole::Call => *score += best * 0.25,
                MatchRole::PartialCall => *score += best * 0.125,
                MatchRole::Comment => *score *= 0.3,
                _ => {}
            }
        }
    }
    // A promoted definition must not raise the cutoff for other candidates.
    let threshold = scores.values().copied().fold(0.0_f32, f32::max).min(best) * MIN_RELATIVE_SCORE;
    let total = semantic.len();
    let mut ranked = semantic
        .into_iter()
        .filter(|chunk| scores[chunk] >= threshold)
        .map(|chunk| {
            let score = scores[&chunk]
                * path_penalty(
                    &source_chunks[chunk].file_path,
                    origins[chunk].1.inline_test,
                );
            (chunk, score)
        })
        .collect::<Vec<_>>();
    // Stable sorting preserves semantic rank for equal final scores.
    ranked.sort_by(|left, right| right.1.total_cmp(&left.1));
    if intent.terms.len() > 1 && ranked.len() > 1 {
        // Keep the reference distribution fixed. Otherwise adding weaker candidates
        // changes the rarity and agreement of even the strongest existing results.
        let reference = &ranked[..ranked.len().min(REFERENCE_DEPTH)];
        let best_similarity = reference
            .iter()
            .map(|(index, _)| similarities[*index])
            .fold(f32::NEG_INFINITY, f32::max);
        let best_lexical = reference
            .iter()
            .map(|(index, _)| origins[*index].1.lexical_score)
            .fold(0.0_f32, f32::max);
        let mut weights = [(0.0_f32, 0.0_f32); u64::BITS as usize];
        let term_count = intent.terms.len().min(weights.len());
        let weights = &mut weights[..term_count];
        for (position, (nearby, field)) in weights.iter_mut().enumerate() {
            let bit = 1 << position;
            let mut neighbors = 0;
            let mut documents = 0;
            for &(index, _) in reference {
                let matched = &origins[index].1;
                neighbors += usize::from(matched.nearby_terms & bit != 0);
                documents += usize::from(matched.fields.iter().any(|mask| mask & bit != 0));
            }
            *nearby = ((reference.len() + 1) as f32 / (neighbors + 1) as f32).ln();
            *field = Bm25Index::inverse_document_frequency(reference.len(), documents);
        }
        let mut leaders: [UniqueLeader<u32, usize>; 3] = Default::default();
        for &(index, _) in reference {
            for (leader, count) in leaders.iter_mut().zip(origins[index].1.focus_coverage) {
                leader.consider(count, index);
            }
        }
        let mut depth = reference.len();
        let mut extended = leaders.each_ref().map(|leader| UniqueLeader {
            best: leader.best,
            winner: None,
        });
        for (rank, &(index, _)) in ranked.iter().take(MAX_RERANK_DEPTH).enumerate().skip(depth) {
            let matched = &origins[index].1;
            let competitive = matched.lexical_score > 0.0
                && matched.lexical_score >= best_lexical * MIN_RELATIVE_SCORE;
            if competitive
                || matched
                    .focus_coverage
                    .iter()
                    .zip(&leaders)
                    .any(|(&count, leader)| count > 0 && count >= leader.best)
            {
                depth = rank + 1;
            }
            for (leader, count) in extended.iter_mut().zip(matched.focus_coverage) {
                leader.consider(count, index);
            }
        }
        let (head, tail) = ranked.split_at_mut(depth);
        let ceiling = head[0].1;
        let floor = tail.first().map_or(0.0, |entry| entry.1);
        let mut field_leader = UniqueLeader::default();
        for (rank, (index, score)) in head.iter_mut().enumerate() {
            let (file, matched) = &origins[*index];
            let mut distinctiveness = 0.0;
            let mut field_score = 0.0;
            for (position, &(nearby, field)) in weights.iter().enumerate() {
                let bit = 1 << position;
                if matched.nearby_terms & bit != 0 {
                    distinctiveness += nearby;
                }
                let frequency = matched
                    .fields
                    .iter()
                    .filter(|mask| **mask & bit != 0)
                    .count();
                field_score += field * Bm25Index::field_frequency(frequency);
            }
            field_leader.consider(field_score, rank);
            let similarity = similarities[*index];
            // Ranks discard margins. Use the weaker of the two signals relative to its
            // own best candidate, so a strong result in just one cannot earn full credit.
            let agreement = if best_lexical > 0.0 {
                let semantic = 10.0 * (similarity - best_similarity);
                let lexical = 3.0 * (matched.lexical_score / best_lexical - 1.0);
                semantic.min(lexical).min(0.0).exp()
            } else {
                0.0
            };
            *score = matched.refine(
                &intent,
                &files[*file].relative_path,
                similarity,
                *score,
                agreement,
                distinctiveness,
            );
            let winners = if rank < REFERENCE_DEPTH {
                &leaders
            } else {
                &extended
            };
            for (leader, weight) in winners.iter().zip([0.7, 0.7, 0.4]) {
                if leader.winner == Some(*index) {
                    *score += weight;
                }
            }
        }
        if let Some(rank) = field_leader.winner {
            head[rank].1 += 0.3;
        }
        head.sort_by(|left, right| right.1.total_cmp(&left.1));
        // Keep public scores comparable with the untouched tail, without filtering twice.
        let best = head[0].1;
        for (_, score) in head {
            *score = floor + (ceiling - floor) * ((*score - best) / RETRIEVAL_WEIGHT).exp();
        }
    }
    // Keep global ranks for representative selection, but encode competing methods and
    // read ranges only for the requested page, after all retrieval scores are final.
    let has_more = ranked.len() > page.end;
    let mut chunks = Vec::new();
    for (rank, (index, score)) in ranked.into_iter().enumerate().take(page.end).skip(page.start) {
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        let (file, matched) = &mut origins[index];
        let line = if rank < REFERENCE_DEPTH {
            matched.select_line(embedder, &query_vector)?
        } else {
            matched.display_line
        };
        let source = &source_chunks[index];
        chunks.push(RankedChunk {
            file: *file,
            start_line: source.start_line,
            end_line: source.end_line,
            read_range: match matched
                .read_ranges
                .iter()
                .find(|(number, _)| *number == line)
            {
                Some((_, choice)) => read_range(choice, &intent, Some((embedder, &query_vector)))?,
                None => None,
            },
            line,
            lines: std::mem::take(&mut matched.lines),
            score,
        });
    }
    Ok(RankedChunks {
        chunks,
        has_more,
        total,
    })
}

fn similarity(embedder: &StaticEmbedder, query: &[f32], text: &str) -> Result<f32> {
    let vector = embedder.encode_one(text)?;
    Ok(query.iter().zip(vector).map(|(a, b)| a * b).sum())
}

/// A file's matching chunks, each with its matching lines and similarity to the query.
fn index_matches(
    embedder: &StaticEmbedder,
    query_vector: &[f32],
    position: usize,
    file: &MatchedFile<'_>,
    intent: &Intent,
    cancelled: &AtomicBool,
) -> Result<(IndexedFile, Vec<(ScoredChunk, f32)>)> {
    // Files of different project roots can share a relative path, and scoring groups chunks by path.
    let path = format!("{position}/{}", file.relative_path);
    let mut indexed = IndexedFile {
        chunks: Vec::new(),
        definitions: Vec::new(),
        lexical_documents: Vec::new(),
    };
    let source = file.read_source()?;
    let source_lines = source.lines().collect::<Vec<_>>();
    let similarity = |text: &str| similarity(embedder, query_vector, text);
    let mut matches = Vec::new();
    let rerank = intent.terms.len() > 1;
    let path_terms = if rerank {
        intent.term_mask(&file.relative_path)
    } else {
        0
    };
    // Adjacent chunks often overlap in context. Reuse only one window per file.
    let mut recent = [(0, 0); CONTEXT_LINES];
    for (position, (matched, mut chunk)) in candidates(file, &source, &source_lines, intent)
        .into_iter()
        .enumerate()
    {
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        let score = match &chunk.enclosing_function {
            Some(name) => similarity(&format!("{}\n{name}\n{}", chunk.file_path, chunk.content))?,
            None => similarity(&format!("{}\n{}", chunk.file_path, chunk.content))?,
        };
        let chunk_lines = chunk.content.lines().collect::<Vec<_>>();
        let mut best = f32::NEG_INFINITY;
        let mut closest = matched.closest;
        let mut focus = String::new();
        let mut best_context_hits = 0;
        // When the calls are identical, prefer the branch that names the query terms.
        let identical = matched.choices().len() > 1
            && matched.choices().windows(2).all(|pair| {
                source_lines.get(pair[0] - 1).map(|line| line.trim())
                    == source_lines.get(pair[1] - 1).map(|line| line.trim())
            });
        let repeated = identical && matched.role == MatchRole::Call;
        let select_line = rerank && matched.choices().len() > 1;
        let mut display_line = matched.closest;
        let mut display_best = ((0, 0), 0, f32::NEG_INFINITY);
        let mut refined_line = matched.closest;
        let mut refined_best = ((0, 0), 0, f32::NEG_INFINITY);
        let mut line_leader = UniqueLeader::default();
        let mut neighborhood = Neighborhood::default();
        let mut focus_terms = 0;
        let mut fields = [0; 3];
        let mut focus_role = MatchRole::Code;
        let mut focus_owner = None;
        let mut method_lines = Vec::new();
        for (choice, &line) in matched.choices().iter().enumerate() {
            let text = source_lines.get(line - 1).copied().unwrap_or_default();
            let words =
                crate::index::tokenize(&text[..text.floor_char_boundary(DESIRED_CHUNK_BYTES)]);
            let hits = intent
                .terms
                .iter()
                .filter(|term| words.contains(term))
                .count();
            let context = matched
                .contexts
                .binary_search_by_key(&line, |context| context.line)
                .ok()
                .and_then(|index| matched.contexts.get(index));
            let test = context.and_then(|context| context.test);
            let mut local = if matches!(
                matched.role,
                MatchRole::Definition
                    | MatchRole::PartialDefinition
                    | MatchRole::Parameter
                    | MatchRole::Implementation
            ) {
                text.trim().to_owned()
            } else {
                let start = test.map_or(chunk.start_line, |(first, _)| first.max(chunk.start_line));
                let lines = chunk_lines
                    .get(start - chunk.start_line..)
                    .unwrap_or_default();
                line_context(lines, start, matched.choices(), line)
            };
            let branch = context
                .and_then(|context| context.branch.clone())
                .and_then(|range| source.get(range));
            if let Some(context) = branch
                && local.len() + context.len() <= DESIRED_CHUNK_BYTES
                && !local.contains(context)
            {
                local.push('\n');
                local.push_str(context);
            }
            let context_hits = if matched.choices().len() > 1 && branch.is_some() {
                let terms = crate::index::tokenize(
                    &local[..local.floor_char_boundary(DESIRED_CHUNK_BYTES)],
                );
                intent
                    .terms
                    .iter()
                    .filter(|term| terms.contains(term) && !words.contains(term))
                    .count()
            } else {
                0
            };
            local.push('\n');
            local.push_str(&words.join(" "));
            // Test outcomes usually follow the call. Stop before the next case.
            if intent.tests {
                let mut following = 5;
                if let Some((first, last)) = test {
                    following = following.min(last.saturating_sub(line));
                    if matches!(
                        chunk.language.as_deref(),
                        Some("javascript" | "typescript" | "tsx")
                    ) && let Some(title) = source_lines.get(first - 1)
                        && local.len() + title.len() <= DESIRED_CHUNK_BYTES
                        && !local.contains(*title)
                    {
                        local.push('\n');
                        local.push_str(title);
                    }
                }
                for (offset, next) in source_lines.iter().skip(line).take(following).enumerate() {
                    if next.trim().is_empty()
                        || matched.lines.binary_search(&(line + 1 + offset)).is_ok()
                        || local.len() + next.len() > DESIRED_CHUNK_BYTES
                    {
                        break;
                    }
                    local.push('\n');
                    local.push_str(next);
                }
            }
            // Trait implementations share the trait name but differ in the target type.
            let term_weight = if matched.role == MatchRole::Implementation {
                0.15
            } else {
                0.05
            };
            let local_score = similarity(&local)? + term_weight * (hits + context_hits) as f32;
            let branch_hits = if repeated { context_hits } else { 0 };
            let role = context.map_or(MatchRole::Code, |context| context.role);
            let owner = context.and_then(|context| source.get(context.owner.clone()?));
            let (line_terms, abbreviations) = if rerank {
                intent.term_masks(text)
            } else {
                (0, 0)
            };
            let nearby = if rerank {
                intent.nearby_terms(&source_lines, line, context, &mut recent)
            } else {
                Neighborhood::default()
            };
            let owner_terms = if rerank {
                owner.map_or(0, |name| intent.term_mask(name))
            } else {
                0
            };
            if select_line {
                // For identical calls, a matching guard is stronger evidence than nearby statements.
                let condition_hits = if identical {
                    context.map_or(0, |context| context.condition_hits)
                } else {
                    0
                };
                let branch_hits = (condition_hits, branch_hits);
                let owner_hits = owner
                    .filter(|_| identical)
                    .map_or(0, |name| intent.coverage(name));
                let on_header = context.is_some_and(|context| context.on_header);
                let score = intent.display_score(role, on_header, line_terms, local_score);
                let key = (branch_hits, owner_hits, score);
                if key > display_best {
                    display_line = line;
                    display_best = key;
                }
                let score = score + 0.03 * abbreviations.count_ones() as f32;
                if let Some(method) = matched.methods.get(choice) {
                    let priority = (branch_hits, owner_hits);
                    let current = (refined_best.0, refined_best.1);
                    if priority > current {
                        method_lines.clear();
                    }
                    if priority >= current {
                        method_lines.push((method, line, score));
                    }
                }
                let key = (branch_hits, owner_hits, score);
                if key > refined_best {
                    refined_line = line;
                    refined_best = key;
                }
                let coverage = (owner_terms | nearby.scoped).count_ones();
                line_leader.consider((branch_hits, owner_hits, coverage), (line, score));
            }
            // Display evidence must never change the context indexed for retrieval.
            if (branch_hits, local_score) > (best_context_hits, best) {
                focus_terms = path_terms | line_terms | owner_terms;
                fields = [owner_terms, line_terms, owner_terms | nearby.scoped];
                neighborhood = nearby;
                focus_role = role;
                focus_owner = owner;
                best_context_hits = branch_hits;
                closest = line;
                best = local_score;
                focus = local;
            }
        }
        if let Some((line, score)) = line_leader.winner {
            let adjusted = score + 0.04;
            if adjusted > refined_best.2 || (adjusted == refined_best.2 && line < refined_line) {
                refined_line = line;
            }
        }
        let mut methods = Vec::new();
        for group in method_lines.chunk_by(|left, right| left.0 == right.0) {
            let mut best = f32::NEG_INFINITY;
            let mut selected = refined_line;
            for &(_, line, mut score) in group {
                if line_leader.winner.is_some_and(|(winner, _)| winner == line) {
                    score += 0.04;
                }
                if score > best {
                    best = score;
                    selected = line;
                }
            }
            methods.push(MethodChoice {
                line: selected,
                score: best,
                text: group[0].0.text(&source),
            });
        }
        let mut coverage = 0;
        if rerank {
            let covered = intent.term_mask(&chunk.content) | focus_terms;
            coverage = covered.count_ones() as usize;
            if intent.terms.len() > u64::BITS as usize {
                let text = &chunk.content;
                let words =
                    crate::index::tokenize(&text[..text.floor_char_boundary(DESIRED_CHUNK_BYTES)]);
                coverage += intent
                    .terms
                    .iter()
                    .skip(u64::BITS as usize)
                    .filter(|term| words.contains(term))
                    .count();
            }
        }
        let evidence = ScoredChunk {
            lines: matched.lines,
            read_ranges: matched.read_ranges,
            methods,
            role: matched.role,
            inline_test: matched.inline_test,
            coverage,
            nearby_terms: neighborhood.nearby,
            fields,
            focus_coverage: [
                focus_terms.count_ones(),
                (focus_terms | neighborhood.local).count_ones(),
                (focus_terms | neighborhood.scoped).count_ones(),
            ],
            lexical_score: 0.0,
            display_line: if select_line { display_line } else { closest },
            refined_line: if select_line { refined_line } else { closest },
            focus_role,
            focus_owner_hits: focus_owner.map_or(0, |name| intent.coverage(name)),
        };
        matches.push((evidence, score * 0.6 + best * 0.4));
        let definitions = extract_definitions(std::slice::from_ref(&chunk));
        // Weight the selected context in BM25, never in symbol extraction.
        chunk.content.push('\n');
        chunk.content.push_str(&focus);
        let symbols = definitions
            .iter()
            .map(|definition| definition.symbol.as_str())
            .collect::<Vec<_>>();
        indexed
            .lexical_documents
            .push(chunk_document(&chunk, &symbols));
        indexed
            .definitions
            .extend(definitions.into_iter().map(|definition| IndexedDefinition {
                symbol: definition.symbol,
                chunk: position,
            }));
        indexed.chunks.push(Chunk {
            file_path: path.clone(),
            content: String::new(),
            enclosing_function: None,
            ..chunk
        });
    }
    Ok((indexed, matches))
}

fn line_context(lines: &[&str], start_line: usize, matches: &[usize], number: usize) -> String {
    let index = number - start_line;
    let Some(line) = lines.get(index) else {
        return String::new();
    };
    // After a nested block, prefer its opening statement to the closing
    // braces or a notification from an inner branch.
    let indent = line.len() - line.trim_start().len();
    let mut context = vec![*line];
    for (offset, previous) in lines[..index].iter().enumerate().rev() {
        let trimmed = previous.trim_start();
        if trimmed.is_empty() {
            break;
        }
        if previous.len() - trimmed.len() > indent || !trimmed.contains(char::is_alphanumeric) {
            continue;
        }
        if matches.binary_search(&(start_line + offset)).is_ok() {
            break;
        }
        context.push(previous);
        if context.len() == 4 {
            break;
        }
    }
    context.reverse();
    context.join("\n")
}

/// The code around a file's matches, each with its matching lines.
fn candidates(
    file: &MatchedFile<'_>,
    source: &str,
    source_lines: &[&str],
    intent: &Intent,
) -> Vec<(ChunkMatches, Chunk)> {
    let (chunks, tree) = if source.len() <= MAX_CHUNKED_FILE_BYTES {
        chunk_source_with_tree(
            source,
            &file.relative_path,
            detect_language(&file.absolute_path),
            DESIRED_CHUNK_BYTES,
        )
    } else {
        (Vec::new(), None)
    };
    let mut covered = vec![false; file.lines.len()];
    let mut output = Vec::new();
    let mut next_match = 0;
    let mut scopes = Vec::new();
    for mut chunk in chunks {
        // Two adjacent syntax nodes can share their boundary line.
        let first = next_match.max(file.lines.partition_point(|line| *line < chunk.start_line));
        let end = file.lines.partition_point(|line| *line <= chunk.end_line);
        next_match = end;
        if first < end {
            // Rust doc comments can be grouped with the previous function, even
            // though they describe the next one. Keep them if they matched.
            if chunk.language.as_deref() == Some("rust") {
                let trailing = chunk
                    .content
                    .lines()
                    .rev()
                    .take(chunk.end_line - file.lines[end - 1])
                    .take_while(|line| line.trim_start().starts_with("///"))
                    .count();
                if trailing > 0 {
                    chunk.end_line -= trailing;
                    chunk.content = chunk
                        .content
                        .lines()
                        .take(chunk.end_line - chunk.start_line + 1)
                        .collect::<Vec<_>>()
                        .join("\n");
                }
            }
            covered[first..end].fill(true);
            let lines = file.lines[first..end].to_vec();
            // The final representative can change during reranking, after the tree is dropped.
            let mut read_ranges = Vec::new();
            let mut preferred = Vec::new();
            let mut best = MatchRole::Code;
            let mut inline_test = false;
            let mut contexts = Vec::new();
            scopes.clear();
            if let Some(tree) = &tree {
                let mut scope_names = Vec::new();
                best = MatchRole::Comment;
                for (offset, &line) in lines.iter().enumerate() {
                    let span = file.spans.get(first + offset).copied().flatten();
                    let (mut role, scope) = span
                        .map(|span| match_role(tree, source, line - 1, span))
                        .unwrap_or((MatchRole::Code, None));
                    let mut owner = None;
                    let mut on_header = false;
                    if let Some(scope) = scope {
                        if let Some(receiver) = scope
                            .child_by_field_name("receiver")
                            .and_then(|node| source.get(node.byte_range()))
                            && !scope_names.contains(&receiver)
                        {
                            scope_names.push(receiver);
                            let words = crate::index::tokenize(receiver);
                            chunk
                                .enclosing_function
                                .get_or_insert_default()
                                .push_str(&format!(" {}", words.join(" ")));
                        }
                        if let Some(name) = scope.child_by_field_name("name") {
                            owner = Some(name.byte_range());
                            on_header = name.start_position().row + 1 == line;
                        }
                        if let Some(name) = owner.clone().and_then(|range| source.get(range)) {
                            if role == MatchRole::PartialDefinition
                                && intent.definition
                                && let Some((start, end)) = span
                                && let Some(hit) = source_lines
                                    .get(line - 1)
                                    .and_then(|text| text.get(start..end))
                                && intent.names_modifier(name, hit)
                            {
                                role = MatchRole::Definition;
                            }
                            if scope_names.last() != Some(&name) {
                                scope_names.push(name);
                            }
                        }
                        if chunk.language.as_deref() == Some("rust")
                            && scope.prev_named_sibling().is_some_and(|attr| {
                                attr.kind() == "attribute_item"
                                    && source
                                        .get(attr.byte_range())
                                        .is_some_and(|text| text.contains("test"))
                            })
                        {
                            inline_test = true;
                        }
                    }
                    let priority = intent.priority(role);
                    let branch = span
                        .filter(|_| priority == MatchRole::Call)
                        .and_then(|(column, _)| crate::chunk::call_context(tree, line - 1, column));
                    let test = scope
                        .filter(|_| intent.tests)
                        .and_then(|scope| crate::chunk::test_scope(scope, source));
                    let mut condition_hits = 0;
                    if let Some(text) = source_lines.get(line - 1) {
                        let indent = text.len() - text.trim_start().len();
                        let column = span.map_or(indent, |(start, _)| start.max(indent));
                        let mut scopes = read_scopes(
                            tree,
                            source,
                            tree_sitter::Point::new(line - 1, column),
                            ReadIntent {
                                condition: intent.read.condition && role == MatchRole::Call,
                                ..intent.read
                            },
                            |condition| intent.term_mask(condition) != 0,
                        );
                        if let Some((condition, range)) = scopes.condition.take()
                            && let Some(condition) = source.get(condition)
                        {
                            condition_hits = (intent.term_mask(condition)
                                & !intent.term_mask(text))
                            .count_ones();
                            // Never widen a smaller local scope just to include its guard.
                            let smallest = scopes.blocks.first().or(scopes.enclosing.as_ref());
                            if condition_hits > 0
                                && smallest.is_some_and(|outer| {
                                    outer.contains(range.start()) && outer.contains(range.end())
                                })
                            {
                                scopes.blocks.clear();
                                scopes.blocks.push(range);
                                scopes.enclosing = None;
                            }
                        }
                        if let Some(choice) =
                            intent.read_choice(line, role, test, scopes, source_lines)
                        {
                            read_ranges.push((line, choice));
                        }
                    }
                    if branch.is_some()
                        || test.is_some()
                        || role != MatchRole::Code
                        || (intent.terms.len() > 1 && scope.is_some())
                    {
                        contexts.push(LineContext {
                            line,
                            role,
                            owner,
                            on_header,
                            scope_rows: scope.map_or(0..source_lines.len(), |scope| {
                                scope.start_position().row..scope.end_position().row + 1
                            }),
                            branch,
                            condition_hits,
                            test,
                        });
                    }
                    if priority > best {
                        preferred.clear();
                        scopes.clear();
                        best = priority;
                    }
                    if priority == best && lines.len() > 1 {
                        preferred.push(line);
                        scopes.push(scope);
                    }
                }
                if !scope_names.is_empty() {
                    chunk
                        .enclosing_function
                        .get_or_insert_default()
                        .push_str(&format!(" {}", scope_names.join(" ")));
                }
                if preferred.len() == lines.len() {
                    preferred = Vec::new();
                }
            }
            // A shared method cannot distinguish lines. Comparing only complete
            // groups also avoids penalizing a line whose scope was not recognized.
            let methods = if intent.terms.len() > 1
                && scopes.windows(2).any(|pair| pair[0] != pair[1])
            {
                scopes
                    .iter()
                    .map(|scope| scope.and_then(MethodContext::from_scope))
                    .collect::<Option<Vec<_>>>()
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            output.push((
                ChunkMatches {
                    methods,
                    closest: preferred.first().copied().unwrap_or(file.lines[first]),
                    lines,
                    read_ranges,
                    preferred,
                    role: best,
                    inline_test,
                    contexts,
                },
                chunk,
            ));
        }
    }
    if covered.contains(&false) {
        // Windows do not overlap, or nearby matches would count the same lines several times, so
        // a match inside the previous window joins it.
        let mut window_end = 0;
        for (&line, _) in file
            .lines
            .iter()
            .zip(&covered)
            .filter(|(_, covered)| !**covered)
        {
            if line <= window_end {
                if let Some((window, _)) = output.last_mut() {
                    window.lines.push(line);
                }
                continue;
            }
            let start = line
                .saturating_sub(WINDOW_LINES + 1)
                .max(window_end)
                .min(source_lines.len());
            window_end = (line + WINDOW_LINES).min(source_lines.len());
            output.push((
                ChunkMatches {
                    closest: line,
                    lines: vec![line],
                    read_ranges: Vec::new(),
                    preferred: Vec::new(),
                    methods: Vec::new(),
                    role: MatchRole::Code,
                    inline_test: false,
                    contexts: Vec::new(),
                },
                Chunk {
                    file_path: file.relative_path.clone(),
                    start_line: start + 1,
                    end_line: window_end,
                    language: None,
                    enclosing_function: None,
                    content: source_lines[start..window_end].join("\n"),
                },
            ));
        }
    }
    output.sort_by_key(|(matches, _)| matches.lines.first().copied());
    output
}

#[cfg(test)]
mod representative_tests {
    use super::*;

    fn matching_chunk(path: &str, source: &str, pattern: &str, query: &str) -> ChunkMatches {
        let source_lines = source.lines().collect::<Vec<_>>();
        let file = MatchedFile {
            source: MatchSource::Text(source),
            relative_path: path.into(),
            absolute_path: path.into(),
            spans: source_lines
                .iter()
                .filter_map(|text| text.find(pattern))
                .map(|start| Some((start, start + pattern.len())))
                .collect(),
            lines: source_lines
                .iter()
                .enumerate()
                .filter_map(|(row, text)| text.contains(pattern).then_some(row + 1))
                .collect(),
        };
        let mut chunks = candidates(&file, source, &source_lines, &Intent::new(query));
        assert_eq!(chunks.len(), 1);
        chunks.pop().expect("one matching chunk").0
    }

    #[test]
    fn definition_and_delegation_have_different_candidates() {
        let source = "class Page {\n    Item find(String css) {\n        return Selector.find(css);\n    }\n    Item find(Filter filter) { return filter.first(); }\n}";
        let methods = matching_chunk(
            "Page.java",
            source,
            "find(",
            "Find the method that takes CSS",
        );
        assert_eq!(methods.choices(), [2, 5]);
        assert_eq!(methods.lines, [2, 3, 5]);
        let uses = matching_chunk(
            "Page.java",
            source,
            "find(",
            "Find where the method delegates to the selector",
        );
        assert_eq!(uses.choices(), [3]);
        assert_eq!(uses.lines, [2, 3, 5]);
        assert_eq!(
            matching_chunk("Page.java", source, "find(", "find").choices(),
            [2, 3, 5]
        );
    }

    #[test]
    fn match_span_distinguishes_body_from_name_and_documentation() {
        let source = "// parse(input)\nfunction wrapper() { return parse(input); }\nexport const parse = (input) => input;\n";
        let definition = matching_chunk("parser.ts", source, "parse", "definition of parse");
        assert_eq!(definition.choices(), [3]);
        let usage = matching_chunk(
            "parser.ts",
            source,
            "parse",
            "where the wrapper calls parse",
        );
        assert_eq!(usage.choices(), [2]);
        let docs = matching_chunk("parser.ts", source, "parse", "example in a comment");
        assert_eq!(docs.choices(), [1, 2, 3]);
    }

    #[test]
    fn definition_prefers_the_whole_name() {
        let source = "pub trait Read {}\npub trait ReadExt: Read {}\nimpl Read for File {}\n";
        let matches = matching_chunk("io.rs", source, "Read", "trait for reading bytes");
        assert_eq!(matches.choices(), [1]);
        assert_eq!(matches.lines, [1, 2, 3]);
        let usage = matching_chunk("io.rs", source, "Read", "implementation for files");
        assert_eq!(usage.choices(), [3]);
    }

    #[test]
    fn intent_targets_the_subject_before_the_relative_clause() {
        assert!(Intent::new("the call that selects a class for an item").calls);
        assert!(Intent::new("the class that stores an item").definition);
    }

    #[test]
    fn call_intent_distinguishes_arguments_and_longer_identifiers() {
        let source =
            "function run() {\n  register(parse).run();\n  parseOptions();\n  api.parse();\n}";
        let calls = matching_chunk("run.js", source, "parse", "where the parser is called");
        assert_eq!(calls.choices(), [4]);
        assert_eq!(calls.lines, [2, 3, 4]);
    }

    #[test]
    fn call_context_belongs_to_the_matching_branch_or_object() {
        let source = "if (ready &&\n    enabled) {\n  run();\n  for (const item of items) {\n    run();\n  }\n} else {\n  run();\n}\nconst result = {\n  data: run(),\n  ok: true\n};";
        let calls = matching_chunk("run.js", source, "run(", "where the code calls run");
        let contexts = calls
            .contexts
            .iter()
            .filter_map(|context| Some((context.line, source.get(context.branch.clone()?)?)))
            .collect::<Vec<_>>();
        assert_eq!(
            contexts,
            [
                (3, "(ready &&\n    enabled)"),
                (5, "(ready &&\n    enabled)"),
                (11, "{\n  data: run(),\n  ok: true\n}")
            ]
        );
    }

    #[test]
    fn callback_tests_keep_their_own_bounds() {
        let source = "it('one', () => {\n  run();\n});\nit('two', () => {\n  run();\n});";
        let calls = matching_chunk("run.test.js", source, "run", "the test call");
        let tests = calls.contexts.iter().filter_map(|context| context.test);
        assert_eq!(tests.collect::<Vec<_>>(), [(1, 3), (4, 6)]);
    }

    #[test]
    fn declarations_inside_wrappers_are_still_definitions() {
        for (path, source) in [
            ("api.ts", "const open = (() => driver.open()) as Factory;"),
            ("api.rs", "declare! { pub struct open {} }"),
        ] {
            let found = matching_chunk(path, source, "open", "definition of open");
            assert!(found.role == MatchRole::Definition);
        }
    }

    #[test]
    fn python_overload_is_not_the_implementation() {
        let source = "@typing.overload\ndef read(key: str) -> str: ...\ndef read(key):\n    return data[key]\n";
        let matches = matching_chunk("store.py", source, "read(", "implementation of read");
        assert_eq!(matches.choices(), [3]);
        assert_eq!(matches.lines, [2, 3]);
    }

    #[test]
    fn implementation_beats_signatures_and_references() {
        let source = "export function parse(x: string): number;\nexport function parse(x: number): number;\nexport function parse(x: any) {\n  return parseCore(x);\n}";
        let matches = matching_chunk("parse.ts", source, "parse", "implementation of parse");
        assert_eq!(matches.closest, 3);
        assert_eq!(matches.choices(), [3]);
        assert_eq!(matches.lines, [1, 2, 3, 4]);
    }

    #[test]
    fn definition_intent_keeps_all_calls_without_a_matching_header() {
        let source = "def run():\n    prepare(request)\n    prepare(response)\n";
        let matches = matching_chunk("app.py", source, "prepare", "where is prepare defined?");
        assert_eq!(matches.choices(), [2, 3]);
    }
}

#[test]
fn path_exclusions_are_not_positive_search_terms() {
    let query = ranking_query("find examples of parsing, excluding tests");
    let paths = path_penalty(&query, true);
    let penalty = |path: &str| paths(path, false);
    assert_eq!(penalty("tests/parser.rs"), 0.3);
    assert!(penalty("examples/parser.rs") > penalty("src/parser.rs"));
    assert_eq!(ranking_query("parse instead of examples").trim(), "parse");
    assert_eq!(ranking_query("tests for parsing"), "tests for parsing");
    assert_eq!(
        ranking_query("parse excluding tests and documentation examples").trim(),
        "parse"
    );
    assert_eq!(ranking_query("not tests_enabled"), "not tests_enabled");
    assert_eq!(ranking_query("exclude tests"), "exclude tests");
}
