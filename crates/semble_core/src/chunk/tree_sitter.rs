//! Recursive Tree-sitter boundary selection and public chunk construction.

use tree_sitter::{Node, Point, Tree};

use crate::{language::parser_for, types::Chunk};

use super::{ChunkBoundary, boundary::merge_adjacent, line_boundaries};

const MAX_DEPTH: usize = 500;
const MIN_CHUNK_BYTES: usize = 50;

pub fn chunk_source(
    source: &str,
    file_path: &str,
    language: Option<&str>,
    desired: usize,
) -> Vec<Chunk> {
    chunk_source_with_tree(source, file_path, language, desired).0
}

pub(crate) fn chunk_source_with_tree(
    source: &str,
    file_path: &str,
    language: Option<&str>,
    desired: usize,
) -> (Vec<Chunk>, Option<Tree>) {
    if source.trim().is_empty() {
        return (Vec::new(), None);
    }
    let tree = language
        .and_then(parser_for)
        .and_then(|mut parser| parser.parse(source, None));
    let boundaries = tree
        .as_ref()
        .map(|tree| {
            merge_adjacent(split_node(tree.root_node(), desired, 0), desired, |node| {
                node.end - node.start
            })
        })
        .filter(|items| !items.is_empty())
        .unwrap_or_else(|| line_boundaries(source, desired));
    let mut previous_start = 0;
    let mut start_line = 1;
    let chunks = boundaries
        .into_iter()
        .filter_map(|boundary| {
            let content = source.get(boundary.start..boundary.end)?.to_owned();
            start_line += source
                .get(previous_start..boundary.start)?
                .matches('\n')
                .count();
            previous_start = boundary.start;
            let enclosing_function = tree.as_ref().and_then(|tree| {
                let node = tree
                    .root_node()
                    .named_descendant_for_byte_range(boundary.start, boundary.end)?;
                enclosing_function(node, boundary.start, source)
            });
            let end_line = start_line + content.lines().count().saturating_sub(1);
            Some(Chunk {
                file_path: file_path.to_owned(),
                start_line,
                end_line,
                language: language.map(str::to_owned),
                content,
                enclosing_function,
            })
        })
        .collect();
    (chunks, tree)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum MatchRole {
    Comment,
    String,
    PartialIdentifier,
    Code,
    PartialCall,
    Call,
    Parameter,
    PartialDefinition,
    Definition,
    Implementation,
}

pub(crate) fn match_role<'tree>(
    tree: &'tree Tree,
    source: &str,
    row: usize,
    (start, end): (usize, usize),
) -> (MatchRole, Option<Node<'tree>>) {
    let point = Point { row, column: start };
    let node = tree
        .root_node()
        .named_descendant_for_point_range(point, point);
    let partial = node.is_some_and(|hit| {
        hit.kind().ends_with("identifier")
            && (hit.start_position() != point || hit.end_position().column > end)
    });
    let mut role = if partial {
        MatchRole::PartialIdentifier
    } else {
        MatchRole::Code
    };
    let mut seen_call = false;
    for scope in std::iter::successors(node, Node::parent) {
        if !seen_call
            && matches!(
                scope.kind(),
                "call" | "call_expression" | "method_invocation" | "method_call_expression"
            )
        {
            // In register(f).run(), f is an argument even though the outer callee spans it.
            seen_call = true;
            if let Some(callee) = scope
                .child_by_field_name("function")
                .or_else(|| scope.child_by_field_name("name"))
                && point < callee.end_position()
                && callee.start_position() < (Point { row, column: end })
            {
                role = if partial {
                    MatchRole::PartialCall
                } else {
                    MatchRole::Call
                };
            }
        }
        if matches!(scope.kind(), "arrow_function" | "function_expression")
            && scope.child_by_field_name("name").is_none()
        {
            return (role, Some(scope));
        }
        if scope.kind().ends_with("comment") {
            return (MatchRole::Comment, None);
        }
        if matches!(
            scope.kind(),
            "string" | "string_literal" | "template_string" | "interpreted_string_literal"
        ) {
            // A Python docstring is a standalone expression, not a value used by code.
            if scope.kind() == "string"
                && scope.parent().is_some_and(|parent| {
                    parent.kind() == "expression_statement" && parent.prev_named_sibling().is_none()
                })
            {
                return (MatchRole::Comment, None);
            }
            return (MatchRole::String, None);
        }
        let name = match scope.kind() {
            "variable_declarator" | "assignment_expression" => {
                let Some(mut value) = scope
                    .child_by_field_name("value")
                    .or_else(|| scope.child_by_field_name("right"))
                else {
                    continue;
                };
                while matches!(
                    value.kind(),
                    "as_expression" | "parenthesized_expression" | "satisfies_expression"
                ) {
                    let Some(inner) = value.named_child(0) else {
                        break;
                    };
                    value = inner;
                }
                if !matches!(value.kind(), "arrow_function" | "function_expression") {
                    continue;
                }
                scope
                    .child_by_field_name("name")
                    .or_else(|| scope.child_by_field_name("left"))
            }
            // Rust macro bodies are token trees, not parsed declarations.
            "token_tree" if !partial => node.filter(|hit| {
                hit.parent() == Some(scope)
                    && hit.prev_sibling().is_some_and(|keyword| {
                        matches!(
                            source.get(keyword.byte_range()),
                            Some("struct" | "enum" | "trait" | "fn")
                        )
                    })
            }),
            "impl_item" => scope.child_by_field_name("trait"),
            "class_declaration"
            | "class_definition"
            | "struct_item"
            | "trait_item"
            | "enum_item"
            | "interface_declaration" => scope.child_by_field_name("name"),
            _ if scope.child_by_field_name("parameters").is_some()
                && scope.child_by_field_name("body").is_some() =>
            {
                scope.child_by_field_name("name")
            }
            _ => continue,
        };
        if let Some(name) = name {
            let first = name.start_position();
            let last = name.end_position();
            if first.row == row && last.row == row && start < last.column && end > first.column {
                // Python overload stubs have a body node, unlike TypeScript signatures.
                if scope.kind() == "function_definition"
                    && scope.prev_named_sibling().is_some_and(|decorator| {
                        decorator.kind() == "decorator"
                            && source.get(decorator.byte_range()).is_some_and(|text| {
                                text == "@overload" || text.ends_with(".overload")
                            })
                    })
                {
                    return (MatchRole::Code, Some(scope));
                }
                let role = if scope.kind() == "impl_item" {
                    MatchRole::Implementation
                } else if start <= first.column && end >= last.column {
                    MatchRole::Definition
                } else {
                    MatchRole::PartialDefinition
                };
                return (role, Some(scope));
            }
            if first.row == row
                && scope
                    .child_by_field_name("parameters")
                    .is_some_and(|parameters| {
                        parameters.start_position() <= point && point < parameters.end_position()
                    })
            {
                return (MatchRole::Parameter, Some(scope));
            }
            return (role, Some(scope));
        }
    }
    (role, None)
}

pub(crate) fn call_context(
    tree: &Tree,
    row: usize,
    column: usize,
) -> Option<std::ops::Range<usize>> {
    let point = Point { row, column };
    let node = tree
        .root_node()
        .named_descendant_for_point_range(point, point);
    let branch = std::iter::successors(node, Node::parent)
        .take_while(|node| node.child_by_field_name("parameters").is_none())
        .find(|node| matches!(node.kind(), "if_statement" | "if_expression" | "pair"))?;
    if branch.kind() == "pair" {
        let object = branch.parent()?;
        return (object.start_position().row != object.end_position().row)
            .then(|| object.byte_range());
    }
    let condition = branch.child_by_field_name("condition")?;
    let body = branch.child_by_field_name("consequence")?;
    (body.start_position() <= point && point < body.end_position()).then(|| condition.byte_range())
}

pub(crate) fn test_scope(scope: Node<'_>, source: &str) -> Option<(usize, usize)> {
    let mut function = None;
    for node in std::iter::successors(Some(scope), Node::parent) {
        if node.kind() == "call_expression"
            && let Some(callee) = node.child_by_field_name("function")
            && let Some(name) = source.get(callee.byte_range())
            && matches!(name.split('.').next(), Some("it" | "test" | "specify"))
        {
            return Some((node.start_position().row + 1, node.end_position().row + 1));
        }
        if node.child_by_field_name("parameters").is_some()
            && node.child_by_field_name("name").is_some()
        {
            function.get_or_insert((node.start_position().row + 1, node.end_position().row + 1));
        }
    }
    function
}

fn enclosing_function(node: Node<'_>, start: usize, source: &str) -> Option<String> {
    for scope in std::iter::successors(Some(node), Node::parent) {
        if !matches!(
            scope.kind(),
            "function_item"
                | "function_definition"
                | "function_declaration"
                | "method_definition"
                | "method_declaration"
                | "generator_function_declaration"
        ) {
            continue;
        }
        let mut name = scope
            .child_by_field_name("name")
            .or_else(|| scope.child_by_field_name("declarator"))?;
        while let Some(inner) = name.child_by_field_name("declarator") {
            name = inner;
        }
        if name.end_byte() > start {
            return None;
        }
        let end = scope
            .child_by_field_name("parameters")
            .map(|parameters| parameters.end_byte())
            .filter(|end| *end <= start && *end <= name.start_byte() + 320)
            .unwrap_or(name.end_byte());
        return source.get(name.start_byte()..end).map(str::to_owned);
    }
    None
}

fn split_node(node: Node<'_>, desired: usize, depth: usize) -> Vec<ChunkBoundary> {
    if node.child_count() == 0
        || depth > MAX_DEPTH
        || node.end_byte().saturating_sub(node.start_byte()) < MIN_CHUNK_BYTES
    {
        return vec![ChunkBoundary {
            start: node.start_byte(),
            end: node.end_byte(),
        }];
    }
    let mut cursor = node.walk();
    let children = node.children(&mut cursor).collect::<Vec<_>>();
    let mut output = Vec::new();
    let mut index = 0;
    while index < children.len() {
        let child = children[index];
        index += 1;
        if child.end_byte().saturating_sub(child.start_byte()) > desired {
            output.extend(split_node(child, desired, depth + 1));
            continue;
        }
        let start = child.start_byte();
        let mut end = child.end_byte();
        // Summed child lengths, excluding gaps, as upstream semble groups them.
        let mut length = end - start;
        while index < children.len() {
            let next = children[index];
            let next_length = next.end_byte() - next.start_byte();
            if length + next_length > desired {
                break;
            }
            end = next.end_byte();
            length += next_length;
            index += 1;
        }
        output.push(ChunkBoundary { start, end });
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_chunks_keep_paths_lines_and_source_text() {
        let source =
            "fn first() {\n    println!(\"one\");\n}\n\nfn second() {\n    println!(\"two\");\n}\n";
        let chunks = chunk_source(source, "src/lib.rs", Some("rust"), 48);
        assert!(chunks.len() >= 2);
        assert_eq!(chunks[0].file_path, "src/lib.rs");
        assert_eq!(chunks[0].start_line, 1);
        assert!(chunks.iter().any(|chunk| chunk.content.contains("second")));
        assert!(chunks.iter().all(|chunk| !chunk.content.is_empty()));
    }

    #[test]
    fn unsupported_languages_fall_back_to_line_chunks() {
        let source = "alpha beta gamma\ndelta epsilon\nzeta eta theta\n";
        let chunks = chunk_source(source, "notes.unknown", None, 24);
        assert!(chunks.len() >= 2);
        assert_eq!(chunks[0].start_line, 1);
        assert_eq!(chunks.last().unwrap().end_line, 3);
    }

    #[test]
    fn multibyte_character_at_a_chunk_boundary_does_not_panic() {
        let source = "// 中文说明。";
        let chunks = chunk_source(source, "src/lib.rs", Some("rust"), 750);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].content, source);
        assert_eq!(chunks[0].start_line, 1);
        assert_eq!(chunks[0].end_line, 1);
    }
}
