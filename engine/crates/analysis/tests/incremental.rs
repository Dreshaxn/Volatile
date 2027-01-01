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
