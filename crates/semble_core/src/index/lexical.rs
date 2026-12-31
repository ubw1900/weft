//! Identifier tokenization and the definition index used for symbol lookup and boosts.

use std::{collections::HashMap, sync::LazyLock};

use regex::Regex;

use crate::Chunk;

use super::{IndexedDefinition, IndexedFile};

/// Case-sensitive declaration keywords across languages, allowing a qualified name (`defmodule A.B`),
/// followed by what upstream accepts after a declared name (not `type X,` in an import list).
static DECLARATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?m)(?:^|\s)(?:class|module|defmodule|def|interface|struct|enum|trait|type|func|function|object|fn|fun|package|namespace|protocol|record|typedef)\s+(?:[A-Za-z_][A-Za-z0-9_]*(?:\.|::))*([A-Za-z_][A-Za-z0-9_]*)(?:\s|[<({:\[;]|$)",
    )
    .expect("static declaration regex")
});

/// Go methods declare their name after the receiver: `func (s *Server) Serve(`, unlike a
/// function type's result (`func() Router`).
static GO_METHOD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)(?:^|\s)func\s*\([^)]*\)\s*([A-Za-z_][A-Za-z0-9_]*)\s*[\[(]")
        .expect("static Go method regex")
});

static BINDING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?m)^\s*(?:(?:export|default|declare|public|private|protected|static|pub(?:\([^)]*\))?)\s+)*(?:const|let|var|static)\s+([A-Za-z_][A-Za-z0-9_]*)\s*(?::[^:=\n][^=\n]*)?=",
    )
    .expect("static binding regex")
});

pub(crate) fn joined_compounds(query: &str) -> impl Iterator<Item = String> + '_ {
    query
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-')
        .filter(|word| word.trim_matches('-').contains('-'))
        .map(|word| word.replace('-', "").to_ascii_lowercase())
}

pub fn tokenize(text: &str) -> Vec<String> {
    let mut output = Vec::new();
    visit_tokens(text, |word| output.push(word.to_ascii_lowercase()));
    output
}

/// Visit the same words as `tokenize` in their original case, without allocating per word.
pub(crate) fn visit_tokens(text: &str, mut visit: impl FnMut(&str)) {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if !bytes[index].is_ascii_alphabetic() && bytes[index] != b'_' {
            index += 1;
            continue;
        }
        let start = index;
        index += 1;
        while index < bytes.len() && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
        {
            index += 1;
        }
        visit_identifier(&text[start..index], &mut visit);
    }
}

/// Returns the lowercased identifier followed by its snake_case or camelCase parts.
pub(crate) fn split_identifier(token: &str) -> Vec<String> {
    let mut output = Vec::new();
    visit_identifier(token, |word| output.push(word.to_ascii_lowercase()));
    output
}

fn visit_identifier(token: &str, mut visit: impl FnMut(&str)) {
    visit(token);
    if token.contains('_') {
        let mut parts = token.split('_').filter(|part| !part.is_empty());
        if let (Some(first), Some(second)) = (parts.next(), parts.next()) {
            visit(first);
            visit(second);
            parts.for_each(visit);
        }
        return;
    }
    let bytes = token.as_bytes();
    let mut start = 0;
    for (offset, pair) in bytes.windows(2).enumerate() {
        let index = offset + 1;
        if pair[1].is_ascii_uppercase()
            && (pair[0].is_ascii_lowercase()
                || (pair[0].is_ascii_uppercase()
                    && bytes.get(index + 1).is_some_and(u8::is_ascii_lowercase)))
        {
            visit(&token[start..index]);
            start = index;
        }
    }
    if start > 0 {
        visit(&token[start..]);
    }
}

#[derive(Default)]
pub struct SymbolIndex {
    /// Symbol, case-sensitive like upstream (`Group` is not `group`) -> declaring chunks, in
    /// index order.
    chunks_by_symbol: HashMap<String, Vec<usize>>,
}

impl SymbolIndex {
    pub fn from_files(files: &mut [IndexedFile]) -> Self {
        let mut chunks_by_symbol = HashMap::<String, Vec<usize>>::new();
        let mut chunk_offset = 0;
        for file in files {
            for indexed in std::mem::take(&mut file.definitions) {
                let chunk = chunk_offset + indexed.chunk;
                let chunks = chunks_by_symbol.entry(indexed.symbol).or_default();
                if chunks.last() != Some(&chunk) {
                    chunks.push(chunk);
                }
            }
            chunk_offset += file.chunks.len();
        }
        Self { chunks_by_symbol }
    }

    /// Chunks that declare exactly `symbol`.
    pub fn defining_chunks(&self, symbol: &str) -> &[usize] {
        self.chunks_by_symbol.get(symbol).map_or(&[], Vec::as_slice)
    }
}

/// Folds simple English plurals so `events` matches `Event`.
pub(crate) fn normalize_word(word: &str) -> String {
    match word.strip_suffix('s') {
        Some(stem) if stem.len() >= 3 && !stem.ends_with('s') => stem.to_owned(),
        _ => word.to_owned(),
    }
}

/// Final identifier of a possibly qualified name: `Sinatra::Base` -> `Base`.
pub(crate) fn last_segment(query: &str) -> &str {
    query
        .rsplit([':', '.', '>', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or(query)
        .trim()
}

pub fn extract_definitions(chunks: &[Chunk]) -> Vec<IndexedDefinition> {
    let mut definitions = Vec::new();
    for (index, chunk) in chunks.iter().enumerate() {
        for captures in DECLARATION
            .captures_iter(&chunk.content)
            .chain(GO_METHOD.captures_iter(&chunk.content))
            .chain(BINDING.captures_iter(&chunk.content))
        {
            let Some(matched) = captures.get(1) else {
                continue;
            };
            // Forward declarations (`class Mutex;`) and imports (`import { type ZodError }`) name a
            // type defined elsewhere, and comments only mention one ("a variable of type absl::Mutex").
            let line_start = chunk.content[..matched.start()]
                .rfind('\n')
                .map_or(0, |at| at + 1);
            let line = chunk.content[line_start..matched.start()].trim_start();
            if chunk.content[matched.end()..].trim_start().starts_with(';')
                || ["//", "/*", "*", "--", "import "]
                    .iter()
                    .any(|marker| line.starts_with(marker))
                || line.starts_with('#') && !line.starts_with("#[")
            {
                continue;
            }
            definitions.push(IndexedDefinition {
                symbol: matched.as_str().to_owned(),
                chunk: index,
            });
        }
    }
    definitions
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(path: &str, content: &str) -> Chunk {
        Chunk {
            file_path: path.into(),
            start_line: 1,
            end_line: 1,
            language: Some("typescript".into()),
            content: content.into(),
            enclosing_function: None,
        }
    }

    #[test]
    fn tokenizer_preserves_and_splits_common_identifiers() {
        assert_eq!(
            tokenize("HTTPResponse parse_request"),
            vec![
                "httpresponse",
                "http",
                "response",
                "parse_request",
                "parse",
                "request"
            ]
        );
    }

    #[test]
    fn indexes_defining_chunks_case_sensitively() {
        let chunks = [
            chunk("tests/useState.test.ts", "function useState() {}"),
            chunk("src/hooks.ts", "export function useState<T>(value: T)\n"),
            chunk("src/other.ts", "useState(1)"),
            chunk("src/group.py", "def usestate(): pass"),
        ];
        let index = SymbolIndex::from_files(&mut [IndexedFile {
            definitions: extract_definitions(&chunks),
            lexical_documents: chunks
                .iter()
                .map(|chunk| super::super::lexical_document(&chunk.content))
                .collect(),
            chunks: chunks.to_vec(),
        }]);
        assert_eq!(index.defining_chunks("useState"), [0, 1]);
        assert_eq!(index.defining_chunks("usestate"), [3]);
        assert_eq!(last_segment("Sinatra::Base"), "Base");
    }

    #[test]
    fn extracts_declarations_across_languages() {
        let symbols = |content: &str| {
            extract_definitions(&[chunk("src/lib", content)])
                .into_iter()
                .map(|definition| definition.symbol)
                .collect::<Vec<_>>()
        };
        assert_eq!(symbols("pub(crate) async fn serve() {}"), ["serve"]);
        assert_eq!(
            symbols("func (s *Server) Serve(l net.Listener) error {"),
            ["Serve"]
        );
        assert!(symbols("setup: func() Router {").is_empty());
        assert_eq!(symbols("defmodule Phoenix.Router do"), ["Router"]);
        assert_eq!(symbols("  def self.call(env)"), ["call"]);
        assert_eq!(symbols("data class User(val id: Int)"), ["User"]);
        assert_eq!(
            symbols("export const seasonalBanner = {"),
            ["seasonalBanner"]
        );
        assert!(symbols("class Mutex;").is_empty());
        assert!(symbols("static const Mutex::MuHow kShared = &kSharedS;").is_empty());
        assert!(symbols("// a variable of type absl::Mutex which").is_empty());
        assert!(symbols("import { type ZodError } from \"./errors\";\n  type Issue,").is_empty());
        assert_eq!(
            symbols("#[derive(Debug)] struct Point {}\n# class Draft\nstruct Line {"),
            ["Point", "Line"]
        );
    }
}
