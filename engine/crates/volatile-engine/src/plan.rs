/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/
//! Turns learning roots into tasks in an order in which they can be rebuilt.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use analysis::{
    FeatureBoundary, FeatureIsolator, FeatureRequest, Symbol, SymbolId, SymbolKind, SymbolOwnership,
};
use serde::{Deserialize, Serialize};

use crate::error::{Cancellation, EngineError, EngineResult, ErrorCode};
use crate::graph::{OpenReference, open_references, rank_dependencies, strongest};
use crate::outline::{Facts, facts};
use crate::rank::{EdgeKind, RankLimits};
use crate::syntax::{definition_at, parse};
use crate::workspace::{WireSymbol, Workspace, ownership_name, wire_id};

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PlanOptions {
    /// Also propose the most relevant functions that the selection depends on.
    pub include_dependencies: bool,
    /// The number of tasks to aim for. A larger selection is kept, up to `MAX_TASKS`.
    pub max_tasks: usize,
}

impl Default for PlanOptions {
    fn default() -> Self {
        Self {
            include_dependencies: true,
            max_tasks: 5,
        }
    }
}

const MAX_TASKS: usize = 30;
const MAX_TESTS: usize = 12;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskTest {
    pub id: String,
    /// The test calls the symbol itself, instead of reaching it through other code.
    pub is_direct: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanTask {
    pub symbol: WireSymbol,
    pub facts: Facts,
    pub hash: String,
    /// `selected` by the learner, or proposed as a `dependency`.
    pub reason: &'static str,
    /// Tasks to finish first.
    pub prerequisites: Vec<String>,
    /// Tasks that need each other. They have no order that Python would insist on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycle: Option<usize>,
    /// Supplied symbols that this task uses directly.
    pub uses: Vec<String>,
    pub used_by: Vec<String>,
    pub tests: Vec<TaskTest>,
    pub open_references: Vec<OpenReference>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanReference {
    pub symbol: WireSymbol,
    pub signature: String,
    /// `model` for classes and `helper` for functions.
    pub role: &'static str,
    pub score: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub tasks: Vec<PlanTask>,
    pub references: Vec<PlanReference>,
    /// Packages outside the repository that the scope touches.
    pub external_modules: Vec<ExternalModule>,
    pub cycles: Vec<Vec<String>>,
    /// The scope was cut off, so something it needs may not be listed.
    pub truncated: bool,
    /// Selected symbols that became context because there were too many of them.
    pub dropped: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalModule {
    pub name: String,
    pub ownership: &'static str,
}

pub fn plan(
    workspace: &Workspace,
    roots: &[String],
    options: &PlanOptions,
    cancellation: &Cancellation,
) -> EngineResult<Plan> {
    let mut selected = Vec::<&Symbol>::new();
    for id in roots {
        expand(workspace, workspace.symbol(id)?, &mut selected)?;
    }
    selected.sort_by_key(|symbol| (&symbol.relative_path, symbol.byte_range.start));
    selected.dedup_by_key(|symbol| &symbol.id);
    if selected.is_empty() {
        return Err(EngineError::new(
            ErrorCode::InvalidParams,
            "The selection holds nothing that can be rebuilt",
        ));
    }
    let dropped = selected
        .split_off(selected.len().min(MAX_TASKS))
        .into_iter()
        .map(|symbol| wire_id(&symbol.id))
        .collect::<Vec<_>>();
    cancellation.check()?;

    let context = FeatureIsolator::new(workspace.project())
        .with_ownership_classifier(workspace.ownership.clone())
        .isolate(FeatureRequest::new(
            selected.iter().map(|symbol| symbol.id.clone()),
        ))
        .map_err(|error| EngineError::new(ErrorCode::InvalidParams, error.to_string()))?;
    cancellation.check()?;
    let ranking = rank_dependencies(
        workspace,
        &selected
            .iter()
            .map(|symbol| wire_id(&symbol.id))
            .collect::<Vec<_>>(),
        RankLimits::default(),
        cancellation,
    )?;
    let scores = ranking
        .ranking
        .iter()
        .map(|item| (item.symbol_id.as_str(), (item.score, item.depth)))
        .collect::<HashMap<_, _>>();

    let mut task_ids = selected
        .iter()
        .map(|symbol| symbol.id.clone())
        .collect::<BTreeSet<_>>();
    if options.include_dependencies {
        for item in &ranking.ranking {
            if task_ids.len() >= options.max_tasks.min(MAX_TASKS) || item.depth > 2 {
                break;
            }
            let symbol = workspace.symbol(&item.symbol_id)?;
            if workspace.ownership.classify_path(&symbol.relative_path)
                == SymbolOwnership::Application
                && symbol.kind != SymbolKind::Class
                && is_top_level(workspace, symbol)
                && symbol_facts(workspace, symbol)?.is_some_and(|facts| is_worth_rebuilding(&facts))
            {
                task_ids.insert(symbol.id.clone());
            }
        }
    }

    let order = order_tasks(workspace, &task_ids);
    let selected_ids = selected
        .iter()
        .map(|symbol| &symbol.id)
        .collect::<HashSet<_>>();
    let mut tasks = Vec::with_capacity(order.ids.len());
    for id in &order.ids {
        cancellation.check()?;
        let symbol = workspace
            .project()
            .symbol(id)
            .expect("planned symbols exist");
        let Some(facts) = symbol_facts(workspace, symbol)? else {
            continue;
        };
        tasks.push(PlanTask {
            symbol: workspace.wire_symbol(symbol)?,
            hash: workspace.symbol_hash(symbol),
            reason: if selected_ids.contains(id) {
                "selected"
            } else {
                "dependency"
            },
            prerequisites: order.prerequisites[id].iter().map(wire_id).collect(),
            cycle: order.cycles.iter().position(|cycle| cycle.contains(id)),
            uses: workspace
                .project()
                .dependencies_of(id)
                .iter()
                .filter(|edge| edge.target != *id && !task_ids.contains(&edge.target))
                .map(|edge| wire_id(&edge.target))
                .collect(),
            used_by: workspace
                .dependents_of(id)
                .filter(|edge| edge.source != *id && !workspace.is_test(&edge.source))
                .take(10)
                .map(|edge| wire_id(&edge.source))
                .collect(),
            tests: tests_for(workspace, id, cancellation)?,
            open_references: open_references(workspace, symbol, 30)?,
            facts,
        });
    }

    let mut references = Vec::new();
    for member in &context.supporting {
        if task_ids.contains(&member.symbol_id) {
            continue;
        }
        let symbol = workspace
            .project()
            .symbol(&member.symbol_id)
            .expect("isolated symbols exist");
        let id = wire_id(&symbol.id);
        references.push(PlanReference {
            symbol: workspace.wire_symbol(symbol)?,
            signature: symbol_facts(workspace, symbol)?
                .map(|facts| facts.signature)
                .unwrap_or_default(),
            role: if symbol.kind == SymbolKind::Class {
                "model"
            } else {
                "helper"
            },
            score: scores.get(id.as_str()).map_or(0.0, |(score, _)| *score),
        });
    }
    references.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| left.symbol.id.cmp(&right.symbol.id))
    });

    let external_modules = context
        .boundaries
        .iter()
        .filter_map(|boundary| match boundary {
            FeatureBoundary::External(external) => {
                let name = external
                    .imported_from
                    .as_ref()?
                    .split('.')
                    .next()?
                    .to_owned();
                Some((name, ownership_name(external.ownership)))
            }
            FeatureBoundary::Resolved(_) => None,
        })
        .collect::<BTreeMap<_, _>>()
        .into_iter()
        .map(|(name, ownership)| ExternalModule { name, ownership })
        .collect();
    Ok(Plan {
        tasks,
        references,
        external_modules,
        cycles: order
            .cycles
            .iter()
            .map(|cycle| cycle.iter().map(wire_id).collect())
            .collect(),
        truncated: context.is_truncated() || !dropped.is_empty(),
        dropped,
    })
}

/// A class is rebuilt method by method. A class without methods is one task of its own.
fn expand<'workspace>(
    workspace: &'workspace Workspace,
    symbol: &'workspace Symbol,
    selected: &mut Vec<&'workspace Symbol>,
) -> EngineResult<()> {
    if symbol.kind != SymbolKind::Class {
        selected.push(symbol);
        return Ok(());
    }
    let members = workspace
        .analysis(&symbol.relative_path)?
        .symbols
        .iter()
        .filter(|member| member.parent.as_ref() == Some(&symbol.id))
        .collect::<Vec<_>>();
    let before = selected.len();
    for member in members {
        let is_abstract =
            symbol_facts(workspace, member)?.is_some_and(|facts| facts.is_placeholder);
        if !is_abstract {
            expand(workspace, member, selected)?;
        }
    }
    if selected.len() == before {
        selected.push(symbol);
    }
    Ok(())
}

fn is_top_level(workspace: &Workspace, symbol: &Symbol) -> bool {
    symbol.parent.as_ref().is_none_or(|parent| {
        parent.kind == SymbolKind::Class
            && workspace
                .project()
                .symbol(parent)
                .is_some_and(|class| class.parent.is_none())
    })
}

/// Accessors and thin wrappers teach nothing on their own, so they stay available as context.
fn is_worth_rebuilding(facts: &Facts) -> bool {
    !facts.is_placeholder
        && !(facts.name.starts_with("__") && facts.name.ends_with("__"))
        && (facts.steps.len() >= 3 || facts.loops > 0 || facts.branches > 0)
}

pub fn symbol_facts(workspace: &Workspace, symbol: &Symbol) -> EngineResult<Option<Facts>> {
    // Parsing only the definition keeps this independent of the size of the file.
    let source = workspace.symbol_text(symbol);
    let indent = {
        let file = &workspace.source(&symbol.relative_path)?.text;
        let start = file[..symbol.byte_range.start]
            .rfind('\n')
            .map_or(0, |line| line + 1);
        &file[start..symbol.byte_range.start]
    };
    if indent.is_empty() {
        let tree = parse(source)?;
        return Ok(definition_at(&tree, 0, source.len()).and_then(|node| facts(node, source)));
    }
    if !indent.trim().is_empty() {
        return Ok(None);
    }
    // A nested definition becomes valid on its own below a block with the same indentation.
    let wrapped = format!("if True:\n{indent}{source}");
    let start = wrapped.len() - source.len();
    let tree = parse(&wrapped)?;
    Ok(definition_at(&tree, start, wrapped.len()).and_then(|node| facts(node, &wrapped)))
}

struct TaskOrder {
    ids: Vec<SymbolId>,
    prerequisites: HashMap<SymbolId, BTreeSet<SymbolId>>,
    cycles: Vec<Vec<SymbolId>>,
}

/// Orders tasks so that each comes after what it depends on, also through code that is supplied.
fn order_tasks(workspace: &Workspace, tasks: &BTreeSet<SymbolId>) -> TaskOrder {
    let mut needs = HashMap::<SymbolId, BTreeSet<SymbolId>>::new();
    for task in tasks {
        let mut found = BTreeSet::new();
        let mut visited = HashSet::from([task.clone()]);
        let mut queue = VecDeque::from([task.clone()]);
        while let Some(id) = queue.pop_front() {
            for edge in workspace.project().dependencies_of(&id) {
                // A type annotation needs the class to exist, not to be implemented.
                if strongest(edge) == EdgeKind::UsesType {
                    continue;
                }
                if tasks.contains(&edge.target) {
                    if edge.target != *task {
                        found.insert(edge.target.clone());
                    }
                } else if visited.len() < 500 && visited.insert(edge.target.clone()) {
                    queue.push_back(edge.target.clone());
                }
            }
        }
        needs.insert(task.clone(), found);
    }

    // Two tasks form a cycle when each reaches the other.
    let mut reaches = HashMap::<&SymbolId, HashSet<&SymbolId>>::new();
    for task in tasks {
        let mut reached = HashSet::new();
        let mut queue = VecDeque::from([task]);
        while let Some(id) = queue.pop_front() {
            for next in &needs[id] {
                if reached.insert(next) {
                    queue.push_back(next);
                }
            }
        }
        reaches.insert(task, reached);
    }
    let mut position = tasks
        .iter()
        .map(|id| {
            let start = workspace
                .project()
                .symbol(id)
                .map_or(0, |symbol| symbol.byte_range.start);
            (&id.relative_path, start, id)
        })
        .collect::<Vec<_>>();
    position.sort();
    let mut groups = Vec::<Vec<&SymbolId>>::new();
    for (_, _, id) in &position {
        match groups
            .iter_mut()
            .find(|group| reaches[group[0]].contains(id) && reaches[id].contains(group[0]))
        {
            Some(group) => group.push(id),
            None => groups.push(vec![id]),
        }
    }

    let mut ids = Vec::with_capacity(tasks.len());
    let mut done = HashSet::<&SymbolId>::new();
    let mut remaining = groups.iter().collect::<Vec<_>>();
    while !remaining.is_empty() {
        // Groups contain whole cycles, so one of them never waits for another.
        let next = remaining
            .iter()
            .position(|group| {
                group.iter().all(|id| {
                    needs[*id]
                        .iter()
                        .all(|need| done.contains(need) || group.contains(&need))
                })
            })
            .unwrap_or(0);
        for id in remaining.remove(next) {
            done.insert(id);
            ids.push((*id).clone());
        }
    }
    let cycles = groups
        .iter()
        .filter(|group| group.len() > 1)
        .map(|group| group.iter().map(|id| (*id).clone()).collect::<Vec<_>>())
        .collect::<Vec<_>>();
    let prerequisites = needs
        .iter()
        .map(|(id, needs)| {
            let own_cycle = cycles.iter().find(|cycle| cycle.contains(id));
            let prerequisites = needs
                .iter()
                .filter(|need| !own_cycle.is_some_and(|cycle| cycle.contains(need)))
                .cloned()
                .collect();
            (id.clone(), prerequisites)
        })
        .collect();
    TaskOrder {
        ids,
        prerequisites,
        cycles,
    }
}

/// Finds tests by following dependents upwards. Direct tests come first.
fn tests_for(
    workspace: &Workspace,
    id: &SymbolId,
    cancellation: &Cancellation,
) -> EngineResult<Vec<TaskTest>> {
    const MAX_VISITED: usize = 2_000;
    let mut tests = Vec::new();
    let mut visited = HashSet::from([id.clone()]);
    let mut queue = VecDeque::from([(id.clone(), true)]);
    // A class is exercised through its methods as well.
    if id.kind == SymbolKind::Method
        && let Some(parent) = workspace
            .project()
            .symbol(id)
            .and_then(|symbol| symbol.parent.clone())
        && id.qualified_name.ends_with(".__init__")
    {
        queue.push_back((parent, true));
    }
    while let Some((current, is_direct)) = queue.pop_front() {
        cancellation.check()?;
        if tests.len() >= MAX_TESTS || visited.len() >= MAX_VISITED {
            break;
        }
        for edge in workspace.dependents_of(&current) {
            if strongest(edge) == EdgeKind::UsesType || !visited.insert(edge.source.clone()) {
                continue;
            }
            let is_test = workspace.is_test(&edge.source);
            let name = edge
                .source
                .qualified_name
                .rsplit('.')
                .next()
                .unwrap_or_default();
            if is_test && name.starts_with("test") && edge.source.kind != SymbolKind::Class {
                tests.push(TaskTest {
                    id: wire_id(&edge.source),
                    is_direct,
                });
            } else {
                // Test helpers still count as direct; application code in between does not.
                queue.push_back((edge.source.clone(), is_direct && is_test));
            }
        }
    }
    tests.sort_by(|left, right| {
        right
            .is_direct
            .cmp(&left.is_direct)
            .then_with(|| left.id.cmp(&right.id))
    });
    tests.truncate(MAX_TESTS);
    Ok(tests)
}
