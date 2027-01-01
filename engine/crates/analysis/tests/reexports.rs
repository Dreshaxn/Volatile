/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

//! Names that a module imports and that other modules then import from it, as packages do in
//! `__init__.py`.

use analysis::{PythonParser, ReferenceResolver, ResolvedProject};

fn resolve(files: &[(&str, &str)]) -> ResolvedProject {
    let mut parser = PythonParser::new().expect("grammar");
    ReferenceResolver::default().resolve(
        files
            .iter()
            .map(|(path, source)| parser.analyze(path, source).expect("analysis"))
            .collect::<Vec<_>>(),
    )
}

/// What the symbols of one file depend on, as `source -> path:target`.
fn dependencies(project: &ResolvedProject, path: &str) -> Vec<String> {
    project
        .dependencies
        .iter()
        .filter(|edge| edge.source.relative_path.to_str() == Some(path))
        .map(|edge| {
            format!(
                "{} -> {}:{}",
                edge.source.qualified_name,
                edge.target.relative_path.display(),
                edge.target.qualified_name
            )
        })
        .collect()
}

#[test]
fn follows_every_form_of_reexport() {
    let project = resolve(&[
        (
            "pkg/__init__.py",
            "from .core import build, Store as Shop\nfrom .text import *\nfrom . import tools as kit\nimport pkg.deep\n",
        ),
        (
            "pkg/core.py",
            "from .impl import build\nclass Store:\n    def load(self): pass\n",
        ),
        ("pkg/impl.py", "def build(): pass\n"),
        ("pkg/text.py", "def clean(): pass\ndef _private(): pass\n"),
        ("pkg/tools.py", "def cut(): pass\n"),
        ("pkg/deep.py", "def dive(): pass\n"),
        (
            "named.py",
            "from pkg import build, Shop, clean, kit
def chain(): build()
def renamed(shop: Shop): shop.load()
def member(): Shop.load(None)
def wildcard(): clean()
def module(): kit.cut()
",
        ),
        (
            "qualified.py",
            "import pkg
import pkg as alias
def chain(): pkg.build()
def member(): alias.Shop.load(None)
def module(): pkg.kit.cut()
",
        ),
        // A name that starts with `_` is not part of a wildcard import.
        (
            "private.py",
            "from pkg import _private\ndef run(): _private()\n",
        ),
    ]);
    assert_eq!(
        [
            dependencies(&project, "named.py"),
            dependencies(&project, "qualified.py"),
            dependencies(&project, "private.py"),
        ],
        [
            vec![
                "chain -> pkg/impl.py:build",
                "member -> pkg/core.py:Store.load",
                "module -> pkg/tools.py:cut",
                "renamed -> pkg/core.py:Store",
                "renamed -> pkg/core.py:Store.load",
                "wildcard -> pkg/text.py:clean",
            ],
            vec![
                "chain -> pkg/impl.py:build",
                "member -> pkg/core.py:Store.load",
                "module -> pkg/tools.py:cut",
            ],
            vec![],
        ]
    );
}

#[test]
fn circular_reexports_end_and_still_find_definitions() {
    let project = resolve(&[
        // Nobody defines `lost`. `found` is defined by one member of the circle.
        (
            "a.py",
            "from b import lost, found\nfrom b import *\ndef own(): pass\n",
        ),
        ("b.py", "from c import lost, found\nfrom c import *\n"),
        (
            "c.py",
            "from a import lost\nfrom a import *\ndef found(): pass\n",
        ),
        ("itself.py", "from itself import me\nfrom itself import *\n"),
        (
            "main.py",
            "from a import lost, found, other\nfrom c import own\nfrom itself import me
def missing():
    lost()
    other()
    me()
def present():
    found()
    own()
",
        ),
    ]);
    assert_eq!(
        dependencies(&project, "main.py"),
        ["present -> a.py:own", "present -> c.py:found"]
    );
}

#[test]
fn reexports_through_different_modules_share_one_definition() {
    let shared = "def helper(): pass\n";
    let project = resolve(&[
        ("shared.py", shared),
        ("left.py", "from shared import helper\n"),
        ("right.py", "from shared import *\n"),
        ("both.py", "from left import *\nfrom right import *\n"),
        (
            "main.py",
            "import left\nfrom right import helper as second\nfrom both import helper as third
def run():
    left.helper()
    second()
    third()
",
        ),
    ]);
    assert_eq!(
        dependencies(&project, "main.py"),
        ["run -> shared.py:helper"]
    );
    assert_eq!(project.dependencies[0].references.len(), 3);
}

#[test]
fn the_last_import_of_a_name_wins_unless_it_cannot_be_known() {
    let project = resolve(&[
        ("one.py", "def pick(): pass\ndef only(): pass\n"),
        ("two.py", "def pick(): pass\n"),
        (
            "explicit_last.py",
            "from two import *\nfrom one import pick\n",
        ),
        (
            "wildcard_last.py",
            "from one import pick\nfrom two import *\n",
        ),
        ("defined.py", "from one import pick\ndef pick(): pass\n"),
        (
            "outside.py",
            "from one import pick\nfrom numpy import pick\n",
        ),
        // `numpy` may define `only` as well, but it does not take over a name that is spelled out.
        (
            "unknown.py",
            "from one import pick\nfrom one import *\nfrom numpy import *\n",
        ),
        // An import inside a function binds nothing in its module.
        ("lazy.py", "def load():\n    from one import only\n"),
        (
            "main.py",
            "import explicit_last, wildcard_last, defined, outside, unknown, lazy
def a(): explicit_last.pick()
def b(): wildcard_last.pick()
def c(): defined.pick()
def d(): outside.pick()
def e(): unknown.pick()
def f(): unknown.only()
def g(): lazy.only()
",
        ),
    ]);
    assert_eq!(
        dependencies(&project, "main.py"),
        [
            "a -> one.py:pick",
            "b -> two.py:pick",
            "c -> defined.py:pick",
            "e -> one.py:pick",
        ]
    );
}

#[test]
fn imports_in_branches_have_to_agree() {
    let project = resolve(&[
        ("posix.py", "def join(): pass\ndef same(): pass\n"),
        ("windows.py", "def join(): pass\nfrom posix import same\n"),
        (
            "system.py",
            "import sys
if sys.platform == 'win32':
    import windows as path
    from windows import join, same
else:
    import posix as path
    from posix import join, same
try:
    from _speedups import fast
except ImportError:
    from posix import join as fast
try:
    from _speedups import *
except ImportError:
    from windows import *
",
        ),
        // The last import always runs, so the branches before it do not matter.
        (
            "settled.py",
            "try:\n    from windows import join\nexcept ImportError: pass\nfrom posix import join\n",
        ),
        (
            "main.py",
            "import system, settled
def module(): system.path.join()
def different(): system.join()
def same(): system.same()
def fallback(): system.fast()
def last(): settled.join()
",
        ),
    ]);
    assert_eq!(
        dependencies(&project, "main.py"),
        [
            "fallback -> posix.py:join",
            "last -> posix.py:join",
            "same -> posix.py:same",
        ]
    );
}

#[test]
fn a_fallback_is_not_certain_when_the_first_choice_is_ambiguous() {
    let project = resolve(&[
        ("posix.py", "def join(): pass\n"),
        ("windows.py", "def join(): pass\n"),
        ("slow.py", "def join(): pass\n"),
        (
            "system.py",
            "import sys\nif sys.platform == 'win32':\n    from windows import join\nelse:\n    from posix import join\n",
        ),
        // Two files answer to the name `twice`.
        ("twice.py", "def join(): pass\n"),
        ("twice/__init__.py", "def join(): pass\n"),
        (
            "named.py",
            "try:\n    from system import join\nexcept ImportError:\n    from slow import join\n",
        ),
        (
            "wildcard.py",
            "try:\n    from system import *\nexcept ImportError:\n    from slow import *\n",
        ),
        (
            "module.py",
            "try:\n    from twice import join\nexcept ImportError:\n    from slow import join\n",
        ),
        (
            "outside.py",
            "try:\n    from numpy import join\nexcept ImportError:\n    from slow import join\n",
        ),
        (
            "main.py",
            "import named, wildcard, module, outside
def a(): named.join()
def b(): wildcard.join()
def c(): module.join()
def d(): outside.join()
",
        ),
    ]);
    assert_eq!(dependencies(&project, "main.py"), ["d -> slow.py:join"]);
}

#[test]
fn results_do_not_depend_on_the_order_of_files() {
    let files = [
        ("pkg/__init__.py", "from .a import *\nfrom .b import *\n"),
        ("pkg/a.py", "from .c import *\ndef first(): pass\n"),
        ("pkg/b.py", "from .c import *\nfrom .a import first\n"),
        (
            "pkg/c.py",
            "from . import first\ndef second(): return first()\n",
        ),
        (
            "main.py",
            "from pkg import second, first\ndef run(): return first() or second()\n",
        ),
    ];
    let expected = resolve(&files);
    assert_eq!(
        dependencies(&expected, "main.py"),
        ["run -> pkg/a.py:first", "run -> pkg/c.py:second"]
    );
    for shift in 1..files.len() {
        let mut rotated = files;
        rotated.rotate_left(shift);
        assert_eq!(resolve(&rotated), expected);
        rotated.reverse();
        assert_eq!(resolve(&rotated), expected);
    }
}

#[test]
fn very_long_chains_stop_without_failing() {
    // Enough files to be resolved on worker threads, whose stack is smaller.
    let files = (0..2_000)
        .map(|index| {
            let next = index + 1;
            (
                format!("m{index}.py"),
                format!(
                    "from m{next} import *\nfrom m0 import target\ndef f{index}(): return target()\n"
                ),
            )
        })
        .chain([("m2000.py".to_owned(), "def target(): pass\n".to_owned())])
        .collect::<Vec<_>>();
    let files = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect::<Vec<_>>();
    resolve(&files);

    // A chain longer than real ones is followed to its end.
    let chain = (0..50)
        .map(|index| {
            (
                format!("m{index}.py"),
                format!("from m{} import *\n", index + 1),
            )
        })
        .chain([
            ("m50.py".to_owned(), "def target(): pass\n".to_owned()),
            (
                "main.py".to_owned(),
                "from m0 import target\ndef run(): target()\n".to_owned(),
            ),
        ])
        .collect::<Vec<_>>();
    let chain = chain
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        dependencies(&resolve(&chain), "main.py"),
        ["run -> m50.py:target"]
    );
}
