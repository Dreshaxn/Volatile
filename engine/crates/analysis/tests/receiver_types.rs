/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

//! Receiver types that real services rely on: annotated parameters, optional types and injected
//! instance attributes.

use analysis::{PythonParser, ReferenceResolver};

fn targets(source: &str, symbol: &str) -> Vec<String> {
    let mut parser = PythonParser::new().expect("grammar");
    let file = parser.analyze("app/service.py", source).expect("analysis");
    let project = ReferenceResolver::default().resolve([file]);
    project
        .dependencies
        .iter()
        .filter(|edge| edge.source.qualified_name == symbol)
        .map(|edge| edge.target.qualified_name.clone())
        .collect()
}

const REPOSITORY: &str = "
class Repository:
    def save(self, item): return item

class Other:
    def save(self, item): return item
";

#[test]
fn resolves_annotated_and_optional_receivers() {
    let source = format!(
        "{REPOSITORY}
def plain(repo: Repository): return repo.save(1)
def optional(repo: Optional[Repository]): return repo.save(1)
def union(repo: Repository | None): return repo.save(1)
def quoted(repo: 'Repository'): return repo.save(1)
def ambiguous(repo: Repository | Other): return repo.save(1)
"
    );
    for name in ["plain", "optional", "union", "quoted"] {
        assert!(
            targets(&source, name).contains(&"Repository.save".to_owned()),
            "{name}"
        );
    }
    assert!(
        !targets(&source, "ambiguous")
            .iter()
            .any(|target| target.ends_with(".save"))
    );
}

#[test]
fn resolves_instance_attributes_only_when_every_assignment_agrees() {
    let source = format!(
        "{REPOSITORY}
class Injected:
    def __init__(self, repo: Repository):
        self.repo = repo
    def run(self): return self.repo.save(1)

class Constructed:
    def __init__(self):
        self.repo = None
        self.repo = Repository()
    def run(self): return self.repo.save(1)

class Declared:
    repo: Repository
    def run(self): return self.repo.save(1)

class Conflicting:
    def __init__(self, repo: Repository):
        self.repo = repo
    def swap(self): self.repo = Other()
    def run(self): return self.repo.save(1)

class Unknown:
    def __init__(self, repo):
        self.repo = repo
    def run(self): return self.repo.save(1)
"
    );
    for class in ["Injected", "Constructed", "Declared"] {
        assert_eq!(
            targets(&source, &format!("{class}.run")),
            ["Repository.save"],
            "{class}"
        );
    }
    for class in ["Conflicting", "Unknown"] {
        assert!(
            targets(&source, &format!("{class}.run")).is_empty(),
            "{class}"
        );
    }
}

#[test]
fn resolves_methods_of_fresh_instances() {
    let source = format!(
        "{REPOSITORY}
def make(): return Repository()
def fresh(): return Repository().save(Other())
def made(): return make().save(1)
"
    );
    assert_eq!(
        targets(&source, "fresh"),
        ["Other", "Repository", "Repository.save"]
    );
    // The return value of a function is not known without running or inferring it.
    assert_eq!(targets(&source, "made"), ["make"]);
}

#[test]
fn an_imported_class_is_not_mistaken_for_its_module() {
    let mut parser = PythonParser::new().expect("grammar");
    let library = parser
        .analyze(
            "library.py",
            "class Store:\n    def load(self): pass\n\ndef load(): pass\n",
        )
        .expect("analysis");
    let user = parser
        .analyze(
            "user.py",
            "from library import Store\n\ndef run():\n    Store.load(None)\n    Store().load()\n",
        )
        .expect("analysis");
    let project = ReferenceResolver::default().resolve([library, user]);
    let targets = project
        .dependencies
        .iter()
        .map(|edge| edge.target.qualified_name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(targets, ["Store", "Store.load"]);
}
