//! Recursive Tree-sitter boundary selection and public chunk construction.

use std::{
    collections::{HashSet, VecDeque},
    sync::{Arc, Mutex},
};

use sha2::{Digest, Sha256};
use tree_sitter::{Node, Point, Tree};

use crate::{language::parser_for, types::Chunk};

use super::{ChunkBoundary, boundary::merge_adjacent, line_boundaries};

const MAX_DEPTH: usize = 500;
const MIN_CHUNK_BYTES: usize = 50;
const MAX_ENCLOSING_LINES: usize = 200;
const MAX_CACHED_FILES: usize = 128;
const MAX_CACHE_BYTES: usize = 32 * 1024 * 1024;

struct CachedSyntax {
    digest: [u8; 32],
    language: Option<String>,
    desired: usize,
    tree: Option<Tree>,
    boundaries: Arc<[ChunkBoundary]>,
    weight: usize,
}

fn syntax_for(
    source: &str,
    language: Option<&str>,
    desired: usize,
) -> (Option<Tree>, Arc<[ChunkBoundary]>) {
    static CACHE: Mutex<VecDeque<CachedSyntax>> = Mutex::new(VecDeque::new());
    let digest: [u8; 32] = Sha256::digest(source.as_bytes()).into();
    let matches = |entry: &CachedSyntax| {
        entry.digest == digest && entry.language.as_deref() == language && entry.desired == desired
    };
    {
        let mut cache = CACHE.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(index) = cache.iter().position(matches)
            && let Some(entry) = cache.remove(index)
        {
            // Each worker needs its own shallow Tree copy, not a shared tree handle.
            let result = (entry.tree.clone(), entry.boundaries.clone());
            cache.push_front(entry);
            return result;
        }
    }

    let tree = language
        .and_then(parser_for)
        .and_then(|mut parser| parser.parse(source, None));
    let boundaries: Arc<[ChunkBoundary]> = tree
        .as_ref()
        .map(|tree| {
            merge_adjacent(split_node(tree.root_node(), desired, 0), desired, |node| {
                node.end - node.start
            })
        })
        .filter(|items| !items.is_empty())
        .unwrap_or_else(|| line_boundaries(source, desired))
        .into();

    // Tree-sitter exposes node counts, not allocation sizes, so the byte limit is an estimate.
    let nodes = tree
        .as_ref()
        .map_or(0, |tree| tree.root_node().descendant_count());
    let weight = source.len() + nodes * 128 + std::mem::size_of_val(boundaries.as_ref());
    if weight <= MAX_CACHE_BYTES {
        // Drop evicted trees after releasing the lock.
        let mut evicted = Vec::new();
        let mut cache = CACHE.lock().unwrap_or_else(|error| error.into_inner());
        // Another worker may have parsed identical content while the lock was released.
        if !cache.iter().any(matches) {
            let mut used = cache.iter().map(|entry| entry.weight).sum::<usize>();
            while cache.len() >= MAX_CACHED_FILES || used + weight > MAX_CACHE_BYTES {
                let Some(oldest) = cache.pop_back() else { break };
                used -= oldest.weight;
                evicted.push(oldest);
            }
            cache.push_front(CachedSyntax {
                digest,
                language: language.map(str::to_owned),
                desired,
                tree: tree.clone(),
                boundaries: boundaries.clone(),
                weight,
            });
        }
    }
    (tree, boundaries)
}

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
    let (tree, boundaries) = syntax_for(source, language, desired);
    let mut previous_start = 0;
    let mut start_line = 1;
    let chunks = boundaries
        .iter()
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
            "variable_declarator" | "assignment_expression" if assigns_function(scope) => scope
                .child_by_field_name("name")
                .or_else(|| scope.child_by_field_name("left")),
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

fn assigns_function(scope: Node<'_>) -> bool {
    let Some(mut value) = scope
        .child_by_field_name("value")
        .or_else(|| scope.child_by_field_name("right"))
    else {
        return false;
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
    matches!(value.kind(), "arrow_function" | "function_expression")
}

fn is_function(kind: &str) -> bool {
    matches!(
        kind,
        "function_item"
            | "function_definition"
            | "function_declaration"
            | "method_definition"
            | "method_declaration"
            | "generator_function_declaration"
    )
}

#[derive(Clone, Copy)]
pub(crate) struct ReadIntent {
    pub condition: bool,
    pub branches: bool,
    pub guards: bool,
    pub handlers: bool,
}

#[derive(Default)]
pub(crate) struct ReadScopes {
    pub incomplete: bool,
    pub enclosing: Option<std::ops::RangeInclusive<usize>>,
    pub signature_end: Option<Point>,
    pub blocks: Vec<std::ops::RangeInclusive<usize>>,
    pub related: Option<std::ops::RangeInclusive<usize>>,
    pub condition: Option<(std::ops::Range<usize>, std::ops::RangeInclusive<usize>)>,
}

fn previous_code(node: Node<'_>) -> Option<Node<'_>> {
    std::iter::successors(node.prev_named_sibling(), Node::prev_named_sibling)
        .find(|sibling| !sibling.is_extra() || sibling.has_error())
}

fn guarded_arms(arm: Node<'_>, source: &str) -> Option<std::ops::RangeInclusive<usize>> {
    let pattern = arm.child_by_field_name("pattern")?;
    let base = source.get(pattern.child(0)?.byte_range())?;
    let same_pattern = |sibling: Node<'_>| {
        if sibling.kind() != "match_arm" || sibling.has_error() {
            return None;
        }
        let pattern = sibling.child_by_field_name("pattern")?;
        (source.get(pattern.child(0)?.byte_range())? == base)
            .then(|| pattern.child_by_field_name("condition").is_some())
    };
    let mut first = arm;
    while let Some(previous) = previous_code(first)
        && same_pattern(previous) == Some(true)
    {
        first = previous;
        if arm.end_position().row >= first.start_position().row + MAX_ENCLOSING_LINES {
            break;
        }
    }
    // The first unguarded arm ends the alternatives for this pattern.
    let mut last = arm;
    if pattern.child_by_field_name("condition").is_some() {
        for next in std::iter::successors(arm.next_named_sibling(), Node::next_named_sibling)
            .filter(|node| !node.is_extra() || node.has_error())
        {
            let Some(guarded) = same_pattern(next) else {
                break;
            };
            last = next;
            if !guarded
                || last.end_position().row >= first.start_position().row + MAX_ENCLOSING_LINES
            {
                break;
            }
        }
    }
    (first != last).then(|| {
        let end = last.end_position();
        first.start_position().row + 1..=end.row + usize::from(end.column != 0)
    })
}

fn alternative(branch: Node<'_>) -> Option<Node<'_>> {
    branch.child_by_field_name("alternative").or_else(|| {
        // Kotlin leaves the else keyword and its body unlabelled.
        if branch.kind() != "if_expression" {
            return None;
        }
        let mut cursor = branch.walk();
        branch
            .children(&mut cursor)
            .find(|child| child.kind() == "else")
    })
}

fn is_branch_root(node: Node<'_>, point: Point, intent: ReadIntent) -> bool {
    if !(intent.branches || intent.guards)
        || !matches!(node.kind(), "if_expression" | "if_statement")
    {
        return false;
    }
    let Some(otherwise) = alternative(node) else {
        return false;
    };
    if !intent.branches && point < otherwise.start_position() {
        return false;
    }
    // `else if` can be wrapped in an else_clause or be the direct alternative.
    !node.parent().is_some_and(|parent| {
        parent.kind() == "else_clause"
            || parent.child_by_field_name("alternative") == Some(node)
            || node
                .prev_sibling()
                .is_some_and(|previous| previous.kind() == "else")
    })
}

fn is_try(node: Node<'_>) -> bool {
    match node.kind() {
        "try_statement" | "try_with_resources_statement" => true,
        // Kotlin's try expression has handlers, Rust's postfix `?` does not.
        "try_expression" => node.child(0).is_some_and(|child| child.kind() == "try"),
        _ => false,
    }
}

fn is_block(kind: &str) -> bool {
    matches!(
        kind,
        "block" | "statement_block" | "statement_list" | "compound_statement"
    )
}

fn is_statement(node: Node<'_>) -> bool {
    !node.is_extra()
        && node.parent().is_some_and(|parent| {
            is_block(parent.kind()) || matches!(parent.kind(), "program" | "module" | "source_file")
        })
}

fn exit_condition(guard: Node<'_>) -> Option<Node<'_>> {
    if !matches!(guard.kind(), "if_expression" | "if_statement") || alternative(guard).is_some() {
        return None;
    }
    let condition = guard.child_by_field_name("condition")?;
    let mut exit = guard
        .child_by_field_name("consequence")
        .or_else(|| condition.next_named_sibling())?;
    while is_block(exit.kind()) || exit.kind() == "expression_statement" {
        let last = exit.named_child_count().checked_sub(1)?;
        exit = exit.named_child(u32::try_from(last).ok()?)?;
        if exit.is_extra() {
            exit = previous_code(exit)?;
        }
    }
    matches!(
        exit.kind(),
        "return_expression"
            | "return_statement"
            | "throw_statement"
            | "throw_expression"
            | "raise_statement"
            | "break_statement"
            | "break_expression"
            | "continue_statement"
            | "continue_expression"
    )
    .then_some(condition)
}

fn initializer(node: Node<'_>) -> Option<(Node<'_>, Node<'_>)> {
    let (name, value) = match node.kind() {
        "let_declaration" if node.child_by_field_name("alternative").is_none() => (
            node.child_by_field_name("pattern")?,
            node.child_by_field_name("value")?,
        ),
        "lexical_declaration"
        | "variable_declaration"
        | "local_variable_declaration"
        | "declaration" => {
            let mut cursor = node.walk();
            let mut bindings = node
                .named_children(&mut cursor)
                .filter(|child| matches!(child.kind(), "variable_declarator" | "init_declarator"));
            let binding = bindings.next()?;
            if bindings.next().is_some() {
                return None;
            }
            let name = binding
                .child_by_field_name("name")
                .or_else(|| binding.child_by_field_name("declarator"))?;
            (name, binding.child_by_field_name("value")?)
        }
        "assignment" => (
            node.child_by_field_name("left")?,
            node.child_by_field_name("right")?,
        ),
        "short_var_declaration" => {
            let left = node.child_by_field_name("left")?;
            if left.named_child_count() != 1 {
                return None;
            }
            (left.named_child(0)?, node.child_by_field_name("right")?)
        }
        "property_declaration" => {
            let mut cursor = node.walk();
            let binding = node
                .named_children(&mut cursor)
                .find(|child| child.kind() == "variable_declaration")?;
            (binding.named_child(0)?, binding.next_named_sibling()?)
        }
        _ => return None,
    };
    (name.kind() == "identifier").then_some((name, value))
}

fn references<'a>(node: Node<'_>, source: &'a str) -> HashSet<&'a str> {
    let mut names = HashSet::new();
    let mut cursor = node.walk();
    // Bound work per hit even for generated one-line expressions.
    for _ in 0..128 {
        let current = cursor.node();
        let kind = current.kind();
        if matches!(kind, "identifier" | "shorthand_property_identifier")
            && !matches!(
                cursor.field_name(),
                Some("function" | "property" | "field" | "name" | "pattern")
            )
            && let Some(name) = source.get(current.byte_range())
        {
            names.insert(name);
        }
        if !current.is_extra()
            && !is_function(kind)
            && !matches!(
                kind,
                "arrow_function"
                    | "closure_expression"
                    | "lambda"
                    | "lambda_literal"
                    | "function_expression"
            )
            && cursor.goto_first_child()
        {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return names;
            }
        }
    }
    names
}

fn guarded_start(
    statement: Node<'_>,
    source: &str,
    relevant: &impl Fn(&str) -> bool,
) -> Option<usize> {
    let mut start = None;
    let mut names = None;
    let mut bindings = 0;
    let mut current = statement;
    while let Some(previous) = previous_code(current) {
        if previous.has_error() {
            break;
        }
        let node = if previous.kind() == "expression_statement" {
            previous.named_child(0)?
        } else {
            previous
        };
        if let Some(condition) = exit_condition(node) {
            if !relevant(source.get(condition.byte_range())?)
                && names
                    .get_or_insert_with(|| references(statement, source))
                    .is_disjoint(&references(condition, source))
            {
                break;
            }
            start = Some(previous.start_position().row + 1);
            if statement.end_position().row >= previous.start_position().row + MAX_ENCLOSING_LINES {
                break;
            }
        } else if bindings < 2
            && let Some((name, value)) = initializer(node)
        {
            // Follow only a simple local binding actually consumed by the following statement.
            let names = names.get_or_insert_with(|| references(statement, source));
            if !names.remove(source.get(name.byte_range())?) {
                break;
            }
            names.extend(references(value, source));
            bindings += 1;
        } else {
            break;
        }
        current = previous;
    }
    start
}

pub(crate) fn read_scopes(
    tree: &Tree,
    source: &str,
    point: Point,
    intent: ReadIntent,
    relevant_guard: impl Fn(&str) -> bool,
) -> ReadScopes {
    let row = point.row;
    let node = tree
        .root_node()
        .named_descendant_for_point_range(point, point);
    let mut scopes = ReadScopes::default();
    let mut found_chain = false;
    let mut found_handler = false;
    for scope in std::iter::successors(node, Node::parent) {
        let kind = scope.kind();
        if scope.has_error() {
            scopes.incomplete = scopes.related.is_none()
                || (intent.handlers && is_try(scope))
                || (intent.branches && matches!(kind, "if_statement" | "if_expression"));
            break;
        }
        let first = scope.start_position().row + 1;
        let end = scope.end_position();
        let last = end.row + usize::from(end.column != 0);
        if last <= row {
            continue;
        }
        let fits = last < first + MAX_ENCLOSING_LINES;
        if is_function(kind)
            || matches!(
                kind,
                "struct_item"
                    | "enum_item"
                    | "trait_item"
                    | "impl_item"
                    | "type_item"
                    | "class_declaration"
                    | "class_definition"
                    | "interface_declaration"
                    | "enum_declaration"
                    | "type_alias_declaration"
                    | "type_declaration"
                    | "type_spec"
                    | "struct_specifier"
                    | "class_specifier"
                    | "enum_specifier"
                    | "constructor_declaration"
                    | "arrow_function"
                    | "function_expression"
                    | "export_statement"
                    | "decorated_definition"
            )
            || (matches!(kind, "variable_declarator" | "assignment_expression")
                && assigns_function(scope))
        {
            let body = scope
                .child_by_field_name("body")
                .map(|body| body.start_position());
            let before_body = body.is_some_and(|start| point < start);
            if before_body && is_function(kind) {
                scopes.signature_end = body;
            }
            let header = first == row + 1 || before_body;
            if header {
                scopes.blocks.clear();
            }
            if header || fits {
                scopes.enclosing = Some(first..=last);
            }
            break;
        }
        // Prefer the nearest requested handler chain over a local guard inside one branch.
        let related = if intent.handlers && !found_handler && is_try(scope) {
            found_handler = true;
            Some(first..=last)
        } else if !found_chain && !found_handler && is_branch_root(scope, point, intent) {
            found_chain = true;
            Some(first..=last)
        } else if !found_handler && !found_chain && kind == "match_arm" {
            let arms = guarded_arms(scope, source);
            found_chain = arms.is_some();
            arms
        } else if intent.guards && scopes.related.is_none() && fits && is_statement(scope) {
            guarded_start(scope, source, &relevant_guard).map(|start| start..=last)
        } else {
            None
        };
        if let Some(range) = related {
            if *range.end() >= *range.start() + MAX_ENCLOSING_LINES {
                // A clipped range would hide the guard or handler the query needs.
                scopes.incomplete = true;
                break;
            }
            scopes.related = Some(range);
        }
        // The condition governs the consequence, not a sibling else branch.
        if intent.condition
            && scopes.condition.is_none()
            && matches!(kind, "if_expression" | "if_statement")
            && let Some(body) = scope.child_by_field_name("consequence")
            && body.start_position() <= point
            && point < body.end_position()
            && let Some(condition) = scope.child_by_field_name("condition")
        {
            let end = body.end_position();
            let last = end.row + usize::from(end.column != 0);
            if first < last && last < first + MAX_ENCLOSING_LINES {
                scopes.condition = Some((condition.byte_range(), first..=last));
            }
        }
        // Leave room for the enclosing definition in the three candidates per hit.
        if scopes.blocks.len() < 2
            && fits
            && first < last
            && matches!(
                kind,
                "if_expression"
                    | "if_statement"
                    | "match_expression"
                    | "match_arm"
                    | "switch_statement"
                    | "switch_case"
                    | "case_statement"
                    | "case_clause"
                    | "for_expression"
                    | "for_statement"
                    | "for_in_statement"
                    | "while_expression"
                    | "while_statement"
                    | "loop_expression"
                    | "try_statement"
                    | "try_with_resources_statement"
                    | "catch_clause"
                    | "catch_block"
                    | "except_clause"
                    | "finally_clause"
                    | "finally_block"
                    | "closure_expression"
                    | "async_block"
                    | "unsafe_block"
                    | "block_expression"
                    | "let_declaration"
                    | "lexical_declaration"
                    | "local_variable_declaration"
                    | "expression_statement"
            )
        {
            let range = first..=last;
            if scopes.blocks.last() != Some(&range) {
                scopes.blocks.push(range);
            }
        }
    }
    scopes
}

fn enclosing_function(node: Node<'_>, start: usize, source: &str) -> Option<String> {
    for scope in std::iter::successors(Some(node), Node::parent) {
        if !is_function(scope.kind()) {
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
