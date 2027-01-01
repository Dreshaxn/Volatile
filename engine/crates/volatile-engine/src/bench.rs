/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/
//! Measures the operations that the IDE waits for, on a real repository.

use std::path::Path;
use std::time::Instant;

use analysis::{SymbolKind, SymbolOwnership};
use serde_json::{Value, json};

use crate::error::{Cancellation, EngineResult};
use crate::graph::{Direction, neighbors, rank_dependencies, subgraph, trace};
use crate::plan::{PlanOptions, plan};
use crate::rank::RankLimits;
use crate::selection::{SelectionInput, resolve};
use crate::slice::{SliceRequest, slice};
use crate::workspace::{IndexLimits, Workspace, wire_id};

/// Runs every operation on `samples` functions spread evenly over the repository.
pub fn run(root: &Path, samples: usize) -> EngineResult<Value> {
    let cancellation = Cancellation::default();
    let started = Instant::now();
    let mut workspace = Workspace::open(root, IndexLimits::default(), &cancellation)?;
    let summary = workspace.summary(started.elapsed().as_secs_f64() * 1_000.0);
    let functions = workspace
        .project()
        .files
        .values()
        .filter(|file| {
            workspace.ownership.classify_path(&file.relative_path) == SymbolOwnership::Application
        })
        .flat_map(|file| &file.symbols)
        .filter(|symbol| symbol.kind != SymbolKind::Class && !symbol.references.is_empty())
        .map(|symbol| symbol.id.clone())
        .collect::<Vec<_>>();
    let step = (functions.len() / samples.max(1)).max(1);
    let functions = functions
        .into_iter()
        .step_by(step)
        .take(samples)
        .collect::<Vec<_>>();
    // Builds the reverse index, which the first question after a change pays for.
    let started = Instant::now();
    if let Some(id) = functions.first() {
        workspace.dependents_of(id).count();
    }
    let reverse_index = started.elapsed().as_secs_f64() * 1_000.0;

    let ids = functions.iter().map(wire_id).collect::<Vec<_>>();
    let mut results = serde_json::Map::new();
    let mut measure = |name: &str, action: &mut dyn FnMut(&str) -> EngineResult<()>| {
        let mut times = Vec::with_capacity(ids.len());
        let mut failures = 0;
        for id in &ids {
            let started = Instant::now();
            // A scope over the limit is an answer too, but it is counted apart.
            failures += usize::from(action(id).is_err());
            times.push(started.elapsed().as_secs_f64() * 1_000.0);
        }
        results.insert(name.to_owned(), summarize(times, failures));
    };
    measure("symbolLookup", &mut |id| {
        workspace.wire_symbol(workspace.symbol(id)?).map(drop)
    });
    measure("selectionAnalysis", &mut |id| {
        let symbol = workspace.wire_symbol(workspace.symbol(id)?)?;
        resolve(
            &workspace,
            &[SelectionInput {
                id: "bench".into(),
                path: symbol.path,
                range: Some(symbol.range),
            }],
        )
        .map(drop)
    });
    measure("dependencyTraversal", &mut |id| {
        rank_dependencies(
            &workspace,
            &[id.to_owned()],
            RankLimits::default(),
            &cancellation,
        )
        .map(drop)
    });
    measure("neighbors", &mut |id| {
        let symbol = workspace.symbol(id)?;
        neighbors(&workspace, symbol, Direction::Incoming, 100)?;
        neighbors(&workspace, symbol, Direction::Outgoing, 100).map(drop)
    });
    measure("subgraph", &mut |id| {
        subgraph(&workspace, &[workspace.symbol(id)?], 2, 60, &cancellation).map(drop)
    });
    measure("trace", &mut |id| {
        trace(&workspace, workspace.symbol(id)?, 5, 200, &cancellation).map(drop)
    });
    measure("learningPlan", &mut |id| {
        plan(
            &workspace,
            &[id.to_owned()],
            &PlanOptions::default(),
            &cancellation,
        )
        .map(drop)
    });
    measure("practiceSlice", &mut |id| {
        slice(
            &workspace,
            &SliceRequest {
                targets: &[id.to_owned()],
                tests: &[],
            },
            &cancellation,
        )
        .map(drop)
    });

    // Every edit changes the text, so that the unchanged-file shortcut does not apply.
    let mut times = Vec::new();
    for (index, id) in functions.iter().enumerate() {
        let mut text = workspace.source(&id.relative_path)?.text.clone();
        text.push_str(&format!(
            "\ndef volatile_bench_{index}():\n    return {index}\n"
        ));
        let started = Instant::now();
        workspace.set_overlay(&id.relative_path, text)?;
        times.push(started.elapsed().as_secs_f64() * 1_000.0);
    }
    results.insert("incrementalFileUpdate".into(), summarize(times, 0));
    Ok(json!({
        "repository": summary,
        "samples": functions.len(),
        "reverseIndexMs": round(reverse_index),
        "warm": results,
    }))
}

fn summarize(mut times: Vec<f64>, failures: usize) -> Value {
    times.sort_by(f64::total_cmp);
    let at = |fraction: f64| {
        times
            .get(((times.len().saturating_sub(1)) as f64 * fraction).round() as usize)
            .copied()
            .map(round)
    };
    json!({ "p50Ms": at(0.5), "p95Ms": at(0.95), "maxMs": at(1.0), "rejected": failures })
}

fn round(milliseconds: f64) -> f64 {
    (milliseconds * 1_000.0).round() / 1_000.0
}
