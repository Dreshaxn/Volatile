/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/
//! Newline-delimited JSON-RPC 2.0 over standard input and output.
//!
//! The reader thread applies file changes itself, in the order in which they arrive, so a request
//! always sees every change that the IDE sent before it. Questions run on worker threads and can
//! be cancelled. Nothing in this process executes code from the repository.

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::thread;
use std::time::Instant;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{Cancellation, EngineError, EngineResult, ErrorCode};
use crate::graph::{self, Direction};
use crate::plan::{self, PlanOptions};
use crate::practice::{self, Edit};
use crate::rank::RankLimits;
use crate::selection::{self, SelectionInput};
use crate::slice::{self, SliceRequest};
use crate::workspace::{
    IndexLimits, IndexSummary, STACK_BYTES, UpdateResult, Workspace, relative_path,
};

pub const PROTOCOL_VERSION: u32 = 1;

const METHODS: &[&str] = &[
    "initialize",
    "index/open",
    "index/status",
    "file/update",
    "file/changed",
    "selection/resolve",
    "symbol/search",
    "symbol/describe",
    "graph/neighbors",
    "graph/rank",
    "graph/trace",
    "graph/path",
    "graph/subgraph",
    "graph/entryPoints",
    "learning/plan",
    "learning/slice",
    "learning/fingerprints",
    "practice/render",
    "practice/inspect",
    "practice/locate",
    "practice/syntax",
];

const WORKERS: usize = 4;

#[derive(Deserialize)]
struct Message {
    id: Option<Value>,
    method: Option<String>,
    #[serde(default)]
    params: Value,
}

struct Job {
    id: Value,
    method: String,
    params: Value,
    cancellation: Cancellation,
}

enum FileChange {
    Text(PathBuf, String),
    Disk(Vec<PathBuf>),
}

#[derive(Default)]
struct State {
    workspace: RwLock<Option<Workspace>>,
    /// Changes that arrive while an index is being built, to apply once it exists.
    opening: Mutex<Option<Vec<FileChange>>>,
    running: Mutex<HashMap<String, Cancellation>>,
}

/// A panic in one request must not make every later request fail.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Output<W>(Mutex<W>);

impl<W: Write> Output<W> {
    fn respond(&self, id: &Value, result: EngineResult<Value>) {
        let message = match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(error) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": error.code.number(), "message": error.message },
            }),
        };
        let mut output = lock(&self.0);
        // The IDE is gone when writing fails. The reader notices the closed input.
        let _ = writeln!(output, "{message}").and_then(|()| output.flush());
    }
}

/// Serves requests until the input ends.
pub fn serve<R: BufRead, W: Write + Send + 'static>(input: R, output: W) {
    let output = Arc::new(Output(Mutex::new(output)));
    let state = Arc::new(State::default());
    let (sender, receiver) = channel::<Job>();
    let receiver = Arc::new(Mutex::new(receiver));
    let workers = (0..WORKERS)
        .map(|_| {
            let (state, output, receiver) = (state.clone(), output.clone(), receiver.clone());
            thread::Builder::new()
                .stack_size(STACK_BYTES)
                .spawn(move || work(&state, &output, &receiver))
                .expect("the system can start a thread")
        })
        .collect::<Vec<_>>();

    for line in input.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let message = match serde_json::from_str::<Message>(&line) {
            Ok(message) => message,
            Err(error) => {
                output.respond(
                    &Value::Null,
                    Err(EngineError::new(ErrorCode::ParseError, error.to_string())),
                );
                continue;
            }
        };
        let (Some(method), id) = (message.method, message.id) else {
            continue;
        };
        if method == "$/cancelRequest" {
            if let Some(id) = message.params.get("id")
                && let Some(cancellation) = lock(&state.running).get(&id.to_string())
            {
                cancellation.cancel();
            }
            continue;
        }
        let Some(id) = id else {
            continue;
        };
        match method.as_str() {
            "file/update" | "file/changed" => {
                let result = guard(|| change_files(&state, &method, message.params));
                output.respond(&id, result);
            }
            _ => {
                let cancellation = Cancellation::default();
                lock(&state.running).insert(id.to_string(), cancellation.clone());
                if method == "index/open" {
                    // Marked here, so that a change right behind this request is not lost.
                    *lock(&state.opening) = Some(Vec::new());
                }
                let job = Job {
                    id,
                    method,
                    params: message.params,
                    cancellation,
                };
                if sender.send(job).is_err() {
                    break;
                }
            }
        }
    }
    for cancellation in lock(&state.running).values() {
        cancellation.cancel();
    }
    drop(sender);
    for worker in workers {
        let _ = worker.join();
    }
}

fn work<W: Write>(state: &State, output: &Output<W>, receiver: &Mutex<Receiver<Job>>) {
    loop {
        let job = lock(receiver).recv();
        let Ok(job) = job else { return };
        let result = guard(|| {
            job.cancellation.check()?;
            run(state, &job.method, job.params, &job.cancellation)
        });
        lock(&state.running).remove(&job.id.to_string());
        output.respond(&job.id, result);
    }
}

fn guard(action: impl FnOnce() -> EngineResult<Value>) -> EngineResult<Value> {
    catch_unwind(AssertUnwindSafe(action)).unwrap_or_else(|_| {
        Err(EngineError::new(
            ErrorCode::Internal,
            "The request failed unexpectedly",
        ))
    })
}

fn parse<T: DeserializeOwned>(params: Value) -> EngineResult<T> {
    serde_json::from_value(params)
        .map_err(|error| EngineError::new(ErrorCode::InvalidParams, error.to_string()))
}

fn wire(result: impl Serialize) -> EngineResult<Value> {
    serde_json::to_value(result)
        .map_err(|error| EngineError::new(ErrorCode::Internal, error.to_string()))
}

fn not_open() -> EngineError {
    EngineError::new(ErrorCode::NotOpen, "No repository is open")
}

fn change_files(state: &State, method: &str, params: Value) -> EngineResult<Value> {
    #[derive(Deserialize)]
    struct Update {
        path: String,
        text: String,
    }
    #[derive(Deserialize)]
    struct Changed {
        paths: Vec<String>,
    }
    let change = if method == "file/update" {
        let Update { path, text } = parse(params)?;
        FileChange::Text(relative_path(&path)?, text)
    } else {
        let Changed { paths } = parse(params)?;
        FileChange::Disk(
            paths
                .iter()
                .map(|path| relative_path(path))
                .collect::<EngineResult<_>>()?,
        )
    };
    if let Some(waiting) = &mut *lock(&state.opening) {
        waiting.push(change);
        return wire(UpdateResult::default());
    }
    let mut workspace = state
        .workspace
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    wire(apply(workspace.as_mut().ok_or_else(not_open)?, change)?)
}

fn apply(workspace: &mut Workspace, change: FileChange) -> EngineResult<UpdateResult> {
    match change {
        FileChange::Text(path, text) => workspace.set_overlay(&path, text),
        FileChange::Disk(paths) => workspace.reload(&paths),
    }
}

fn open(state: &State, params: Value, cancellation: &Cancellation) -> EngineResult<IndexSummary> {
    #[derive(Deserialize)]
    struct Open {
        root: PathBuf,
        #[serde(default)]
        limits: IndexLimits,
    }
    let started = Instant::now();
    let result = parse::<Open>(params)
        .and_then(|Open { root, limits }| Workspace::open(&root, limits, cancellation));
    // Holding this lock until the index is in place keeps the reader from applying a change to
    // the previous index in between.
    let mut opening = lock(&state.opening);
    let waiting = opening.take().unwrap_or_default();
    let mut opened = result?;
    for change in waiting {
        // One file that cannot be read must not discard the whole index.
        let _ = apply(&mut opened, change);
    }
    let summary = opened.summary(started.elapsed().as_secs_f64() * 1_000.0);
    *state
        .workspace
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(opened);
    Ok(summary)
}

fn run(
    state: &State,
    method: &str,
    params: Value,
    cancellation: &Cancellation,
) -> EngineResult<Value> {
    if let Some(result) = run_without_index(state, method, &params, cancellation) {
        return result;
    }
    let guard = state
        .workspace
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    let workspace = guard.as_ref().ok_or_else(not_open)?;
    run_with_index(workspace, method, params, cancellation)
}

fn run_without_index(
    state: &State,
    method: &str,
    params: &Value,
    cancellation: &Cancellation,
) -> Option<EngineResult<Value>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Initialize {
        protocol_version: u32,
    }
    #[derive(Deserialize)]
    struct Render {
        reference: String,
        /// The current practice text. Absent when a file is made for the first time.
        text: Option<String>,
        edits: Vec<Edit>,
    }
    #[derive(Deserialize)]
    struct Inspect {
        reference: String,
        text: String,
        symbol: String,
    }
    #[derive(Deserialize)]
    struct Locate {
        text: String,
        symbol: String,
    }
    #[derive(Deserialize)]
    struct Syntax {
        text: String,
    }
    let params = params.clone();
    Some(match method {
        "initialize" => parse::<Initialize>(params).and_then(|request| {
            if request.protocol_version != PROTOCOL_VERSION {
                return Err(EngineError::new(
                    ErrorCode::UnsupportedVersion,
                    format!(
                        "This engine speaks protocol {PROTOCOL_VERSION}, not {}",
                        request.protocol_version
                    ),
                ));
            }
            Ok(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "engineVersion": env!("CARGO_PKG_VERSION"),
                "languages": ["python"],
                "methods": METHODS,
            }))
        }),
        "index/open" => open(state, params, cancellation).and_then(wire),
        "practice/render" => parse::<Render>(params).and_then(|request| {
            let text = request.text.as_deref().unwrap_or(&request.reference);
            wire(practice::render(&request.reference, text, &request.edits)?)
        }),
        "practice/inspect" => parse::<Inspect>(params).and_then(|request| {
            wire(practice::inspect(
                &request.reference,
                &request.text,
                &request.symbol,
            )?)
        }),
        "practice/locate" => parse::<Locate>(params)
            .and_then(|request| wire(practice::locate(&request.text, &request.symbol)?)),
        "practice/syntax" => {
            parse::<Syntax>(params).and_then(|request| wire(practice::check_syntax(&request.text)?))
        }
        _ => return None,
    })
}

fn run_with_index(
    workspace: &Workspace,
    method: &str,
    params: Value,
    cancellation: &Cancellation,
) -> EngineResult<Value> {
    #[derive(Deserialize)]
    struct Resolve {
        selections: Vec<SelectionInput>,
    }
    #[derive(Deserialize)]
    struct Search {
        query: String,
        limit: usize,
    }
    #[derive(Deserialize)]
    struct Describe {
        id: String,
    }
    #[derive(Deserialize)]
    struct Neighbors {
        id: String,
        direction: Direction,
        limit: usize,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Rank {
        roots: Vec<String>,
        max_ranked: Option<usize>,
        max_depth: Option<usize>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Trace {
        id: String,
        max_depth: usize,
        max_steps: usize,
    }
    #[derive(Deserialize)]
    struct Path {
        from: String,
        to: String,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Subgraph {
        roots: Vec<String>,
        depth: usize,
        max_nodes: usize,
    }
    #[derive(Deserialize)]
    struct EntryPoints {
        limit: usize,
    }
    #[derive(Deserialize)]
    struct Plan {
        roots: Vec<String>,
        #[serde(default)]
        options: PlanOptions,
    }
    #[derive(Deserialize)]
    struct Slice {
        targets: Vec<String>,
        #[serde(default)]
        tests: Vec<String>,
    }
    #[derive(Deserialize)]
    struct Fingerprints {
        #[serde(default)]
        paths: Vec<String>,
        #[serde(default)]
        symbols: Vec<String>,
    }
    match method {
        "index/status" => wire(workspace.summary(0.0)),
        "selection/resolve" => {
            let request = parse::<Resolve>(params)?;
            wire(selection::resolve(workspace, &request.selections)?)
        }
        "symbol/search" => {
            let request = parse::<Search>(params)?;
            wire(graph::search(workspace, &request.query, request.limit)?)
        }
        "symbol/describe" => {
            let symbol = workspace.symbol(&parse::<Describe>(params)?.id)?;
            Ok(json!({
                "symbol": workspace.wire_symbol(symbol)?,
                "facts": plan::symbol_facts(workspace, symbol)?,
                "text": workspace.symbol_text(symbol),
                "hash": workspace.symbol_hash(symbol),
            }))
        }
        "graph/neighbors" => {
            let request = parse::<Neighbors>(params)?;
            wire(graph::neighbors(
                workspace,
                workspace.symbol(&request.id)?,
                request.direction,
                request.limit,
            )?)
        }
        "graph/rank" => {
            let request = parse::<Rank>(params)?;
            let defaults = RankLimits::default();
            let limits = RankLimits {
                max_ranked: request.max_ranked.unwrap_or(defaults.max_ranked),
                max_depth: request.max_depth.unwrap_or(defaults.max_depth),
                ..defaults
            };
            wire(graph::rank_dependencies(
                workspace,
                &request.roots,
                limits,
                cancellation,
            )?)
        }
        "graph/trace" => {
            let request = parse::<Trace>(params)?;
            wire(graph::trace(
                workspace,
                workspace.symbol(&request.id)?,
                request.max_depth,
                request.max_steps,
                cancellation,
            )?)
        }
        "graph/path" => {
            let request = parse::<Path>(params)?;
            wire(graph::find_path(
                workspace,
                workspace.symbol(&request.from)?,
                workspace.symbol(&request.to)?,
                100_000,
                cancellation,
            )?)
        }
        "graph/subgraph" => {
            let request = parse::<Subgraph>(params)?;
            let roots = request
                .roots
                .iter()
                .map(|id| workspace.symbol(id))
                .collect::<EngineResult<Vec<_>>>()?;
            wire(graph::subgraph(
                workspace,
                &roots,
                request.depth,
                request.max_nodes,
                cancellation,
            )?)
        }
        "graph/entryPoints" => wire(graph::entry_points(
            workspace,
            parse::<EntryPoints>(params)?.limit,
        )?),
        "learning/plan" => {
            let request = parse::<Plan>(params)?;
            wire(plan::plan(
                workspace,
                &request.roots,
                &request.options,
                cancellation,
            )?)
        }
        "learning/slice" => {
            let request = parse::<Slice>(params)?;
            wire(slice::slice(
                workspace,
                &SliceRequest {
                    targets: &request.targets,
                    tests: &request.tests,
                },
                cancellation,
            )?)
        }
        "learning/fingerprints" => {
            let request = parse::<Fingerprints>(params)?;
            wire(workspace.fingerprints(&request.paths, &request.symbols))
        }
        _ => Err(EngineError::new(
            ErrorCode::MethodNotFound,
            format!("Unknown method {method}"),
        )),
    }
}
