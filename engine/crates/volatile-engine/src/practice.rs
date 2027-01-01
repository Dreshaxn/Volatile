/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/
//! Edits and checks practice text without depending on the repository.
//!
//! A session keeps the original slice next to the practice files, so resetting a task, comparing
//! it or checking it works the same after the repository has moved on.

use std::collections::BTreeSet;
use std::ops::Range;

use analysis::receiver;
use serde::{Deserialize, Serialize};
use tree_sitter::{Node, Tree};

use crate::error::{EngineError, EngineResult, ErrorCode};
use crate::outline::{Facts, Parameter, bound_names, facts, header};
use crate::syntax::{children, definition, docstring, is_builtin, parse, text, walk};
use crate::text::{LineIndex, TextRange};

/// Marks where an implementation goes when the practice file does not even show its signature.
pub const TASK_MARKER: &str = "# volatile:task ";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Edit {
    /// Qualified name, such as `Service.create`.
    pub symbol: String,
    pub replacement: Replacement,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    tag = "kind"
)]
pub enum Replacement {
    /// The implementation from the reference text.
    Original,
    /// The signature with a body that raises until the learner replaces it.
    Stub {
        keep_docstring: bool,
        comments: Vec<String>,
    },
    /// Comments only: the learner decides on the definition itself.
    Omit { comments: Vec<String> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum EditOutcome {
    Replaced,
    /// The definition was gone, so the replacement was added where it belongs.
    Inserted,
    /// Neither the definition nor its class exists any more. The text is unchanged.
    NotFound,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppliedEdit {
    pub symbol: String,
    pub outcome: EditOutcome,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RenderResult {
    pub text: String,
    pub edits: Vec<AppliedEdit>,
}

/// Applies edits to `text`, taking signatures and originals from `reference`.
pub fn render(reference: &str, text: &str, edits: &[Edit]) -> EngineResult<RenderResult> {
    let reference_tree = parse(reference)?;
    let mut output = text.to_owned();
    let mut applied = Vec::with_capacity(edits.len());
    for edit in edits {
        let original = find(&reference_tree, reference, &edit.symbol).ok_or_else(|| {
            EngineError::new(
                ErrorCode::UnknownSymbol,
                format!("{} is not in the session's reference", edit.symbol),
            )
        })?;
        let replacement = replacement(original, reference, edit);
        let outcome = apply(&mut output, &edit.symbol, &replacement)?;
        applied.push(AppliedEdit {
            symbol: edit.symbol.clone(),
            outcome,
        });
    }
    Ok(RenderResult {
        text: output,
        edits: applied,
    })
}

fn replacement(node: Node<'_>, reference: &str, edit: &Edit) -> String {
    let inner = definition(node).expect("only definitions are found");
    let own_indent = indent_at(reference, node.start_byte());
    let body = inner.child_by_field_name("body");
    let body_indent = body
        .filter(|body| reference[inner.start_byte()..body.start_byte()].contains('\n'))
        .map(|body| indent_at(reference, body.start_byte()))
        .filter(|indent| indent.len() > own_indent.len())
        .unwrap_or_else(|| format!("{own_indent}    "));
    match &edit.replacement {
        Replacement::Original => reference[node.byte_range()].to_owned(),
        Replacement::Stub {
            keep_docstring,
            comments,
        } => {
            let mut output = reference[node.start_byte()..header(inner).end].to_owned();
            let mut line = |content: &str| {
                output.push('\n');
                if !content.is_empty() {
                    output.push_str(&body_indent);
                    output.push_str(content);
                }
            };
            if *keep_docstring && let Some(doc) = body.and_then(docstring) {
                line(text(doc, reference));
            }
            for comment in comments {
                line(&comment_line(comment));
            }
            // Raising in a class body would break the import of the whole file.
            line(if inner.kind() == "class_definition" {
                "pass"
            } else {
                "raise NotImplementedError"
            });
            output
        }
        Replacement::Omit { comments } => {
            let mut output = format!("{TASK_MARKER}{}", edit.symbol);
            for comment in comments {
                output.push('\n');
                output.push_str(&own_indent);
                output.push_str(&comment_line(comment));
            }
            output
        }
    }
}

fn comment_line(comment: &str) -> String {
    if comment.is_empty() {
        "#".to_owned()
    } else {
        format!("# {comment}")
    }
}

fn apply(output: &mut String, symbol: &str, replacement: &str) -> EngineResult<EditOutcome> {
    let tree = parse(output)?;
    let existing = find(&tree, output, symbol).map(|node| node.byte_range());
    let marker = find_marker(output, symbol);
    match (existing, marker) {
        (Some(definition), Some(marker)) => {
            // Work from the end, so that the first range stays valid.
            let (first, second) = if marker.start < definition.start {
                (marker.clone(), definition.clone())
            } else {
                (definition.clone(), marker.clone())
            };
            let is_marker_first = first == marker;
            let remove = |output: &mut String, range: Range<usize>| {
                output.replace_range(with_line_break(output, range), "");
            };
            if is_marker_first {
                output.replace_range(second, replacement);
                remove(output, first);
            } else {
                remove(output, second);
                output.replace_range(first, replacement);
            }
            Ok(EditOutcome::Replaced)
        }
        (Some(range), None) | (None, Some(range)) => {
            output.replace_range(range, replacement);
            Ok(EditOutcome::Replaced)
        }
        (None, None) => {
            let Some((parent, _)) = symbol.rsplit_once('.') else {
                let end = output.trim_end().len();
                output.replace_range(end.., &format!("\n\n\n{replacement}\n"));
                return Ok(EditOutcome::Inserted);
            };
            let Some(body) = find(&tree, output, parent)
                .and_then(definition)
                .and_then(|class| class.child_by_field_name("body"))
            else {
                return Ok(EditOutcome::NotFound);
            };
            let indent = indent_at(output, body.start_byte());
            output.insert_str(body.end_byte(), &format!("\n\n{indent}{replacement}"));
            Ok(EditOutcome::Inserted)
        }
    }
}

/// Extends a range over its indentation and the line break after it.
fn with_line_break(text: &str, range: Range<usize>) -> Range<usize> {
    let start = text[..range.start].rfind('\n').map_or(0, |line| line + 1);
    let start = if text[start..range.start].trim().is_empty() {
        start
    } else {
        range.start
    };
    let end = text[range.end..]
        .find('\n')
        .filter(|offset| text[range.end..range.end + offset].trim().is_empty())
        .map_or(range.end, |offset| range.end + offset + 1);
    start..end
}

fn indent_at(text: &str, offset: usize) -> String {
    let start = text[..offset].rfind('\n').map_or(0, |line| line + 1);
    text[start..offset]
        .chars()
        .take_while(|character| matches!(character, ' ' | '\t'))
        .collect()
}

/// The marker line and the comments that follow it without a gap.
fn find_marker(text: &str, symbol: &str) -> Option<Range<usize>> {
    let mut offset = 0;
    let mut range: Option<Range<usize>> = None;
    for line in text.split_inclusive('\n') {
        let content = line.trim();
        let start = offset + (line.len() - line.trim_start().len());
        offset += line.len();
        if let Some(range) = &mut range {
            if !content.starts_with('#') || content.starts_with(TASK_MARKER) {
                break;
            }
            range.end = start + content.len();
        } else if content.strip_prefix(TASK_MARKER) == Some(symbol) {
            range = Some(start..start + content.len());
        }
    }
    range
}

/// The last definition with a qualified name, which is the one Python uses.
fn find<'tree>(tree: &'tree Tree, source: &str, symbol: &str) -> Option<Node<'tree>> {
    let mut scope = tree.root_node();
    let mut found = None;
    for part in symbol.split('.') {
        let node = definitions(scope)
            .into_iter()
            .rfind(|node| name_of(*node, source) == Some(part))?;
        found = Some(node);
        scope = definition(node)?.child_by_field_name("body")?;
    }
    found
}

fn facts_about(tree: &Tree, source: &str, symbol: &str) -> Option<Facts> {
    let node = find(tree, source, symbol)?;
    let is_method = symbol
        .rsplit_once('.')
        .and_then(|(parent, _)| definition(find(tree, source, parent)?))
        .is_some_and(|parent| parent.kind() == "class_definition");
    let receiver = is_method.then(|| receiver(node, source)).flatten();
    facts(node, source, receiver)
}

/// Definitions in a scope, including those below `if` and `try` but not in other definitions.
fn definitions(scope: Node<'_>) -> Vec<Node<'_>> {
    let mut found = Vec::new();
    for child in children(scope) {
        walk(child, &mut |node| {
            if definition(node).is_some() {
                found.push(node);
                return false;
            }
            true
        });
    }
    found
}

fn name_of<'source>(node: Node<'_>, source: &'source str) -> Option<&'source str> {
    Some(text(definition(node)?.child_by_field_name("name")?, source))
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TextProblem {
    pub code: &'static str,
    /// The missing or unknown piece of text, if there is one.
    pub detail: String,
    pub range: TextRange,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SignatureDifference {
    pub code: &'static str,
    pub expected: String,
    pub actual: String,
    /// True when existing callers would fail, false when it only deserves a mention.
    pub is_breaking: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Inspection {
    pub problems: Vec<TextProblem>,
    pub found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range: Option<TextRange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual: Option<Facts>,
    pub expected: Facts,
    pub signature: Vec<SignatureDifference>,
    /// Calls of the original that the attempt does not make. A different approach may not need
    /// them, so this is a prompt for discussion and never a failure.
    pub unused_calls: Vec<String>,
    /// Definitions that the learner added.
    pub added_definitions: Vec<String>,
}

pub fn inspect(reference: &str, practice: &str, symbol: &str) -> EngineResult<Inspection> {
    let reference_tree = parse(reference)?;
    let expected = facts_about(&reference_tree, reference, symbol).ok_or_else(|| {
        EngineError::new(
            ErrorCode::UnknownSymbol,
            format!("{symbol} is not in the session's reference"),
        )
    })?;
    let tree = parse(practice)?;
    let lines = LineIndex::new(practice);
    let mut problems = syntax_problems(&tree, practice, &lines);
    let node = find(&tree, practice, symbol);
    let actual = facts_about(&tree, practice, symbol);
    if let Some(node) = node {
        // A name that the original leaves undefined as well is not the learner's mistake.
        let inherited = find(&reference_tree, reference, symbol)
            .map(|node| {
                undefined_names(&reference_tree, node, reference, &LineIndex::new(reference))
            })
            .unwrap_or_default();
        problems.extend(
            undefined_names(&tree, node, practice, &lines)
                .into_iter()
                .filter(|problem| inherited.iter().all(|other| other.detail != problem.detail)),
        );
    }

    let known = definitions(reference_tree.root_node())
        .into_iter()
        .filter_map(|node| name_of(node, reference))
        .collect::<BTreeSet<_>>();
    let added_definitions = definitions(tree.root_node())
        .into_iter()
        .filter_map(|node| name_of(node, practice))
        .filter(|name| !known.contains(name))
        .map(str::to_owned)
        .collect();
    Ok(Inspection {
        problems,
        found: node.is_some(),
        range: node.map(|node| lines.range(practice, &node.byte_range())),
        signature: actual
            .as_ref()
            .map(|actual| compare_signatures(&expected, actual))
            .unwrap_or_default(),
        unused_calls: actual
            .as_ref()
            .map(|actual| {
                expected
                    .calls
                    .iter()
                    .filter(|call| {
                        let is_shared = actual
                            .calls
                            .iter()
                            .any(|other| other.rsplit('.').next() == call.rsplit('.').next());
                        !is_shared && !is_builtin(call)
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default(),
        actual,
        expected,
        added_definitions,
    })
}

/// Finds a definition so that the editor can reveal it. Falls back to its task marker.
pub fn locate(practice: &str, symbol: &str) -> EngineResult<Option<TextRange>> {
    let tree = parse(practice)?;
    let lines = LineIndex::new(practice);
    Ok(find(&tree, practice, symbol)
        .map(|node| node.byte_range())
        .or_else(|| find_marker(practice, symbol))
        .map(|range| lines.range(practice, &range)))
}

/// Syntax errors for a text that belongs to no task.
pub fn check_syntax(source: &str) -> EngineResult<Vec<TextProblem>> {
    Ok(syntax_problems(
        &parse(source)?,
        source,
        &LineIndex::new(source),
    ))
}

fn syntax_problems(tree: &Tree, source: &str, lines: &LineIndex) -> Vec<TextProblem> {
    /// One mistake can produce many error nodes. The first few are the useful ones.
    const MAX_PROBLEMS: usize = 20;
    let mut problems = Vec::new();
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        if problems.len() >= MAX_PROBLEMS || !node.has_error() && !node.is_missing() {
            continue;
        }
        if node.is_missing() {
            problems.push(TextProblem {
                code: "missingSyntax",
                detail: node.kind().to_owned(),
                range: lines.range(source, &node.byte_range()),
            });
            continue;
        }
        if node.is_error() {
            // Underlining the rest of the file would hide where the mistake is.
            let first_line = text(node, source)
                .find('\n')
                .map_or(node.end_byte(), |offset| node.start_byte() + offset);
            problems.push(TextProblem {
                code: "syntaxError",
                detail: String::new(),
                range: lines.range(source, &(node.start_byte()..first_line)),
            });
            continue;
        }
        for index in (0..node.child_count()).rev() {
            pending.extend(node.child(index));
        }
    }
    problems
}

/// Names that neither the function, the module nor Python defines.
fn undefined_names(
    tree: &Tree,
    node: Node<'_>,
    source: &str,
    lines: &LineIndex,
) -> Vec<TextProblem> {
    let mut has_wildcard = false;
    walk(tree.root_node(), &mut |node| {
        has_wildcard |= node.kind() == "wildcard_import";
        !has_wildcard
    });
    // A wildcard import can define any name, and broken syntax turns keywords into names.
    if has_wildcard || node.has_error() {
        return Vec::new();
    }
    let known = bound_names(tree.root_node(), source);
    let mut reported = BTreeSet::new();
    let mut problems = Vec::new();
    walk(node, &mut |node| {
        if node.kind() == "identifier" {
            // `key` in `f(key=1)` and `size` in `box.size` are not looked up as names.
            let is_label = node.parent().is_some_and(|parent| match parent.kind() {
                "keyword_argument" => parent.child_by_field_name("name") == Some(node),
                "attribute" => parent.child_by_field_name("attribute") == Some(node),
                _ => false,
            });
            let name = text(node, source);
            if !is_label
                && !known.contains(name)
                && !is_builtin(name)
                && reported.insert(name.to_owned())
            {
                problems.push(TextProblem {
                    code: "undefinedName",
                    detail: name.to_owned(),
                    range: lines.range(source, &node.byte_range()),
                });
            }
        }
        true
    });
    problems
}

fn compare_signatures(expected: &Facts, actual: &Facts) -> Vec<SignatureDifference> {
    let mut differences = Vec::new();
    let mut add = |code, expected: String, actual: String, is_breaking| {
        differences.push(SignatureDifference {
            code,
            expected,
            actual,
            is_breaking,
        });
    };
    if expected.is_async != actual.is_async {
        add(
            "async",
            expected.signature.clone(),
            actual.signature.clone(),
            true,
        );
    }
    for decorator in &expected.decorators {
        if !actual.decorators.contains(decorator) {
            add("decorator", decorator.clone(), String::new(), true);
        }
    }

    let split = |facts: &Facts| {
        facts
            .parameters
            .iter()
            .filter(|parameter| parameter.kind == "positional")
            .cloned()
            .collect::<Vec<_>>()
    };
    let has = |facts: &Facts, kind: &str| {
        facts
            .parameters
            .iter()
            .any(|parameter| parameter.kind == kind)
    };
    let (wanted, given) = (split(expected), split(actual));
    for (position, parameter) in wanted.iter().enumerate() {
        match given.get(position) {
            Some(other) => {
                if other.name != parameter.name {
                    // Callers that pass this argument by keyword would fail.
                    add(
                        "parameterName",
                        parameter.name.clone(),
                        other.name.clone(),
                        false,
                    );
                }
                if parameter.default.is_some() && other.default.is_none() {
                    add("defaultMissing", describe(parameter), describe(other), true);
                } else if parameter.default != other.default {
                    add("default", describe(parameter), describe(other), false);
                }
            }
            None if has(actual, "args") => {}
            None => add("parameterMissing", describe(parameter), String::new(), true),
        }
    }
    for parameter in given.iter().skip(wanted.len()) {
        add(
            "parameterAdded",
            String::new(),
            describe(parameter),
            parameter.default.is_none(),
        );
    }
    let keywords = |facts: &Facts| {
        facts
            .parameters
            .iter()
            .filter(|parameter| parameter.kind == "keywordOnly")
            .cloned()
            .collect::<Vec<_>>()
    };
    for parameter in keywords(expected) {
        let is_accepted = actual
            .parameters
            .iter()
            .any(|other| other.name == parameter.name)
            || has(actual, "kwargs");
        if !is_accepted {
            add(
                "parameterMissing",
                describe(&parameter),
                String::new(),
                true,
            );
        }
    }
    for parameter in keywords(actual) {
        if !expected
            .parameters
            .iter()
            .any(|other| other.name == parameter.name)
        {
            add(
                "parameterAdded",
                String::new(),
                describe(&parameter),
                parameter.default.is_none(),
            );
        }
    }
    differences
}

fn describe(parameter: &Parameter) -> String {
    let mut output = parameter.name.clone();
    if let Some(annotation) = &parameter.annotation {
        output.push_str(": ");
        output.push_str(annotation);
    }
    if let Some(default) = &parameter.default {
        output.push_str(" = ");
        output.push_str(default);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    const REFERENCE: &str = "import re\n\n\n@cached\ndef clean(value: str, *, strict: bool = False) -> str:\n    \"\"\"Normalize text.\"\"\"\n    if strict:\n        raise ValueError(value)\n    return re.sub('a', 'b', value)\n\n\nclass Store:\n    size = 1\n\n    async def load(self, key):\n        # secret approach\n        return await self.fetch(key)\n\n    def one(self): return 1\n";

    fn edit(symbol: &str, replacement: Replacement) -> Edit {
        Edit {
            symbol: symbol.into(),
            replacement,
        }
    }

    fn apply_all(text: &str, edits: &[Edit]) -> String {
        render(REFERENCE, text, edits).unwrap().text
    }

    #[test]
    fn stubs_hide_the_body_and_restore_exactly() {
        let stub = |symbol: &str| {
            edit(
                symbol,
                Replacement::Stub {
                    keep_docstring: true,
                    comments: vec!["1. Step".into(), String::new()],
                },
            )
        };
        let practice = apply_all(
            REFERENCE,
            &[stub("clean"), stub("Store.load"), stub("Store.one")],
        );
        assert_eq!(
            practice,
            "import re\n\n\n@cached\ndef clean(value: str, *, strict: bool = False) -> str:\n    \"\"\"Normalize text.\"\"\"\n    # 1. Step\n    #\n    raise NotImplementedError\n\n\nclass Store:\n    size = 1\n\n    async def load(self, key):\n        # 1. Step\n        #\n        raise NotImplementedError\n\n    def one(self):\n        # 1. Step\n        #\n        raise NotImplementedError\n"
        );
        let restored = apply_all(
            &practice,
            &["clean", "Store.load", "Store.one"].map(|symbol| edit(symbol, Replacement::Original)),
        );
        assert_eq!(restored, REFERENCE);
    }

    #[test]
    fn omitted_definitions_can_be_written_reset_and_restored() {
        let omit = || {
            edit(
                "Store.load",
                Replacement::Omit {
                    comments: vec!["Contract".into()],
                },
            )
        };
        let practice = apply_all(REFERENCE, &[omit()]);
        assert!(practice.contains("    # volatile:task Store.load\n    # Contract\n"));
        assert!(!practice.contains("load(self") && !practice.contains("secret"));
        assert_eq!(
            apply_all(&practice, &[edit("Store.load", Replacement::Original)]),
            REFERENCE
        );

        // The learner writes the method below the marker and adds a helper elsewhere.
        let written = practice.replace(
            "    # Contract\n",
            "    # Contract\n    def load(self, key):\n        return helper(key)\n",
        ) + "\n\ndef helper(key):\n    return key\n";
        let reset = apply_all(&written, &[omit()]);
        assert_eq!(reset.matches(TASK_MARKER).count(), 1);
        assert!(!reset.contains("def load") && reset.contains("def helper"));
    }

    #[test]
    fn inserts_deleted_definitions_and_reports_missing_classes() {
        let without = "import re\n\nclass Store:\n    size = 1\n";
        let result = render(
            REFERENCE,
            without,
            &[
                edit("Store.one", Replacement::Original),
                edit("clean", Replacement::Original),
            ],
        )
        .unwrap();
        assert!(
            result
                .text
                .contains("    size = 1\n\n    def one(self): return 1\n")
        );
        assert!(result.text.contains("@cached\ndef clean"));
        let missing = render(REFERENCE, "", &[edit("Store.one", Replacement::Original)]).unwrap();
        assert_eq!(missing.edits[0].outcome, EditOutcome::NotFound);
        assert_eq!(missing.text, "");
    }

    #[test]
    fn inspects_attempts_without_requiring_the_same_text() {
        let attempt = "import re\n\n\n@cached\ndef clean(text: str, *, strict=False, extra):\n    parts = [p for p in text]\n    return missing.join(parts, sep=1) + other.thing(text).value\n";
        let result = inspect(REFERENCE, attempt, "clean").unwrap();
        assert!(result.found && !result.actual.unwrap().is_placeholder);
        assert_eq!(
            result
                .problems
                .iter()
                .map(|problem| problem.detail.as_str())
                .collect::<Vec<_>>(),
            ["missing", "other"]
        );
        assert_eq!(
            result
                .signature
                .iter()
                .map(|difference| (difference.code, difference.is_breaking))
                .collect::<Vec<_>>(),
            [("parameterName", false), ("parameterAdded", true)]
        );
        assert_eq!(result.unused_calls, ["re.sub"]);

        let broken = inspect(REFERENCE, "def clean(value:\n    return\n", "clean").unwrap();
        assert!(!broken.problems.is_empty());
        let absent = inspect(REFERENCE, "", "Store.load").unwrap();
        assert!(!absent.found);
    }
}
