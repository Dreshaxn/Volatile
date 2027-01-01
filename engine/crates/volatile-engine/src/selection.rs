/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/
//! Turns an editor selection into learning roots, as specified in section 5 of CodeSomething's
//! analyzer V1 handoff.

use analysis::{Symbol, SymbolKind};
use serde::{Deserialize, Serialize};

use crate::error::{EngineError, EngineResult, ErrorCode};
use crate::syntax;
use crate::text::TextRange;
use crate::workspace::{WireSymbol, Workspace, relative_path, wire_id};

#[derive(Debug, Clone, Deserialize)]
pub struct SelectionInput {
    pub id: String,
    pub path: String,
    /// Absent when the whole file is selected.
    pub range: Option<TextRange>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SelectionIssue {
    /// Only comments, blank space or nothing definable was selected.
    NoSymbol,
    /// The selection cuts through several definitions, so choosing one would be a guess.
    AmbiguousRoot,
    /// The selected statement runs at import time and belongs to no function or class.
    ModuleCode,
    /// The selected range does not exist in the indexed text.
    InvalidRange,
    UnknownFile,
}

/// How the resolved symbols relate to what was selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SelectionMatch {
    /// The selection covers complete definitions.
    Exact,
    /// The selection is inside this definition.
    Enclosing,
    /// Every definition of a file.
    File,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectionMapping {
    pub selection_id: String,
    pub symbol_ids: Vec<String>,
    #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
    pub matched: Option<SelectionMatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue: Option<SelectionIssue>,
    /// Definitions to offer when the selection is ambiguous.
    pub candidates: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectionResult {
    pub mappings: Vec<SelectionMapping>,
    /// Every resolved symbol once, in definition order.
    pub roots: Vec<WireSymbol>,
    pub candidates: Vec<WireSymbol>,
}

pub fn resolve(
    workspace: &Workspace,
    selections: &[SelectionInput],
) -> EngineResult<SelectionResult> {
    let mut mappings = Vec::with_capacity(selections.len());
    let mut roots = Vec::<&Symbol>::new();
    let mut candidates = Vec::<&Symbol>::new();
    for selection in selections {
        let (mapping, symbols, offered) = resolve_one(workspace, selection)?;
        mappings.push(mapping);
        roots.extend(symbols);
        candidates.extend(offered);
    }
    let wire = |mut symbols: Vec<&Symbol>| {
        symbols.sort_by_key(|symbol| (&symbol.relative_path, symbol.byte_range.start));
        symbols.dedup_by_key(|symbol| &symbol.id);
        symbols
            .into_iter()
            .map(|symbol| workspace.wire_symbol(symbol))
            .collect::<EngineResult<Vec<_>>>()
    };
    Ok(SelectionResult {
        mappings,
        roots: wire(roots)?,
        candidates: wire(candidates)?,
    })
}

type Resolution<'workspace> = (
    SelectionMapping,
    Vec<&'workspace Symbol>,
    Vec<&'workspace Symbol>,
);

fn resolve_one<'workspace>(
    workspace: &'workspace Workspace,
    selection: &SelectionInput,
) -> EngineResult<Resolution<'workspace>> {
    let mapping = |symbols: Vec<&'workspace Symbol>, matched: SelectionMatch| {
        (
            SelectionMapping {
                selection_id: selection.id.clone(),
                symbol_ids: symbols.iter().map(|symbol| wire_id(&symbol.id)).collect(),
                matched: Some(matched),
                issue: None,
                candidates: Vec::new(),
            },
            symbols,
            Vec::new(),
        )
    };
    let failure = |issue: SelectionIssue, candidates: Vec<&'workspace Symbol>| {
        (
            SelectionMapping {
                selection_id: selection.id.clone(),
                symbol_ids: Vec::new(),
                matched: None,
                issue: Some(issue),
                candidates: candidates
                    .iter()
                    .map(|symbol| wire_id(&symbol.id))
                    .collect(),
            },
            Vec::new(),
            candidates,
        )
    };

    let path = relative_path(&selection.path)?;
    if !workspace.contains(&path) {
        return Ok(failure(SelectionIssue::UnknownFile, Vec::new()));
    }
    let source = workspace.source(&path)?;
    // A function defined inside another one cannot be rebuilt without its enclosing function.
    let symbols = workspace
        .analysis(&path)?
        .symbols
        .iter()
        .filter(|symbol| {
            symbol
                .parent
                .as_ref()
                .is_none_or(|parent| parent.kind == SymbolKind::Class)
                && !has_enclosing_function(workspace, symbol)
        })
        .collect::<Vec<_>>();

    let Some(range) = selection.range else {
        let outermost = symbols
            .into_iter()
            .filter(|symbol| symbol.parent.is_none())
            .collect::<Vec<_>>();
        return Ok(if outermost.is_empty() {
            failure(SelectionIssue::NoSymbol, Vec::new())
        } else {
            mapping(outermost, SelectionMatch::File)
        });
    };
    let (Some(start), Some(end)) = (
        source.lines.offset(&source.text, range.start),
        source.lines.offset(&source.text, range.end),
    ) else {
        return Ok(failure(SelectionIssue::InvalidRange, Vec::new()));
    };
    if end < start {
        return Err(EngineError::new(
            ErrorCode::InvalidParams,
            "A selection must not end before it starts",
        ));
    }

    let enclosing = |start: usize, end: usize| {
        symbols
            .iter()
            .copied()
            .filter(|symbol| symbol.byte_range.start <= start && end <= symbol.byte_range.end)
            .min_by_key(|symbol| symbol.byte_range.len())
    };
    if start == end {
        // A cursor in front of `def` means the definition on that line, not the class around it.
        let line = source.text[..start].rfind('\n').map_or(0, |line| line + 1);
        let rest = &source.text[start..];
        let cursor = if source.text[line..start].trim().is_empty() {
            start + (rest.len() - rest.trim_start_matches([' ', '\t']).len())
        } else {
            start
        };
        return Ok(match enclosing(cursor, cursor) {
            Some(symbol) => mapping(vec![symbol], SelectionMatch::Enclosing),
            None => failure(
                if is_module_code(&source.text, start, end)? {
                    SelectionIssue::ModuleCode
                } else {
                    SelectionIssue::NoSymbol
                },
                Vec::new(),
            ),
        });
    }

    let Some((start, end)) = significant_range(&source.text, start, end)? else {
        return Ok(failure(SelectionIssue::NoSymbol, Vec::new()));
    };
    let covered = symbols
        .iter()
        .copied()
        .filter(|symbol| start <= symbol.byte_range.start && symbol.byte_range.end <= end)
        .collect::<Vec<_>>();
    // Selecting a whole class must not also select each of its methods.
    let outermost = covered
        .iter()
        .copied()
        .filter(|symbol| {
            !covered.iter().any(|other| {
                other.id != symbol.id
                    && other.byte_range.start <= symbol.byte_range.start
                    && symbol.byte_range.end <= other.byte_range.end
            })
        })
        .collect::<Vec<_>>();
    let cut = symbols
        .iter()
        .copied()
        .filter(|symbol| {
            let overlaps = symbol.byte_range.start < end && start < symbol.byte_range.end;
            let contains = symbol.byte_range.start <= start && end <= symbol.byte_range.end;
            overlaps && !contains && !covered.iter().any(|other| other.id == symbol.id)
        })
        .collect::<Vec<_>>();
    if !cut.is_empty() {
        let mut candidates = outermost;
        candidates.extend(cut);
        return Ok(failure(SelectionIssue::AmbiguousRoot, candidates));
    }
    if !outermost.is_empty() {
        return Ok(mapping(outermost, SelectionMatch::Exact));
    }
    Ok(match enclosing(start, end) {
        Some(symbol) => mapping(vec![symbol], SelectionMatch::Enclosing),
        None => failure(SelectionIssue::ModuleCode, Vec::new()),
    })
}

fn has_enclosing_function(workspace: &Workspace, symbol: &Symbol) -> bool {
    let mut parent = symbol.parent.clone();
    while let Some(id) = parent {
        if id.kind != SymbolKind::Class {
            return true;
        }
        parent = workspace
            .project()
            .symbol(&id)
            .and_then(|symbol| symbol.parent.clone());
    }
    false
}

/// Shrinks a selection to the code in it. Comments and blank space do not count as code.
fn significant_range(
    source: &str,
    start: usize,
    end: usize,
) -> EngineResult<Option<(usize, usize)>> {
    let tree = syntax::parse(source)?;
    let mut range: Option<(usize, usize)> = None;
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        if node.end_byte() <= start || node.start_byte() >= end || node.kind() == "comment" {
            continue;
        }
        // Strings are split into quotes and content, but they are one token to a reader.
        if node.child_count() == 0 || node.kind() == "string" {
            if node.start_byte() < node.end_byte() && !syntax::text(node, source).trim().is_empty()
            {
                let first = node.start_byte().max(start);
                let last = node.end_byte().min(end);
                range = Some(range.map_or((first, last), |(low, high)| {
                    (low.min(first), high.max(last))
                }));
            }
            continue;
        }
        for index in 0..node.child_count() {
            pending.extend(node.child(index));
        }
    }
    Ok(range)
}

fn is_module_code(source: &str, start: usize, end: usize) -> EngineResult<bool> {
    let tree = syntax::parse(source)?;
    Ok(syntax::children(tree.root_node())
        .into_iter()
        .any(|statement| {
            statement.kind() != "comment"
                && statement.start_byte() <= start
                && end <= statement.end_byte()
        }))
}
