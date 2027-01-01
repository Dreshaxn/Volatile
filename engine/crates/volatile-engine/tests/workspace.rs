/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/
mod support;

use support::{Repository, SHOP};
use volatile_engine::error::Cancellation;
use volatile_engine::graph::{Direction, find_path, neighbors, trace};
use volatile_engine::plan::{PlanOptions, plan, symbol_facts};
use volatile_engine::practice::inspect;
use volatile_engine::selection::{SelectionInput, SelectionIssue, SelectionMatch, resolve};
use volatile_engine::slice::{SliceRequest, slice};
use volatile_engine::text::{Position, TextRange};
use volatile_engine::workspace::Workspace;

const SERVICE: &str = "shop/service.py";

fn select(path: &str, range: Option<[usize; 4]>) -> SelectionInput {
    SelectionInput {
        id: "s".into(),
        path: path.into(),
        range: range.map(|[start_line, start, end_line, end]| TextRange {
            start: Position {
                line: start_line,
                character: start,
            },
            end: Position {
                line: end_line,
                character: end,
            },
        }),
    }
}

/// Resolves one selection to its symbols, or to the reason and the candidates.
fn mapped(
    workspace: &Workspace,
    selection: SelectionInput,
) -> Result<(Vec<String>, SelectionMatch), (SelectionIssue, Vec<String>)> {
    let mut result = resolve(workspace, &[selection]).unwrap();
    let mapping = result.mappings.remove(0);
    match (mapping.matched, mapping.issue) {
        (Some(matched), None) => Ok((mapping.symbol_ids, matched)),
        (None, Some(issue)) => Err((issue, mapping.candidates)),
        other => panic!("{other:?}"),
    }
}

#[test]
fn maps_selections_to_definitions() {
    let repository = Repository::new(&[(
        "a.py",
        "import os\n\n# note\n\n\n@wraps\ndef first(x):\n    def inner():\n        return '😀' + x\n    return inner\n\n\nclass Box:\n    size = 1\n\n    def open(self):\n        return self\n\n    def shut(self):\n        return self\n\n\nVALUE = 3\n",
    )]);
    let workspace = repository.open();
    let id = |name: &str| format!("a.py:{name}");
    let map = |range: [usize; 4]| mapped(&workspace, select("a.py", Some(range)));

    // A cursor in a body, in a nested function, on a decorator and in the indentation of a method.
    for (cursor, name) in [
        ([9, 6, 9, 6], "first"),
        ([8, 10, 8, 10], "first"),
        ([5, 2, 5, 2], "first"),
        ([15, 0, 15, 0], "Box.open"),
        ([13, 6, 13, 6], "Box"),
    ] {
        assert_eq!(map(cursor), Ok((vec![id(name)], SelectionMatch::Enclosing)));
    }
    // Whole definitions, with blank lines and comments around them.
    assert_eq!(
        map([2, 0, 11, 0]),
        Ok((vec![id("first")], SelectionMatch::Exact))
    );
    assert_eq!(
        map([4, 0, 21, 0]),
        Ok((vec![id("first"), id("Box")], SelectionMatch::Exact))
    );
    // Text inside one definition.
    assert_eq!(
        map([13, 4, 13, 12]),
        Ok((vec![id("Box")], SelectionMatch::Enclosing))
    );
    // Cutting through two methods or two functions is a question, not a guess.
    assert_eq!(
        map([16, 8, 18, 12]),
        Err((
            SelectionIssue::AmbiguousRoot,
            vec![id("Box.open"), id("Box.shut")]
        ))
    );
    assert_eq!(map([2, 0, 2, 6]), Err((SelectionIssue::NoSymbol, vec![])));
    assert_eq!(map([3, 0, 3, 0]), Err((SelectionIssue::NoSymbol, vec![])));
    assert_eq!(
        map([22, 0, 22, 9]),
        Err((SelectionIssue::ModuleCode, vec![]))
    );
    // UTF-16: the emoji takes two units, so 17 is inside it.
    assert_eq!(
        map([8, 17, 8, 18]),
        Err((SelectionIssue::InvalidRange, vec![]))
    );
    assert_eq!(
        map([99, 0, 99, 1]),
        Err((SelectionIssue::InvalidRange, vec![]))
    );
    assert_eq!(
        mapped(&workspace, select("a.py", None)),
        Ok((vec![id("first"), id("Box")], SelectionMatch::File))
    );
    assert_eq!(
        mapped(&workspace, select("missing.py", None)),
        Err((SelectionIssue::UnknownFile, vec![]))
    );
    assert!(resolve(&workspace, &[select("../a.py", None)]).is_err());
}

#[test]
fn plans_dependencies_before_their_users() {
    let repository = Repository::new(SHOP);
    let workspace = repository.open();
    let result = plan(
        &workspace,
        &["shop/service.py:Checkout".into()],
        &PlanOptions::default(),
        &Cancellation::default(),
    )
    .unwrap();
    assert_eq!(
        result
            .tasks
            .iter()
            .map(|task| (
                task.symbol.id.as_str(),
                task.reason,
                task.prerequisites.iter().map(String::as_str).collect(),
                task.tests
                    .iter()
                    .map(|test| (test.id.as_str(), test.is_direct))
                    .collect(),
            ))
            .collect::<Vec<(&str, &str, Vec<&str>, Vec<(&str, bool)>)>>(),
        [
            (
                "shop/pricing.py:subtotal",
                "dependency",
                vec![],
                vec![("tests/test_service.py:test_pay", false)]
            ),
            (
                "shop/service.py:Checkout.__init__",
                "selected",
                vec![],
                vec![
                    ("tests/test_service.py:test_pay", true),
                    ("tests/test_service.py:test_refund", true)
                ]
            ),
            (
                "shop/service.py:Checkout.pay",
                "selected",
                vec!["shop/pricing.py:subtotal"],
                vec![("tests/test_service.py:test_pay", true)]
            ),
            (
                "shop/service.py:Checkout.refund",
                "selected",
                vec![],
                vec![("tests/test_service.py:test_refund", true)]
            ),
        ]
    );
    let references = result
        .references
        .iter()
        .map(|reference| (reference.symbol.id.as_str(), reference.role))
        .collect::<Vec<_>>();
    for expected in [
        ("shop/models.py:Order", "model"),
        ("shop/pricing.py:with_tax", "helper"),
        ("shop/repository.py:Repository.save", "helper"),
    ] {
        assert!(references.contains(&expected), "{references:?}");
    }
    assert!(!result.truncated && result.cycles.is_empty());
}

#[test]
fn plans_what_a_package_passes_on_from_its_modules() {
    const CORE: &str = "def total(items):\n    result = 0\n    for item in items:\n        result += item\n    return result\n";
    let repository = Repository::new(&[
        (
            "pkg/__init__.py",
            "from .api import *\nfrom .orders import Order\n",
        ),
        ("pkg/api.py", "from .core import total\n"),
        ("pkg/core.py", CORE),
        (
            "pkg/orders.py",
            "class Order:\n    @classmethod\n    def empty(cls):\n        return cls.of([])\n\n    @classmethod\n    def of(cls, items):\n        order = cls()\n        if items:\n            order.items = items\n        return order\n",
        ),
        (
            "app.py",
            "from pkg import Order, total\n\n\ndef report(items):\n    return Order.empty(), total(items)\n",
        ),
    ]);
    let mut workspace = repository.open();
    let cancellation = Cancellation::default();
    let summary = |workspace: &Workspace| {
        let roots = ["app.py:report".to_owned()];
        let result = plan(workspace, &roots, &PlanOptions::default(), &cancellation).unwrap();
        let slice = slice(
            workspace,
            &SliceRequest {
                targets: &roots,
                tests: &[],
            },
            &cancellation,
        )
        .unwrap();
        let external = result
            .external_modules
            .into_iter()
            .map(|module| module.name);
        (
            result
                .tasks
                .into_iter()
                .map(|task| task.symbol.id)
                .collect::<Vec<_>>(),
            external.collect::<Vec<_>>(),
            slice.external_modules,
        )
    };
    let none = Vec::<String>::new();
    let expected = (
        [
            "pkg/core.py:total",
            "pkg/orders.py:Order.of",
            "app.py:report",
        ]
        .map(str::to_owned)
        .to_vec(),
        none.clone(),
        none.clone(),
    );
    assert_eq!(summary(&workspace), expected);

    // The edited file is two imports away from the one that uses it.
    let core = std::path::Path::new("pkg/core.py");
    workspace
        .set_overlay(core, CORE.replace("total", "add"))
        .unwrap();
    assert_eq!(summary(&workspace).0, expected.0[1..]);
    workspace.set_overlay(core, CORE.to_owned()).unwrap();
    assert_eq!(summary(&workspace), expected);
}

#[test]
fn recognizes_recursion_through_any_receiver() {
    let source = "class Tree:\n    def depth(this):\n        return this.depth()\n\n    @classmethod\n    def build(cls):\n        return cls.build()\n\n    @staticmethod\n    def parse(self):\n        return self.parse()\n\ndef visit(node):\n    return node.visit()\n";
    let repository = Repository::new(&[("tree.py", source)]);
    let workspace = repository.open();
    // A session has only the text of its files, so both ways have to agree.
    let is_recursive = ["Tree.depth", "Tree.build", "Tree.parse", "visit"].map(|name| {
        let symbol = workspace.symbol(&format!("tree.py:{name}")).unwrap();
        let indexed = symbol_facts(&workspace, symbol).unwrap().unwrap();
        let practice = inspect(source, source, name).unwrap();
        assert_eq!(practice.expected, indexed);
        assert_eq!(practice.actual, Some(indexed.clone()));
        indexed.is_recursive
    });
    assert_eq!(is_recursive, [true, true, false, false]);
}

#[test]
fn groups_cycles_and_shares_dependencies() {
    let repository = Repository::new(&[(
        "a.py",
        "def base(x):\n    for i in x:\n        yield i\n\ndef odd(n):\n    base(n)\n    return False if n == 0 else even(n - 1)\n\ndef even(n):\n    base(n)\n    return True if n == 0 else odd(n - 1)\n\ndef main():\n    return via()\n\ndef via(): return even(2)\n",
    )]);
    let workspace = repository.open();
    let result = plan(
        &workspace,
        &["a.py:main".into(), "a.py:odd".into(), "a.py:even".into()],
        &PlanOptions::default(),
        &Cancellation::default(),
    )
    .unwrap();
    assert_eq!(
        result
            .tasks
            .iter()
            .map(|task| (
                task.symbol.name.as_str(),
                task.cycle,
                task.prerequisites.len()
            ))
            .collect::<Vec<_>>(),
        // `main` reaches the cycle only through `via`, which is supplied.
        [
            ("base", None, 0),
            ("odd", Some(0), 1),
            ("even", Some(0), 1),
            ("main", None, 1)
        ]
    );
    assert_eq!(result.cycles, [["a.py:odd", "a.py:even"]]);
}

#[test]
fn answers_exploration_questions_with_their_uncertainty() {
    let repository = Repository::new(SHOP);
    let workspace = repository.open();
    let pay = workspace.symbol("shop/service.py:Checkout.pay").unwrap();
    let outgoing = neighbors(&workspace, pay, Direction::Outgoing, 50).unwrap();
    let ids = outgoing
        .neighbors
        .iter()
        .map(|neighbor| neighbor.symbol.id.as_str())
        .collect::<Vec<_>>();
    for id in [
        "shop/pricing.py:subtotal",
        "shop/repository.py:Repository.save",
    ] {
        assert!(ids.contains(&id), "{ids:?}");
    }
    let limited = neighbors(&workspace, pay, Direction::Outgoing, 1).unwrap();
    assert!(limited.truncated && limited.neighbors.len() == 1);
    let incoming = neighbors(&workspace, pay, Direction::Incoming, 50).unwrap();
    assert_eq!(
        incoming.neighbors[0].reference_path,
        "tests/test_service.py"
    );

    let result = trace(&workspace, pay, 4, 100, &Cancellation::default()).unwrap();
    assert_eq!(
        result
            .steps
            .iter()
            .map(|step| (step.depth, step.name.as_str(), step.symbol.is_some()))
            .collect::<Vec<_>>(),
        [
            (0, "order.is_paid", true),
            (0, "subtotal", true),
            (0, "with_tax", true),
            (1, "logger.debug", false),
            (0, "self.repository.save", true),
        ]
    );
    let test = workspace.symbol("tests/test_service.py:test_pay").unwrap();
    let save = workspace
        .symbol("shop/repository.py:Repository.save")
        .unwrap();
    let cancellation = Cancellation::default();
    let path = find_path(&workspace, test, save, 1_000, &cancellation)
        .unwrap()
        .unwrap();
    assert_eq!(
        path.iter()
            .map(|step| step.name.as_str())
            .collect::<Vec<_>>(),
        ["test_pay", "pay", "save"]
    );
    assert_eq!(
        find_path(&workspace, save, test, 1_000, &cancellation).unwrap(),
        None
    );
    cancellation.cancel();
    assert!(trace(&workspace, pay, 4, 100, &cancellation).is_err());
}

#[test]
fn follows_edits_overlays_and_deletions() {
    let repository = Repository::new(SHOP);
    let mut workspace = repository.open();
    let before = workspace.fingerprints(
        &["shop/pricing.py".into()],
        &[
            "shop/pricing.py:subtotal".into(),
            "shop/pricing.py:with_tax".into(),
        ],
    );
    let path = std::path::Path::new("shop/pricing.py");
    workspace
        .set_overlay(
            path,
            "def with_tax(amount: float) -> float:\n    logger.debug('tax')\n    return amount * (1 + TAX)\n\ndef subtotal(items):\n    return with_tax(0)\n".into(),
        )
        .unwrap();
    let after = workspace.fingerprints(
        &["shop/pricing.py".into()],
        &[
            "shop/pricing.py:subtotal".into(),
            "shop/pricing.py:with_tax".into(),
        ],
    );
    assert_ne!(before.files, after.files);
    assert_ne!(
        before.symbols["shop/pricing.py:subtotal"],
        after.symbols["shop/pricing.py:subtotal"]
    );
    // Moving a function does not change it.
    assert_eq!(
        before.symbols["shop/pricing.py:with_tax"],
        after.symbols["shop/pricing.py:with_tax"]
    );

    // Closing the editor without saving returns to the file on disk.
    workspace.reload(&[path.into()]).unwrap();
    let reverted = workspace.fingerprints(&["shop/pricing.py".into()], &[]);
    assert_eq!(before.files, reverted.files);

    std::fs::remove_file(repository.root.join(path)).unwrap();
    workspace.reload(&[path.into()]).unwrap();
    assert!(workspace.symbol("shop/pricing.py:subtotal").is_err());
    let pay = workspace.symbol("shop/service.py:Checkout.pay").unwrap();
    let outgoing = neighbors(&workspace, pay, Direction::Outgoing, 50).unwrap();
    assert!(
        outgoing
            .open_references
            .iter()
            .any(|reference| reference.name == "subtotal")
    );
    assert_eq!(
        workspace
            .source(std::path::Path::new(SERVICE))
            .unwrap()
            .hash
            .len(),
        64
    );

    // Only the folder is reported when a whole folder is moved.
    let draft = std::path::Path::new("shop/draft.py");
    workspace
        .set_overlay(draft, "def draft(): pass\n".into())
        .unwrap();
    std::fs::rename(repository.root.join("shop"), repository.root.join("store")).unwrap();
    workspace.reload(&["shop".into(), "store".into()]).unwrap();
    let mut files = workspace.project().files.keys().collect::<Vec<_>>();
    files.retain(|path| !path.starts_with("tests"));
    files.sort();
    assert_eq!(
        files,
        [
            draft,
            std::path::Path::new("store/__init__.py"),
            std::path::Path::new("store/models.py"),
            std::path::Path::new("store/repository.py"),
            std::path::Path::new("store/service.py"),
        ]
    );
}

#[test]
fn leaves_environments_and_ignored_folders_out() {
    let repository = Repository::new(&[
        (".gitignore", "out/\n"),
        ("app/main.py", "def run(): pass\n"),
        ("out/copy.py", "def run(): pass\n"),
        ("my-env/pyvenv.cfg", ""),
        ("my-env/lib/thing.py", "def run(): pass\n"),
        ("node_modules/x/y.py", "def run(): pass\n"),
        ("build/lib/app/main.py", "def run(): pass\n"),
        ("app/__init__.py", ""),
        ("app/build/__init__.py", ""),
        ("app/build/wheel.py", "def make(): pass\n"),
        ("services/api/pyproject.toml", ""),
        ("services/api/src/api/__init__.py", ""),
        ("services/api/src/api/core.py", "def run(): pass\n"),
    ]);
    let mut workspace = repository.open();
    let summary = workspace.summary(0.0);
    assert_eq!(summary.files, 6);
    let make = workspace.symbol("app/build/wheel.py:make").unwrap();
    assert_eq!(
        workspace.wire_symbol(make).unwrap().ownership,
        "application"
    );
    assert_eq!(
        summary.source_roots,
        ["", "services/api", "services/api/src"]
    );

    // A change must not bring in what opening the repository leaves out.
    repository.write("app/new.py", "def run(): pass\n");
    let changed = [
        "out/copy.py",
        "my-env/lib/thing.py",
        "node_modules/x/y.py",
        "app/new.py",
    ];
    workspace.reload(&changed.map(Into::into)).unwrap();
    for path in ["out/copy.py", "app/unsaved.py"] {
        workspace
            .set_overlay(std::path::Path::new(path), "def draft(): pass\n".into())
            .unwrap();
    }
    let mut found = workspace.project().files.keys().collect::<Vec<_>>();
    found.retain(|path| {
        changed.iter().any(|other| path.ends_with(other)) || path.ends_with("unsaved.py")
    });
    found.sort();
    assert_eq!(
        found,
        [
            std::path::Path::new("app/new.py"),
            std::path::Path::new("app/unsaved.py")
        ]
    );
}
