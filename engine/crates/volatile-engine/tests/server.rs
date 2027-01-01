/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/
mod support;

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};
use support::{Repository, SHOP};

/// The real process, driven the way the IDE drives it.
struct Engine {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    next: i64,
    early: HashMap<i64, Value>,
}

impl Engine {
    fn start() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_volatile-engine"))
            .args(["serve", "--stdio"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            input: child.stdin.take(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
            next: 0,
            early: HashMap::new(),
        }
    }

    fn send_line(&mut self, line: &str) {
        let input = self.input.as_mut().unwrap();
        writeln!(input, "{line}").unwrap();
        input.flush().unwrap();
    }

    fn send(&mut self, method: &str, params: Value) -> i64 {
        self.next += 1;
        let id = self.next;
        self.send_line(
            &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string(),
        );
        id
    }

    fn read(&mut self) -> Value {
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn wait(&mut self, id: i64) -> Value {
        loop {
            if let Some(response) = self.early.remove(&id) {
                return response;
            }
            let response = self.read();
            self.early
                .insert(response["id"].as_i64().unwrap(), response);
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        self.wait(id)
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn runs_a_session_from_selection_to_inspection() {
    let repository = Repository::new(SHOP);
    let mut engine = Engine::start();
    let hello = engine.call("initialize", json!({ "protocolVersion": 1 }));
    assert_eq!(hello["result"]["languages"], json!(["python"]));
    let early = engine.call("symbol/search", json!({ "query": "pay", "limit": 5 }));
    assert_eq!(early["error"]["code"], 1);
    let opened = engine.call("index/open", json!({ "root": repository.root }));
    assert_eq!(opened["result"]["files"], 7);

    let resolved = engine.call(
        "selection/resolve",
        json!({ "selections": [{
            "id": "a",
            "path": "shop/service.py",
            "range": { "start": { "line": 14, "character": 8 }, "end": { "line": 14, "character": 8 } },
        }] }),
    );
    let root = resolved["result"]["roots"][0]["id"].clone();
    assert_eq!(root, "shop/service.py:Checkout.pay");
    let plan = engine.call("learning/plan", json!({ "roots": [root] }));
    let test = plan["result"]["tasks"][1]["tests"][0]["id"].clone();
    assert_eq!(test, "tests/test_service.py:test_pay");
    let slice = engine.call(
        "learning/slice",
        json!({ "targets": [root], "tests": [test] }),
    );
    let reference = slice["result"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|file| file["role"] == "target")
        .unwrap()["text"]
        .clone();
    let practice = engine.call(
        "practice/render",
        json!({ "reference": reference, "edits": [{
            "symbol": "Checkout.pay",
            "replacement": { "kind": "stub", "keepDocstring": true, "comments": ["Try it"] },
        }] }),
    );
    let text = practice["result"]["text"].clone();
    assert!(!text.as_str().unwrap().contains("with_tax(subtotal"));
    let inspection = engine.call(
        "practice/inspect",
        json!({ "reference": reference, "text": text, "symbol": "Checkout.pay" }),
    );
    assert_eq!(inspection["result"]["actual"]["isPlaceholder"], true);

    // A question sees every change that was sent before it, without waiting for the reply.
    engine.send(
        "file/update",
        json!({ "path": "shop/new.py", "text": "def fresh_name(): pass\n" }),
    );
    let found = engine.call(
        "symbol/search",
        json!({ "query": "fresh_name", "limit": 5 }),
    );
    assert_eq!(found["result"][0]["path"], "shop/new.py");
}

#[test]
fn reports_errors_and_keeps_running() {
    let mut engine = Engine::start();
    engine.send_line("not json");
    assert_eq!(engine.read()["error"]["code"], -32700);
    for (method, params, code) in [
        ("initialize", json!({ "protocolVersion": 99 }), 4),
        ("index/open", json!({ "root": "/does/not/exist" }), 2),
        ("index/open", json!({}), -32602),
        (
            "file/update",
            json!({ "path": "../a.py", "text": "" }),
            -32602,
        ),
        ("file/update", json!({ "path": "a.py", "text": "" }), 1),
        (
            "practice/inspect",
            json!({ "reference": "", "text": "", "symbol": "a" }),
            3,
        ),
    ] {
        assert_eq!(
            engine.call(method, params)["error"]["code"],
            code,
            "{method}"
        );
    }
    let repository = Repository::new(SHOP);
    engine.call("index/open", json!({ "root": repository.root }));
    assert_eq!(engine.call("nope", json!({}))["error"]["code"], -32601);
    assert_eq!(engine.call("index/status", json!({}))["result"]["files"], 7);
}

#[test]
fn survives_deeply_nested_source() {
    let deep = format!("def deep():\n    return {}1\n", "1 + ".repeat(20_000));
    let repository = Repository::new(&[("deep.py", &deep)]);
    let mut engine = Engine::start();
    let opened = engine.call("index/open", json!({ "root": repository.root }));
    assert_eq!(opened["result"]["symbols"], 1);
    for (method, params) in [
        ("learning/plan", json!({ "roots": ["deep.py:deep"] })),
        ("learning/slice", json!({ "targets": ["deep.py:deep"] })),
        (
            "file/update",
            json!({ "path": "deep.py", "text": deep.replace("deep()", "deeper()") }),
        ),
    ] {
        assert!(
            engine.call(method, params)["result"].is_object(),
            "{method}"
        );
    }
}

#[test]
fn cancels_requests_and_stops_with_its_input() {
    // Enough files that indexing is still running when the cancellation arrives.
    let repository = Repository::new(&[]);
    let body = "def f(a):\n    return a\n\n".repeat(400);
    for index in 0..600 {
        repository.write(&format!("m{index}.py"), &body);
    }
    let mut engine = Engine::start();
    let id = engine.send("index/open", json!({ "root": repository.root }));
    engine.send_line(&json!({ "method": "$/cancelRequest", "params": { "id": id } }).to_string());
    assert_eq!(engine.wait(id)["error"]["code"], -32800);
    drop(engine.input.take());
    assert!(engine.child.wait().unwrap().success());
}
