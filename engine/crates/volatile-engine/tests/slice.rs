/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/
mod support;

use std::collections::BTreeMap;

use support::{Repository, SHOP};
use volatile_engine::error::Cancellation;
use volatile_engine::slice::{Slice, SliceRequest, slice};

fn cut(repository: &Repository, targets: &[&str], tests: &[&str]) -> Slice {
    let own = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();
    slice(
        &repository.open(),
        &SliceRequest {
            targets: &own(targets),
            tests: &own(tests),
        },
        &Cancellation::default(),
    )
    .unwrap()
}

fn texts(slice: &Slice) -> BTreeMap<&str, &str> {
    slice
        .files
        .iter()
        .map(|file| (file.path.as_str(), file.text.as_str()))
        .collect()
}

#[test]
fn keeps_exactly_what_a_method_and_its_test_need() {
    let repository = Repository::new(SHOP);
    let result = cut(
        &repository,
        &["shop/service.py:Checkout.pay"],
        &["tests/test_service.py:test_pay"],
    );
    let files = texts(&result);
    assert_eq!(
        result
            .files
            .iter()
            .map(|file| (file.path.as_str(), file.role))
            .collect::<Vec<_>>(),
        [
            ("shop/__init__.py", "package"),
            ("shop/models.py", "support"),
            ("shop/pricing.py", "support"),
            ("shop/repository.py", "support"),
            ("shop/service.py", "target"),
            ("tests/conftest.py", "test"),
            ("tests/test_service.py", "test"),
        ]
    );
    assert_eq!(
        files["shop/pricing.py"],
        "import logging\n\nTAX = 0.2\nlogger = logging.getLogger(__name__)\n\n\ndef subtotal(items: list[int]) -> int:\n    \"\"\"Add up the item prices.\"\"\"\n    total = 0\n    for item in items:\n        total += item\n    return total\n\n\ndef with_tax(amount: float) -> float:\n    logger.debug('tax')\n    return amount * (1 + TAX)\n"
    );
    assert!(files["shop/service.py"].contains("def pay"));
    assert!(!files["shop/service.py"].contains("def refund"));
    assert!(files["shop/repository.py"].contains("def save"));
    assert!(!files["shop/repository.py"].contains("def delete"));
    assert!(files["shop/models.py"].contains("def is_paid"));
    assert!(!files["shop/models.py"].contains("def describe"));
    assert!(!files["tests/conftest.py"].contains("unused"));
    assert!(!files["tests/test_service.py"].contains("test_refund"));
    assert_eq!(result.external_modules, ["pytest"]);
}

#[test]
fn follows_module_access_reexports_wildcards_and_guarded_imports() {
    let repository = Repository::new(&[
        ("pkg/__init__.py", "from .core import build\n"),
        (
            "pkg/core.py",
            "from .shared import *\n\ndef build():\n    return helper()\n",
        ),
        (
            "pkg/shared.py",
            "def helper():\n    return LIMITS['a']\n\nLIMITS = {}\nLIMITS['a'] = 1\n\ndef other(): pass\n",
        ),
        ("pkg/util/__init__.py", ""),
        (
            "pkg/util/text.py",
            "def clean(value): return value.strip()\ndef dirty(value): return value\n",
        ),
        (
            "main.py",
            "from __future__ import annotations\nfrom typing import TYPE_CHECKING\nimport pkg\nimport pkg.util.text\nfrom pkg.util import text as t\nif TYPE_CHECKING:\n    from pkg.types import Thing\ntry:\n    import ujson as json\nexcept ImportError:\n    import json\n\n\ndef run(value: Thing):\n    pkg.build()\n    pkg.util.text.clean(value)\n    return json.dumps(t.clean(value))\n",
        ),
        ("pkg/types.py", "class Thing:\n    size: int = 0\n"),
    ]);
    let result = cut(&repository, &["main.py:run"], &[]);
    let files = texts(&result);
    assert!(files["main.py"].starts_with("from __future__ import annotations\n"));
    assert!(files["main.py"].contains("except ImportError"));
    assert!(files["pkg/__init__.py"].contains("from .core import build"));
    assert!(files["pkg/core.py"].contains("from .shared import *"));
    assert!(files["pkg/shared.py"].contains("LIMITS['a'] = 1"));
    assert!(!files["pkg/shared.py"].contains("other"));
    assert!(files["pkg/util/text.py"].contains("clean"));
    assert!(!files["pkg/util/text.py"].contains("dirty"));
    assert!(files["pkg/types.py"].contains("Thing"));
    assert_eq!(result.external_modules, ["ujson"]);
}

#[test]
fn survives_import_cycles_and_inherited_methods() {
    let repository = Repository::new(&[
        (
            "a.py",
            "import b\n\nclass Base:\n    def run(self):\n        return self.step()\n    def step(self):\n        raise NotImplementedError\n    def idle(self): pass\n\ndef go():\n    return b.Child().run()\n",
        ),
        (
            "b.py",
            "import a\n\nclass Child(a.Base):\n    def step(self):\n        return 1\n    def idle(self): pass\n",
        ),
    ]);
    let result = cut(&repository, &["a.py:go"], &[]);
    let files = texts(&result);
    assert!(files["b.py"].contains("def step"));
    assert!(files["a.py"].contains("def step"));
    assert!(!files["a.py"].contains("idle") && !files["b.py"].contains("idle"));
}

#[test]
fn keeps_members_that_class_level_code_reads_and_modules_made_at_run_time() {
    let repository = Repository::new(&[
        (
            "a.py",
            "from lib.six.moves import queue\n\nclass Loader:\n    def get_code(self): pass\n    get_source = get_code\n    def idle(self): pass\n\ndef run():\n    return Loader(), queue\n",
        ),
        ("lib/__init__.py", ""),
        (
            "lib/six.py",
            "import sys, types\nimport lib.six.moves\n\nmoves = types.ModuleType(__name__ + '.moves')\nsys.modules[moves.__name__] = moves\nfor name in ['queue']:\n    setattr(moves, name, 1)\n",
        ),
    ]);
    let result = cut(&repository, &["a.py:run"], &[]);
    let files = texts(&result);
    assert!(files["a.py"].contains("def get_code") && !files["a.py"].contains("idle"));
    assert!(files["lib/six.py"].contains("setattr(moves, name, 1)"));
    assert!(files["lib/six.py"].contains("import sys, types"));
    assert!(result.external_modules.is_empty());
}

#[test]
fn keeps_methods_that_a_base_class_outside_the_repository_calls() {
    let repository = Repository::new(&[
        (
            "pkg/__init__.py",
            "'''The package.'''\nfrom . import part\n\ndef run():\n    return part.Child(), part.Plain()\n",
        ),
        (
            "pkg/part.py",
            "import ast\n\nclass Base(ast.NodeVisitor):\n    def visit_Name(self, node): pass\n\nclass Child(Base):\n    def visit_Call(self, node): pass\n\nclass Plain:\n    def unused(self): pass\n",
        ),
    ]);
    let result = cut(&repository, &["pkg/__init__.py:run"], &[]);
    let files = texts(&result);
    assert!(files["pkg/__init__.py"].starts_with("'''The package.'''"));
    let part = files["pkg/part.py"];
    assert!(part.contains("visit_Name") && part.contains("visit_Call"));
    assert!(!part.contains("unused"));
}

#[test]
fn keeps_calls_that_initialize_a_module() {
    let repository = Repository::new(&[(
        "codes.py",
        "CODES = {}\n\ndef _init():\n    CODES['ok'] = 200\n\n_init()\nprint('loaded')\n'''A note.'''\n\ndef get(name):\n    return CODES[name]\n\ndef main(): pass\n\nif __name__ == '__main__':\n    main()\n",
    )]);
    let result = cut(&repository, &["codes.py:get"], &[]);
    assert_eq!(
        texts(&result)["codes.py"],
        "CODES = {}\n\ndef _init():\n    CODES['ok'] = 200\n\n_init()\n\n\ndef get(name):\n    return CODES[name]\n"
    );
    // Only `print` would have done something on import.
    assert_eq!(result.omitted_statements, 1);
}
