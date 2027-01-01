/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

//! An incrementally updated project must equal one resolved from scratch, and an edit must not
//! resolve files that cannot be affected by it.

use std::collections::BTreeMap;
use std::path::PathBuf;

use analysis::{FileAnalysis, IncrementalProject, PythonParser, ReferenceResolver, UpdateSummary};

fn analyze(path: &str, source: &str) -> FileAnalysis {
    PythonParser::new()
        .expect("grammar")
        .analyze(path, source)
        .expect("analysis")
}

struct Harness {
    sources: BTreeMap<String, String>,
    project: IncrementalProject,
}

impl Harness {
    fn new(files: &[(&str, &str)]) -> Self {
        let mut harness = Self {
            sources: BTreeMap::new(),
            project: IncrementalProject::new([PathBuf::new()]),
        };
        harness.write(files);
        harness
    }

    fn write(&mut self, files: &[(&str, &str)]) -> UpdateSummary {
        for (path, source) in files {
            self.sources
                .insert((*path).to_owned(), (*source).to_owned());
        }
        let summary = self
            .project
            .update(files.iter().map(|(path, source)| analyze(path, source)), []);
        self.assert_matches_full_resolution();
        summary
    }

    fn remove(&mut self, path: &str) -> UpdateSummary {
        self.sources.remove(path);
        let summary = self.project.update([], [PathBuf::from(path)]);
        self.assert_matches_full_resolution();
        summary
    }

    fn assert_matches_full_resolution(&self) {
        let full = ReferenceResolver::default().resolve(
            self.sources
                .iter()
                .map(|(path, source)| analyze(path, source)),
        );
        assert_eq!(*self.project.project(), full);
    }
}

#[test]
fn edits_resolve_only_what_they_can_affect() {
    let mut harness = Harness::new(&[
        ("app/models.py", "class User: pass\n"),
        (
            "app/store.py",
            "from app.models import User\ndef save(): return User()\n",
        ),
        (
            "app/service.py",
            "from app import store\ndef create(): return store.save()\n",
        ),
        ("app/unrelated.py", "def noop(): pass\n"),
    ]);

    // A body edit keeps the module's symbols, so no importer is resolved again.
    let body = harness.write(&[("app/models.py", "class User:\n    name = 1\n")]);
    assert_eq!(body.resolved_files, 1);

    // Renaming the class reaches its importer, but not the importer's importer.
    let rename = harness.write(&[("app/models.py", "class Account: pass\n")]);
    assert_eq!(rename.resolved_files, 2);

    let restore = harness.write(&[("app/models.py", "class User: pass\n")]);
    assert_eq!(restore.resolved_files, 2);
}

/// `main` gets its names from `pkg`, which gets them from `middle`, which gets them from `core`.
const REEXPORTS: &[(&str, &str)] = &[
    (
        "pkg/__init__.py",
        "from .middle import save, load\nfrom .extra import *\n",
    ),
    ("pkg/middle.py", "from .core import *\n"),
    ("pkg/core.py", "def save(): pass\ndef load(): pass\n"),
    ("pkg/extra.py", ""),
    (
        "main.py",
        "from pkg import save\ndef run(): return save()\n",
    ),
    ("other.py", "import pkg\ndef run(): return pkg.load()\n"),
    ("unrelated.py", "def noop(): pass\n"),
];

#[test]
fn changes_reach_everyone_who_got_a_name_through_other_modules() {
    let mut harness = Harness::new(REEXPORTS);
    let targets = |harness: &Harness| {
        harness
            .project
            .project()
            .dependencies
            .iter()
            .map(|edge| {
                format!(
                    "{} -> {}:{}",
                    edge.source.relative_path.display(),
                    edge.target.relative_path.display(),
                    edge.target.qualified_name
                )
            })
            .collect::<Vec<_>>()
    };
    let complete = [
        "main.py -> pkg/core.py:save",
        "other.py -> pkg/core.py:load",
    ];
    assert_eq!(targets(&harness), complete);

    // A body edit still reaches nobody, however many modules pass the name on.
    let body = harness.write(&[("pkg/core.py", "def save(): return 1\ndef load(): pass\n")]);
    assert_eq!(body.resolved_files, 1);

    // The definition disappears: `core`, its importer, and both files at the end of the chain.
    // `pkg/__init__.py` has no references of its own, so nothing in it can change.
    let removed = harness.write(&[("pkg/core.py", "def load(): pass\n")]);
    assert_eq!(removed.resolved_files, 4);
    assert_eq!(targets(&harness), complete[1..]);

    // Another module starts to define it, which is found through the wildcard import.
    harness.write(&[("pkg/middle.py", "from .core import *\ndef save(): pass\n")]);
    assert_eq!(
        targets(&harness),
        ["main.py -> pkg/middle.py:save", complete[1]]
    );
    harness.write(&[REEXPORTS[1], REEXPORTS[2]]);
    assert_eq!(targets(&harness), complete);

    // Only an import changes, and no definition.
    let import = harness.write(&[("pkg/middle.py", "from .core import save\n")]);
    assert_eq!(targets(&harness), complete[..1]);
    assert_eq!(import.resolved_files, 4);
    harness.write(&[("pkg/middle.py", "import os\nfrom .core import *\n")]);
    assert_eq!(targets(&harness), complete);

    // The module in the middle goes away and comes back.
    harness.remove("pkg/middle.py");
    assert!(targets(&harness).is_empty());
    harness.write(&[REEXPORTS[1]]);
    assert_eq!(targets(&harness), complete);

    // A later wildcard import starts to define the name and takes it over.
    harness.write(&[(
        "pkg/__init__.py",
        "from .middle import *\nfrom .extra import *\n",
    )]);
    harness.write(&[("pkg/extra.py", "def save(): pass\n")]);
    assert_eq!(
        targets(&harness),
        ["main.py -> pkg/extra.py:save", complete[1]]
    );
}

#[test]
fn circular_reexports_stay_correct_while_they_change() {
    let mut harness = Harness::new(&[
        ("a.py", "from b import *\n"),
        ("b.py", "from a import *\n"),
        ("main.py", "from a import find\ndef run(): return find()\n"),
    ]);
    let count = |harness: &Harness| harness.project.project().dependencies.len();
    assert_eq!(count(&harness), 0);
    harness.write(&[("b.py", "from a import *\ndef find(): pass\n")]);
    assert_eq!(count(&harness), 1);
    harness.write(&[
        ("a.py", "from b import *\ndef find(): pass\n"),
        ("b.py", "from a import *\n"),
    ]);
    assert_eq!(count(&harness), 1);
    harness.remove("a.py");
    assert_eq!(count(&harness), 0);
}

#[test]
fn files_can_appear_and_disappear() {
    let mut harness = Harness::new(&[(
        "app/service.py",
        "from .store import save\nfrom app.late import helper\ndef create():\n    helper()\n    return save()\n",
    )]);
    assert!(harness.project.project().dependencies.is_empty());

    harness.write(&[("app/store.py", "def save(): pass\n")]);
    harness.write(&[("app/late.py", "def helper(): pass\n")]);
    assert_eq!(harness.project.project().dependencies.len(), 2);

    let removal = harness.remove("app/store.py");
    assert_eq!(removal.resolved_files, 1);
    assert_eq!(harness.project.project().dependencies.len(), 1);
    harness.remove("app/service.py");
    assert!(harness.project.project().dependencies.is_empty());
}

#[test]
fn constructor_calls_are_reclassified_when_a_class_becomes_a_function() {
    let mut harness = Harness::new(&[
        ("app/make.py", "class build: pass\n"),
        (
            "app/use.py",
            "from app.make import build\ndef run(): return build()\n",
        ),
    ]);
    harness.write(&[("app/make.py", "def build(): pass\n")]);
    harness.write(&[("app/make.py", "class build: pass\n")]);
}

#[test]
fn large_projects_resolve_in_parallel_with_the_same_result() {
    let files = (0..200)
        .map(|index| {
            (
                format!("pkg/m{index}.py"),
                format!(
                    "from pkg.m{} import f{}\ndef f{index}(): return f{}()\n",
                    (index + 1) % 200,
                    (index + 1) % 200,
                    (index + 1) % 200
                ),
            )
        })
        .collect::<Vec<_>>();
    let borrowed = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect::<Vec<_>>();
    let harness = Harness::new(&borrowed);
    assert_eq!(harness.project.project().dependencies.len(), 200);
}
