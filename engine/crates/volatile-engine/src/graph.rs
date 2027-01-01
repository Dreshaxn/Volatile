/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/
//! Bounded questions about how symbols relate, for exploration and for planning.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use analysis::{DependencyEdge, Symbol, SymbolId, SymbolOwnership};
use serde::{Deserialize, Serialize};
use tree_sitter::Node;

use crate::error::{Cancellation, EngineResult};
use crate::rank::{EdgeKind, RankEdge, RankLimits, RankNode, Ranking, rank};
use crate::slice::is_builtin;
use crate::syntax::parse;
use crate::text::TextRange;
use crate::workspace::{WireSymbol, Workspace, edge_kind, ownership_name, wire_id, wire_path};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Direction {
    /// What the symbol uses.
    Outgoing,
    /// What uses the symbol.
    Incoming,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Neighbor {
    pub symbol: WireSymbol,
    pub kind: EdgeKind,
    /// Where the relationship is written, in `reference_path`.
    pub references: Vec<TextRange>,
    pub reference_path: String,
}

/// A name that leads out of the analyzed repository, or nowhere the analyzer can prove.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenReference {
    pub name: String,
    /// `external` was imported from another package; `dynamic` depends on a runtime value.
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module: Option<String>,
    pub ownership: &'static str,
    pub path: String,
    pub range: TextRange,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Neighbors {
    pub neighbors: Vec<Neighbor>,
    /// Only for outgoing questions.
    pub open_references: Vec<OpenReference>,
    pub truncated: bool,
}

pub fn neighbors(
    workspace: &Workspace,
    symbol: &Symbol,
    direction: Direction,
    limit: usize,
) -> EngineResult<Neighbors> {
    let edges: Vec<(&DependencyEdge, &SymbolId)> = match direction {
        Direction::Outgoing => workspace
            .project()
            .dependencies_of(&symbol.id)
            .iter()
            .map(|edge| (edge, &edge.target))
            .collect(),
        Direction::Incoming => workspace
            .dependents_of(&symbol.id)
            .map(|edge| (edge, &edge.source))
            .collect(),
    };
    let mut neighbors = Vec::new();
    let mut found = 0;
    for (edge, other) in edges {
        if *other == symbol.id {
            continue;
        }
        found += 1;
        if neighbors.len() >= limit {
            continue;
        }
        let Some(target) = workspace.project().symbol(other) else {
            continue;
        };
        neighbors.push((
            edge.references[0].byte_range.start,
            Neighbor {
                symbol: workspace.wire_symbol(target)?,
                kind: strongest(edge),
                references: edge
                    .references
                    .iter()
                    .map(|reference| {
                        workspace.wire_range(&edge.source.relative_path, &reference.byte_range)
                    })
                    .collect::<EngineResult<_>>()?,
                reference_path: wire_path(&edge.source.relative_path),
            },
        ));
    }
    if direction == Direction::Outgoing {
        // Reading order explains a function better than alphabetical order.
        neighbors.sort_by_key(|(offset, _)| *offset);
    }
    Ok(Neighbors {
        truncated: found > neighbors.len(),
        neighbors: neighbors
            .into_iter()
            .map(|(_, neighbor)| neighbor)
            .collect(),
        open_references: if direction == Direction::Outgoing {
            open_references(workspace, symbol, limit)?
        } else {
            Vec::new()
        },
    })
}

pub fn strongest(edge: &DependencyEdge) -> EdgeKind {
    edge.references
        .iter()
        .map(|reference| edge_kind(reference.usage))
        .max_by_key(|kind| kind.weight())
        .unwrap_or(EdgeKind::Reads)
}

/// References that have no target in the graph. Plain local variables and builtins are left out.
pub fn open_references(
    workspace: &Workspace,
    symbol: &Symbol,
    limit: usize,
) -> EngineResult<Vec<OpenReference>> {
    let analysis = workspace.analysis(&symbol.relative_path)?;
    let mut seen = HashSet::new();
    let mut open = Vec::new();
    for reference in &symbol.references {
        let name = reference.access_path.join(".");
        let first = &reference.access_path[0];
        if open.len() >= limit || reference.resolved_target.is_some() || seen.contains(&name) {
            continue;
        }
        let binding = analysis
            .imports
            .iter()
            .rev()
            .find(|binding| binding.local_name == *first && !binding.is_wildcard);
        let (kind, module, ownership) = if let Some(binding) = binding {
            let module = match &binding.imported_name {
                Some(name) if binding.module.is_empty() => name.clone(),
                Some(name) => format!("{}.{name}", binding.module),
                None => binding.module.clone(),
            };
            let ownership = if binding.relative_level > 0 {
                SymbolOwnership::Unknown
            } else {
                workspace.ownership.classify_module(&binding.module)
            };
            ("external", Some(module), ownership)
        } else if edge_kind(reference.usage) == EdgeKind::Calls
            && reference.access_path.len() > 1
            && !is_builtin(first)
        {
            ("dynamic", None, SymbolOwnership::Unknown)
        } else {
            continue;
        };
        seen.insert(name.clone());
        open.push(OpenReference {
            name,
            kind,
            module,
            ownership: ownership_name(ownership),
            path: wire_path(&symbol.relative_path),
            range: workspace.wire_range(&symbol.relative_path, &reference.byte_range)?,
        });
    }
    Ok(open)
}

/// Ranks what the roots depend on with CodeSomething's V1 scoring.
pub fn rank_dependencies(
    workspace: &Workspace,
    roots: &[String],
    limits: RankLimits,
    cancellation: &Cancellation,
) -> EngineResult<Ranking> {
    let mut nodes = BTreeMap::<SymbolId, RankNode>::new();
    let mut edges = Vec::new();
    let mut queue = VecDeque::new();
    for root in roots {
        // Unknown roots are reported by the ranking itself.
        if let Ok(symbol) = workspace.symbol(root) {
            queue.push_back((symbol.id.clone(), 0));
        }
    }
    while let Some((id, depth)) = queue.pop_front() {
        cancellation.check()?;
        if nodes.contains_key(&id) {
            continue;
        }
        let Some(symbol) = workspace.project().symbol(&id) else {
            continue;
        };
        nodes.insert(
            id.clone(),
            RankNode {
                path: wire_path(&id.relative_path),
                start: symbol.byte_range.start,
                id: wire_id(&id),
            },
        );
        // One extra admitted level lets the ranking see every edge within its own depth limit.
        if depth >= limits.max_depth || nodes.len() > limits.max_discovered * 4 {
            continue;
        }
        for edge in workspace.project().dependencies_of(&id) {
            for reference in &edge.references {
                edges.push(RankEdge {
                    source: wire_id(&id),
                    target: wire_id(&edge.target),
                    kind: edge_kind(reference.usage),
                    offset: reference.byte_range.start,
                });
            }
            queue.push_back((edge.target.clone(), depth + 1));
        }
    }
    let nodes = nodes.into_values().collect::<Vec<_>>();
    Ok(rank(&nodes, &edges, roots, limits))
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceStep {
    pub depth: usize,
    /// The called name as it is written.
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<WireSymbol>,
    pub path: String,
    pub range: TextRange,
    /// Constructs around the call that decide at run time whether, or how often, it happens.
    pub conditions: Vec<&'static str>,
    /// The call leads back to a function that is already being followed.
    pub is_cycle: bool,
    /// The same function was already expanded earlier in the trace.
    pub is_repeated: bool,
}

/// Calls in source order, following each resolved call depth first.
///
/// This is what the source says could run, not a recording. Nothing is executed.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Trace {
    pub root: WireSymbol,
    pub steps: Vec<TraceStep>,
    pub truncated: bool,
}

pub fn trace(
    workspace: &Workspace,
    symbol: &Symbol,
    max_depth: usize,
    max_steps: usize,
    cancellation: &Cancellation,
) -> EngineResult<Trace> {
    let mut tracer = Tracer {
        workspace,
        max_depth,
        max_steps,
        cancellation,
        steps: Vec::new(),
        active: Vec::new(),
        expanded: HashSet::new(),
        trees: HashMap::new(),
        truncated: false,
    };
    tracer.follow(symbol, 0)?;
    Ok(Trace {
        root: workspace.wire_symbol(symbol)?,
        steps: tracer.steps,
        truncated: tracer.truncated,
    })
}

struct Tracer<'workspace> {
    workspace: &'workspace Workspace,
    max_depth: usize,
    max_steps: usize,
    cancellation: &'workspace Cancellation,
    steps: Vec<TraceStep>,
    active: Vec<SymbolId>,
    expanded: HashSet<SymbolId>,
    trees: HashMap<std::path::PathBuf, tree_sitter::Tree>,
    truncated: bool,
}

impl Tracer<'_> {
    fn follow(&mut self, symbol: &Symbol, depth: usize) -> EngineResult<()> {
        self.cancellation.check()?;
        let path = &symbol.relative_path;
        if !self.trees.contains_key(path) {
            let tree = parse(&self.workspace.source(path)?.text)?;
            self.trees.insert(path.clone(), tree);
        }
        self.active.push(symbol.id.clone());
        self.expanded.insert(symbol.id.clone());
        let mut calls = symbol
            .references
            .iter()
            .filter(|reference| {
                matches!(
                    edge_kind(reference.usage),
                    EdgeKind::Calls | EdgeKind::Instantiates
                ) && reference.usage != analysis::ReferenceUsage::Decorator
            })
            .collect::<Vec<_>>();
        // An argument is evaluated before the call that receives it, and it ends first.
        calls.sort_by_key(|reference| {
            call_end(&self.trees[path], &reference.byte_range).unwrap_or(reference.byte_range.end)
        });
        for reference in calls {
            if self.steps.len() >= self.max_steps {
                self.truncated = true;
                break;
            }
            let target = reference
                .resolved_target
                .as_ref()
                .and_then(|id| self.workspace.project().symbol(id));
            // Calls on builtins and local values would drown the calls that explain the design.
            if target.is_none()
                && (reference.access_path.len() == 1 && is_builtin(&reference.access_path[0]))
            {
                continue;
            }
            let is_cycle = target.is_some_and(|target| self.active.contains(&target.id));
            let is_repeated =
                !is_cycle && target.is_some_and(|target| self.expanded.contains(&target.id));
            self.steps.push(TraceStep {
                depth,
                name: reference.access_path.join("."),
                symbol: target
                    .map(|target| self.workspace.wire_symbol(target))
                    .transpose()?,
                path: wire_path(path),
                range: self.workspace.wire_range(path, &reference.byte_range)?,
                conditions: conditions(&self.trees[path], &reference.byte_range, symbol),
                is_cycle,
                is_repeated,
            });
            if let Some(target) = target
                && !is_cycle
                && !is_repeated
            {
                if depth + 1 < self.max_depth {
                    self.follow(target, depth + 1)?;
                } else if !target.references.is_empty() {
                    self.truncated = true;
                }
            }
        }
        self.active.pop();
        Ok(())
    }
}

fn call_end(tree: &tree_sitter::Tree, callee: &std::ops::Range<usize>) -> Option<usize> {
    let mut node = tree
        .root_node()
        .named_descendant_for_byte_range(callee.start, callee.end)?;
    while node.kind() != "call" {
        node = node.parent()?;
    }
    Some(node.end_byte())
}

fn conditions(
    tree: &tree_sitter::Tree,
    range: &std::ops::Range<usize>,
    symbol: &Symbol,
) -> Vec<&'static str> {
    let mut conditions = BTreeSet::new();
    let mut node: Option<Node<'_>> = tree
        .root_node()
        .named_descendant_for_byte_range(range.start, range.end);
    while let Some(current) = node {
        let Some(parent) = current.parent() else {
            break;
        };
        if current.byte_range() == symbol.byte_range {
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
            "lambda" | "function_definition" if parent.byte_range() != symbol.byte_range => {
                let is_own_body = parent
                    .parent()
                    .is_some_and(|outer| outer.byte_range() == symbol.byte_range);
                (!is_own_body).then_some("deferred")
            }
            _ => None,
        };
        conditions.extend(condition);
        node = Some(parent);
    }
    conditions.into_iter().collect()
}

/// The shortest chain of dependencies from one symbol to another.
pub fn find_path(
    workspace: &Workspace,
    from: &Symbol,
    to: &Symbol,
    max_visited: usize,
    cancellation: &Cancellation,
) -> EngineResult<Option<Vec<WireSymbol>>> {
    let mut previous = HashMap::<&SymbolId, &SymbolId>::new();
    let mut queue = VecDeque::from([&from.id]);
    while let Some(id) = queue.pop_front() {
        cancellation.check()?;
        if *id == to.id {
            let mut path = vec![id];
            let mut current = id;
            while let Some(parent) = previous.get(current) {
                path.push(parent);
                current = parent;
            }
            path.reverse();
            return path
                .into_iter()
                .filter_map(|id| workspace.project().symbol(id))
                .map(|symbol| workspace.wire_symbol(symbol))
                .collect::<EngineResult<Vec<_>>>()
                .map(Some);
        }
        if previous.len() >= max_visited {
            break;
        }
        for edge in workspace.project().dependencies_of(id) {
            if edge.target != from.id && !previous.contains_key(&edge.target) {
                previous.insert(&edge.target, id);
                queue.push_back(&edge.target);
            }
        }
    }
    Ok(None)
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphNode {
    pub symbol: WireSymbol,
    /// Steps from the closest root: positive for dependencies, negative for dependents.
    pub distance: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphEdge {
    pub source: String,
    pub target: String,
    pub kind: EdgeKind,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Subgraph {
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    pub truncated: bool,
}

/// The part of the graph around some symbols, for drawing.
pub fn subgraph(
    workspace: &Workspace,
    roots: &[&Symbol],
    depth: usize,
    max_nodes: usize,
    cancellation: &Cancellation,
) -> EngineResult<Subgraph> {
    let mut distances = BTreeMap::<SymbolId, i64>::new();
    for root in roots {
        distances.insert(root.id.clone(), 0);
    }
    let mut truncated = false;
    for sign in [1, -1] {
        let mut queue = roots
            .iter()
            .map(|root| (root.id.clone(), 0))
            .collect::<VecDeque<_>>();
        // Dependencies must not use up the space for dependents.
        let limit = if sign > 0 {
            max_nodes.div_ceil(2).max(roots.len())
        } else {
            max_nodes
        };
        while let Some((id, distance)) = queue.pop_front() {
            cancellation.check()?;
            let next: Vec<&SymbolId> = if sign > 0 {
                workspace
                    .project()
                    .dependencies_of(&id)
                    .iter()
                    .map(|edge| &edge.target)
                    .collect()
            } else {
                workspace
                    .dependents_of(&id)
                    .map(|edge| &edge.source)
                    .collect()
            };
            for next in next {
                if distances.contains_key(next) {
                    continue;
                }
                if distance >= depth as i64 || distances.len() >= limit {
                    truncated = true;
                    continue;
                }
                distances.insert(next.clone(), sign * (distance + 1));
                queue.push_back((next.clone(), distance + 1));
            }
        }
    }
    let mut edges = Vec::new();
    for id in distances.keys() {
        for edge in workspace.project().dependencies_of(id) {
            if edge.target != *id && distances.contains_key(&edge.target) {
                edges.push(GraphEdge {
                    source: wire_id(id),
                    target: wire_id(&edge.target),
                    kind: strongest(edge),
                });
            }
        }
    }
    Ok(Subgraph {
        nodes: distances
            .iter()
            .filter_map(|(id, distance)| Some((workspace.project().symbol(id)?, *distance)))
            .map(|(symbol, distance)| {
                Ok(GraphNode {
                    symbol: workspace.wire_symbol(symbol)?,
                    distance,
                })
            })
            .collect::<EngineResult<_>>()?,
        edges,
        truncated,
    })
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryPoint {
    pub symbol: WireSymbol,
    /// `route`, `command`, `main`, or `uncalled` when nothing in the repository uses it.
    pub kind: &'static str,
    /// The route or decorator that makes it an entry point.
    pub detail: String,
}

/// Places where execution can enter the application, most certain first.
pub fn entry_points(workspace: &Workspace, limit: usize) -> EngineResult<Vec<EntryPoint>> {
    let mut found = Vec::<(u8, usize, EntryPoint)>::new();
    for (path, file) in &workspace.project().files {
        if workspace.ownership.classify_path(path) != SymbolOwnership::Application {
            continue;
        }
        for symbol in &file.symbols {
            if symbol.kind == analysis::SymbolKind::Class {
                continue;
            }
            let command = symbol.decorators.iter().find(|decorator| {
                matches!(
                    decorator.access_path.last().map(String::as_str),
                    Some("command" | "group" | "task" | "shared_task" | "callback")
                )
            });
            let (order, kind, detail) = if let Some(route) = symbol.routes.first() {
                (
                    0,
                    "route",
                    format!(
                        "{} {}",
                        format!("{:?}", route.operation).to_uppercase(),
                        route.path
                    ),
                )
            } else if let Some(command) = command {
                (1, "command", format!("@{}", command.access_path.join(".")))
            } else if symbol.name == "main" && symbol.parent.is_none() {
                (2, "main", String::new())
            } else if symbol.parent.is_none()
                && !symbol.name.starts_with('_')
                && !symbol.references.is_empty()
                && !workspace
                    .dependents_of(&symbol.id)
                    .any(|edge| !workspace.is_test(&edge.source) && edge.source != symbol.id)
            {
                (3, "uncalled", String::new())
            } else {
                continue;
            };
            found.push((
                order,
                // Functions that use more of the code say more about it.
                usize::MAX - workspace.project().dependencies_of(&symbol.id).len(),
                EntryPoint {
                    symbol: workspace.wire_symbol(symbol)?,
                    kind,
                    detail,
                },
            ));
        }
    }
    found.sort_by(|left, right| {
        (left.0, left.1, &left.2.symbol.id).cmp(&(right.0, right.1, &right.2.symbol.id))
    });
    found.truncate(limit);
    Ok(found.into_iter().map(|(_, _, entry)| entry).collect())
}

/// Finds symbols by name. Exact names come first, then prefixes, then any match.
pub fn search(workspace: &Workspace, query: &str, limit: usize) -> EngineResult<Vec<WireSymbol>> {
    let query = query.to_lowercase();
    let mut found = Vec::new();
    for file in workspace.project().files.values() {
        for symbol in &file.symbols {
            let name = symbol.name.to_lowercase();
            let order = if name == query {
                0
            } else if name.starts_with(&query) {
                1
            } else if symbol.qualified_name.to_lowercase().contains(&query) {
                2
            } else {
                continue;
            };
            found.push((order, workspace.is_test(&symbol.id), symbol));
        }
    }
    found.sort_by_key(|(order, is_test, symbol)| (*order, *is_test, &symbol.id));
    found
        .into_iter()
        .take(limit)
        .map(|(_, _, symbol)| workspace.wire_symbol(symbol))
        .collect()
}
