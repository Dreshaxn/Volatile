/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/
//! What the other modules need to know about Python: its syntax trees and its built-in names.

use std::collections::BTreeSet;
use std::ops::Range;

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

/// Reads one definition of a file without parsing the rest, which keeps the cost independent of the
/// size of the file. There is no answer when the definition cannot be parsed on its own.
pub fn read_definition<T>(
    file: &str,
    range: &Range<usize>,
    read: impl FnOnce(Node<'_>, &str) -> Option<T>,
) -> EngineResult<Option<T>> {
    let source = &file[range.clone()];
    let line = file[..range.start].rfind('\n').map_or(0, |line| line + 1);
    let indent = &file[line..range.start];
    if indent.is_empty() {
        let tree = parse(source)?;
        return Ok(definition_at(&tree, 0, source.len()).and_then(|node| read(node, source)));
    }
    if !indent.trim().is_empty() {
        return Ok(None);
    }
    // A nested definition becomes valid on its own below a block with the same indentation.
    let wrapped = format!("if True:\n{indent}{source}");
    let start = wrapped.len() - source.len();
    let tree = parse(&wrapped)?;
    Ok(definition_at(&tree, start, wrapped.len()).and_then(|node| read(node, &wrapped)))
}

/// The definition whose range, including decorators, is exactly `start..end`.
fn definition_at(tree: &Tree, start: usize, end: usize) -> Option<Node<'_>> {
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

/// Where the call of a callee ends, which is when the call runs.
pub fn call_end(tree: &Tree, callee: &Range<usize>) -> Option<usize> {
    let mut node = tree
        .root_node()
        .named_descendant_for_byte_range(callee.start, callee.end)?;
    while node.kind() != "call" {
        node = node.parent()?;
    }
    Some(node.end_byte())
}

/// Constructs inside `function` that decide whether, or how often, the code at `range` runs.
pub fn conditions(tree: &Tree, range: &Range<usize>, function: &Range<usize>) -> Vec<&'static str> {
    let mut conditions = BTreeSet::new();
    let mut node: Option<Node<'_>> = tree
        .root_node()
        .named_descendant_for_byte_range(range.start, range.end);
    while let Some(current) = node {
        let Some(parent) = current.parent() else {
            break;
        };
        if current.byte_range() == *function {
            break;
        }
        let in_field = |field: &str| parent.child_by_field_name(field) == Some(current);
        let condition = match parent.kind() {
            // The condition itself always runs; only the branches depend on it.
            "if_statement" | "elif_clause" if !in_field("condition") => Some("branch"),
            "conditional_expression" | "case_clause" | "else_clause" => Some("branch"),
            "boolean_operator" if in_field("right") => Some("branch"),
            "for_statement" | "for_in_clause" if !in_field("right") => Some("loop"),
            "while_statement" => Some("loop"),
            "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression"
                if in_field("body") =>
            {
                Some("loop")
            }
            "except_clause" | "except_group_clause" => Some("error"),
            "lambda" | "function_definition" if parent.byte_range() != *function => {
                let is_own_body = parent
                    .parent()
                    .is_some_and(|outer| outer.byte_range() == *function);
                (!is_own_body).then_some("deferred")
            }
            _ => None,
        };
        conditions.extend(condition);
        node = Some(parent);
    }
    conditions.into_iter().collect()
}

/// Names that Python defines without an import.
pub fn is_builtin(name: &str) -> bool {
    const BUILTINS: &[&str] = &[
        "ArithmeticError",
        "AssertionError",
        "AttributeError",
        "BaseException",
        "BaseExceptionGroup",
        "BlockingIOError",
        "BrokenPipeError",
        "BufferError",
        "BytesWarning",
        "ChildProcessError",
        "ConnectionAbortedError",
        "ConnectionError",
        "ConnectionRefusedError",
        "ConnectionResetError",
        "DeprecationWarning",
        "EOFError",
        "Ellipsis",
        "EncodingWarning",
        "EnvironmentError",
        "Exception",
        "ExceptionGroup",
        "False",
        "FileExistsError",
        "FileNotFoundError",
        "FloatingPointError",
        "FutureWarning",
        "GeneratorExit",
        "IOError",
        "ImportError",
        "ImportWarning",
        "IndentationError",
        "IndexError",
        "InterruptedError",
        "IsADirectoryError",
        "KeyError",
        "KeyboardInterrupt",
        "LookupError",
        "MemoryError",
        "ModuleNotFoundError",
        "NameError",
        "None",
        "NotADirectoryError",
        "NotImplemented",
        "NotImplementedError",
        "OSError",
        "OverflowError",
        "PendingDeprecationWarning",
        "PermissionError",
        "ProcessLookupError",
        "RecursionError",
        "ReferenceError",
        "ResourceWarning",
        "RuntimeError",
        "RuntimeWarning",
        "StopAsyncIteration",
        "StopIteration",
        "SyntaxError",
        "SyntaxWarning",
        "SystemError",
        "SystemExit",
        "TabError",
        "TimeoutError",
        "True",
        "TypeError",
        "UnboundLocalError",
        "UnicodeDecodeError",
        "UnicodeEncodeError",
        "UnicodeError",
        "UnicodeTranslateError",
        "UnicodeWarning",
        "UserWarning",
        "ValueError",
        "Warning",
        "ZeroDivisionError",
        "__annotations__",
        "__builtins__",
        "__class__",
        "__debug__",
        "__dict__",
        "__doc__",
        "__file__",
        "__import__",
        "__loader__",
        "__module__",
        "__name__",
        "__package__",
        "__path__",
        "__qualname__",
        "__spec__",
        "abs",
        "aiter",
        "all",
        "anext",
        "any",
        "ascii",
        "bin",
        "bool",
        "breakpoint",
        "bytearray",
        "bytes",
        "callable",
        "chr",
        "classmethod",
        "compile",
        "complex",
        "copyright",
        "credits",
        "delattr",
        "dict",
        "dir",
        "divmod",
        "enumerate",
        "eval",
        "exec",
        "exit",
        "filter",
        "float",
        "format",
        "frozenset",
        "getattr",
        "globals",
        "hasattr",
        "hash",
        "help",
        "hex",
        "id",
        "input",
        "int",
        "isinstance",
        "issubclass",
        "iter",
        "len",
        "license",
        "list",
        "locals",
        "map",
        "max",
        "memoryview",
        "min",
        "next",
        "object",
        "oct",
        "open",
        "ord",
        "pow",
        "print",
        "property",
        "quit",
        "range",
        "repr",
        "reversed",
        "round",
        "set",
        "setattr",
        "slice",
        "sorted",
        "staticmethod",
        "str",
        "sum",
        "super",
        "tuple",
        "type",
        "vars",
        "zip",
    ];
    BUILTINS.binary_search(&name).is_ok()
}

#[cfg(test)]
mod tests {
    use super::is_builtin;

    #[test]
    fn builtins_are_sorted_for_binary_search() {
        for name in [
            "ArithmeticError",
            "Exception",
            "__name__",
            "abs",
            "len",
            "zip",
            "True",
        ] {
            assert!(is_builtin(name), "{name}");
        }
        assert!(!is_builtin("numpy"));
    }
}
