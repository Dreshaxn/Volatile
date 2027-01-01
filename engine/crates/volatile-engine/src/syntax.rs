/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/
//! Small helpers for walking Tree-sitter's Python syntax trees.

use tree_sitter::{Node, Parser, Tree};

use crate::error::{EngineError, EngineResult, ErrorCode};

pub fn parse(source: &str) -> EngineResult<Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .map_err(|error| EngineError::new(ErrorCode::Internal, error.to_string()))?;
    parser
        .parse(source, None)
        .ok_or_else(|| EngineError::new(ErrorCode::Internal, "The parser returned no tree"))
}

pub fn children(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect()
}

pub fn text<'source>(node: Node<'_>, source: &'source str) -> &'source str {
    &source[node.byte_range()]
}

/// Calls `visit` for a node and everything below it, until it returns false for a subtree.
pub fn walk<'tree>(node: Node<'tree>, visit: &mut impl FnMut(Node<'tree>) -> bool) {
    if visit(node) {
        for child in children(node) {
            walk(child, visit);
        }
    }
}

/// The function or class inside an optional `decorated_definition`.
pub fn definition(node: Node<'_>) -> Option<Node<'_>> {
    match node.kind() {
        "function_definition" | "class_definition" => Some(node),
        "decorated_definition" => node.child_by_field_name("definition"),
        _ => None,
    }
}

/// The definition whose range, including decorators, is exactly `start..end`.
pub fn definition_at(tree: &Tree, start: usize, end: usize) -> Option<Node<'_>> {
    let mut node = tree
        .root_node()
        .named_descendant_for_byte_range(start, end)?;
    loop {
        if node.start_byte() == start && node.end_byte() == end && definition(node).is_some() {
            return Some(node);
        }
        node = node.parent()?;
    }
}

/// `a.b.c` as `["a", "b", "c"]`, or nothing when the object is not a plain name.
pub fn dotted(node: Node<'_>, source: &str) -> Option<Vec<String>> {
    match node.kind() {
        "identifier" => Some(vec![text(node, source).to_owned()]),
        "attribute" => {
            let mut path = dotted(node.child_by_field_name("object")?, source)?;
            path.push(text(node.child_by_field_name("attribute")?, source).to_owned());
            Some(path)
        }
        _ => None,
    }
}

/// The string statement that opens a module, class or function body.
pub fn docstring(body: Node<'_>) -> Option<Node<'_>> {
    let first = children(body)
        .into_iter()
        .find(|child| child.kind() != "comment")?;
    (first.kind() == "expression_statement"
        && first.named_child_count() == 1
        && first.named_child(0)?.kind() == "string")
        .then_some(first)
}

/// The text of a docstring without quotes and with the common indentation removed.
pub fn docstring_text(statement: Node<'_>, source: &str) -> String {
    let content = children(statement)
        .first()
        .map(|string| {
            children(*string)
                .into_iter()
                .filter(|part| part.kind() == "string_content")
                .map(|part| text(part, source))
                .collect::<String>()
        })
        .unwrap_or_default();
    let mut lines = content.lines();
    let first = lines.next().unwrap_or_default().trim().to_owned();
    let rest = lines.collect::<Vec<_>>();
    let indent = rest
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.len() - line.trim_start().len())
        .min()
        .unwrap_or(0);
    std::iter::once(first)
        .chain(
            rest.iter()
                .map(|line| line.get(indent..).unwrap_or_default().trim_end().to_owned()),
        )
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}
