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

#[test]
fn resolves_receivers_by_their_position_and_not_by_their_name() {
    let source = format!(
        "{REPOSITORY}
class Wide:
    def extra(self): pass

class Service:
    shared: Repository
    def run(self): return self.step()
    def renamed(this): return this.step()
    def typed(self: 'Service', *args): return self.step()
    @classmethod
    def make(cls): return cls.build()
    @classmethod
    def store(cls): return cls.shared.save(1)
    @classmethod
    def build(klass, /): return klass.make()
    def widened(self: Wide): return self.extra()
    @staticmethod
    def static(self, cls):
        self.step()
        cls.step()
    def packed(*args): return args.step()
    def second(self, cls): return cls.step()
    def step(self): pass

def outside(self, cls):
    self.step()
    cls.step()
def annotated(self: Service): return self.step()
"
    );
    for (symbol, expected) in [
        ("Service.run", vec!["Service.step"]),
        ("Service.renamed", vec!["Service.step"]),
        ("Service.typed", vec!["Service.step"]),
        ("Service.make", vec!["Service.build"]),
        ("Service.store", vec!["Repository.save"]),
        ("Service.build", vec!["Service.make"]),
        ("Service.widened", vec!["Wide", "Wide.extra"]),
        ("Service.static", vec![]),
        ("Service.packed", vec![]),
        ("Service.second", vec![]),
        ("outside", vec![]),
        ("annotated", vec!["Service", "Service.step"]),
    ] {
        assert_eq!(targets(&source, symbol), expected, "{symbol}");
    }
}

#[test]
fn static_methods_have_no_receiver() {
    // Python passes no object to these, so `self` and `cls` are ordinary parameters.
    for decorators in [
        "@staticmethod",
        "@staticmethod  # comment",
        "@log\n    @staticmethod",
        "@staticmethod\n    @log",
        "@builtins.staticmethod",
        "@abstractstaticmethod",
        "@abc.abstractstaticmethod",
    ] {
        for first in ["self", "cls", "this"] {
            let source = format!(
                "
def log(function): return function

class Service:
    def step(self): pass
    {decorators}
    def run({first}, other):
        {first}.step()
        {first}.part = Service()
    def read(self): self.part.step()
"
            );
            let found = targets(&source, "Service.run");
            assert!(
                !found.contains(&"Service.step".to_owned()),
                "{decorators} {first}"
            );
            assert!(
                targets(&source, "Service.read").is_empty(),
                "{decorators} {first}"
            );
        }
    }
    // Other decorators change nothing.
    let source = "
def log(function): return function

class Service:
    def step(self): pass
    @log
    def run(self): self.step()
    @log
    @classmethod
    def make(cls): cls.step()
";
    assert!(targets(source, "Service.run").contains(&"Service.step".to_owned()));
    assert!(targets(source, "Service.make").contains(&"Service.step".to_owned()));
}

#[test]
fn knows_the_instance_that_a_constructor_creates() {
    let source = "
class Date:
    def __new__(cls, state=None):
        if state:
            self = object.__new__(cls)
            self.restore(state)
            return self
        created = super().__new__(cls)
        created.reset()
        return created
    @classmethod
    def other(cls, kind):
        self = kind.__new__(kind)
        self.reset()
    def restore(self, state): pass
    def reset(self): pass
";
    assert_eq!(
        targets(source, "Date.__new__"),
        ["Date.reset", "Date.restore"]
    );
    assert!(targets(source, "Date.other").is_empty());
}

#[test]
fn learns_attribute_types_only_from_receivers() {
    let source = format!(
        "{REPOSITORY}
class Registry:
    @classmethod
    def connect(cls): cls.repo = Repository()
    def run(self): return self.repo.save(1)

class Unrelated:
    @staticmethod
    def connect(other): other.repo = Repository()
    def run(self): return self.repo.save(1)
"
    );
    assert_eq!(targets(&source, "Registry.run"), ["Repository.save"]);
    assert!(targets(&source, "Unrelated.run").is_empty());
}
