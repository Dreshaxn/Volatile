use std::path::PathBuf;

use analysis::{
    DiagnosticKind, FastApiOperation, ParserError, PythonParser, ReferenceParseError,
    ReferenceResolver, ReferenceUsage, SourceReference, SymbolKind, SymbolSelection,
    SymbolSelectionError, select_symbol,
};

fn analyze(path: &str, source: &str) -> analysis::FileAnalysis {
    PythonParser::new()
        .expect("Python grammar should load")
        .analyze(path, source)
        .expect("source should produce an analysis")
}

#[test]
fn extracts_nested_symbols_imports_references_and_routes() {
    let source = r#"
from fastapi import APIRouter as Router
from app.models import UserCreate
from app.services import UserService as Service

api = Router()

class Outer:
    class Inner:
        def finish(self):
            return None

        def run(self, service: Service) -> UserCreate:
            created = Service()
            return self.finish(service.create(created))

@api.get("/users")
@api.get("/accounts")
async def list_users(limit: int = 10):
    return []
"#;
    let analysis = analyze("app/routes.py", source);
    let names = analysis
        .symbols
        .iter()
        .map(|symbol| (&symbol.qualified_name, symbol.kind))
        .collect::<Vec<_>>();

    assert!(names.contains(&(&"Outer".to_owned(), SymbolKind::Class)));
    assert!(names.contains(&(&"Outer.Inner".to_owned(), SymbolKind::Class)));
    assert!(names.contains(&(&"Outer.Inner.finish".to_owned(), SymbolKind::Method)));
    assert!(names.contains(&(&"Outer.Inner.run".to_owned(), SymbolKind::Method)));
    assert!(names.contains(&(&"list_users".to_owned(), SymbolKind::Function)));

    let run = analysis
        .symbols
        .iter()
        .find(|symbol| symbol.qualified_name == "Outer.Inner.run")
        .expect("run method");
    assert_eq!(run.parameters, ["self", "service"]);
    assert_eq!(
        run.parent
            .as_ref()
            .map(|parent| parent.qualified_name.as_str()),
        Some("Outer.Inner")
    );
    assert!(run.references.iter().any(|reference| {
        reference.access_path == ["Service"] && reference.usage == ReferenceUsage::TypeAnnotation
    }));
    assert!(run.references.iter().any(|reference| {
        reference.access_path == ["self", "finish"] && reference.usage == ReferenceUsage::MethodCall
    }));
    assert!(run.references.iter().any(|reference| {
        reference.access_path == ["service", "create"]
            && reference.usage == ReferenceUsage::MethodCall
    }));

    let handler = analysis
        .symbols
        .iter()
        .find(|symbol| symbol.qualified_name == "list_users")
        .expect("route handler");
    assert!(handler.is_async);
    assert_eq!(handler.routes.len(), 2);
    assert_eq!(handler.routes[0].operation, FastApiOperation::Get);
    assert_eq!(handler.routes[0].path, "/users");
    assert_eq!(handler.routes[1].path, "/accounts");
    assert!(
        handler
            .routes
            .iter()
            .all(|route| route.handler == handler.id)
    );

    let service_import = analysis
        .imports
        .iter()
        .find(|binding| binding.local_name == "Service")
        .expect("aliased import");
    assert_eq!(service_import.module, "app.services");
    assert_eq!(service_import.imported_name.as_deref(), Some("UserService"));
}

#[test]
fn only_confirms_proven_fastapi_routes_with_literal_paths() {
    let source = r#"
import fastapi as fa

app = fa.FastAPI()
client = object()
dynamic_path = "/dynamic"

@app.post("/users")
def confirmed():
    pass

@client.get("/users")
def unrelated():
    pass

@app.get(dynamic_path)
def dynamic():
    pass

@app.websocket("/events")
def events():
    pass
"#;
    let analysis = analyze("app/main.py", source);
    let routes = analysis.routes().collect::<Vec<_>>();

    assert_eq!(routes.len(), 2);
    assert_eq!(routes[0].path, "/users");
    assert_eq!(routes[0].operation, FastApiOperation::Post);
    assert_eq!(routes[1].path, "/events");
    assert_eq!(routes[1].operation, FastApiOperation::WebSocket);
    assert!(
        analysis
            .symbols
            .iter()
            .find(|symbol| symbol.name == "unrelated")
            .expect("unrelated function")
            .routes
            .is_empty()
    );
    assert!(
        analysis
            .symbols
            .iter()
            .find(|symbol| symbol.name == "dynamic")
            .expect("dynamic function")
            .routes
            .is_empty()
    );
}

#[test]
fn resolves_only_confident_project_references_and_dependencies() {
    let models = analyze(
        "app/models.py",
        r#"
class UserCreate:
    pass
"#,
    );
    let services = analyze(
        "app/services.py",
        r#"
class UserService:
    def create(self, data):
        return data
"#,
    );
    let routes = analyze(
        "app/routes.py",
        r#"
from app.models import UserCreate
from app.services import UserService as Service

def create_user(data: UserCreate):
    service = Service()
    unknown = get_unknown()
    service = Service()
    return service.create(data), unknown.create(data)
"#,
    );

    let resolved = ReferenceResolver::default().resolve([models, services, routes]);
    let routes = resolved
        .files
        .get(&PathBuf::from("app/routes.py"))
        .expect("resolved routes");
    let create_user = routes
        .symbols
        .iter()
        .find(|symbol| symbol.name == "create_user")
        .expect("create_user");

    let user_create = create_user
        .references
        .iter()
        .find(|reference| reference.access_path == ["UserCreate"])
        .expect("annotation reference");
    assert_eq!(
        user_create
            .resolved_target
            .as_ref()
            .map(|target| target.qualified_name.as_str()),
        Some("UserCreate")
    );

    let constructor = create_user
        .references
        .iter()
        .find(|reference| {
            reference.access_path == ["Service"]
                && reference.usage == ReferenceUsage::ConstructorCall
        })
        .expect("resolved constructor");
    assert_eq!(
        constructor
            .resolved_target
            .as_ref()
            .map(|target| target.qualified_name.as_str()),
        Some("UserService")
    );

    let method = create_user
        .references
        .iter()
        .find(|reference| reference.access_path == ["service", "create"])
        .expect("method reference");
    assert_eq!(
        method
            .resolved_target
            .as_ref()
            .map(|target| target.qualified_name.as_str()),
        Some("UserService.create")
    );

    let unknown = create_user
        .references
        .iter()
        .find(|reference| reference.access_path == ["unknown", "create"])
        .expect("unknown method reference");
    assert_eq!(unknown.resolved_target, None);
    assert!(resolved.dependencies.iter().any(|dependency| {
        dependency.source.qualified_name == "create_user"
            && dependency.target.qualified_name == "UserService.create"
    }));
}

#[test]
fn resolves_self_methods_and_explicit_class_members() {
    let file = analyze(
        "app/services.py",
        r#"
class UserService:
    def create(self):
        return self.validate()

    def validate(self):
        return True

def run():
    return UserService.create
"#,
    );
    let resolved = ReferenceResolver::default().resolve([file]);
    let file = resolved
        .files
        .get(&PathBuf::from("app/services.py"))
        .expect("resolved file");

    let create = file
        .symbols
        .iter()
        .find(|symbol| symbol.qualified_name == "UserService.create")
        .expect("create method");
    let self_method = create
        .references
        .iter()
        .find(|reference| reference.access_path == ["self", "validate"])
        .expect("self method");
    assert_eq!(
        self_method
            .resolved_target
            .as_ref()
            .map(|target| target.qualified_name.as_str()),
        Some("UserService.validate")
    );

    let run = file
        .symbols
        .iter()
        .find(|symbol| symbol.name == "run")
        .expect("run");
    let explicit = run
        .references
        .iter()
        .find(|reference| reference.access_path == ["UserService", "create"])
        .expect("explicit member");
    assert_eq!(
        explicit
            .resolved_target
            .as_ref()
            .map(|target| target.qualified_name.as_str()),
        Some("UserService.create")
    );
}

#[test]
fn source_reference_selection_requires_unambiguous_bare_names() {
    let analysis = analyze(
        "app/services.py",
        r#"
class UserService:
    def create(self):
        pass

class OrderService:
    def create(self):
        pass
"#,
    );

    let qualified = SourceReference::parse("@app/services.py:UserService.create")
        .expect("valid qualified reference");
    let SymbolSelection::Symbol(symbol) =
        select_symbol(&qualified, &analysis).expect("qualified symbol should resolve")
    else {
        panic!("expected one symbol");
    };
    assert_eq!(symbol.qualified_name, "UserService.create");

    let bare = SourceReference::parse("@app/services.py:create").expect("valid bare reference");
    let error = select_symbol(&bare, &analysis).expect_err("bare create is ambiguous");
    assert!(matches!(
        error,
        SymbolSelectionError::Ambiguous { candidates, .. } if candidates.len() == 2
    ));
}

#[test]
fn recovers_partial_symbols_from_invalid_python() {
    let analysis = analyze(
        "app/broken.py",
        r#"
def valid():
    return 1

def broken(

def later():
    return 2
"#,
    );

    assert!(analysis.diagnostics.iter().any(|diagnostic| matches!(
        diagnostic.kind,
        DiagnosticKind::SyntaxError | DiagnosticKind::MissingSyntax
    )));
    assert!(analysis.symbols.iter().any(|symbol| symbol.name == "valid"));
}

#[test]
fn last_same_scope_definition_is_the_active_symbol() {
    let analysis = analyze(
        "app/redefined.py",
        r#"
class value:
    pass

def value():
    return 1
"#,
    );

    let active = analysis
        .symbols
        .iter()
        .filter(|symbol| symbol.qualified_name == "value")
        .collect::<Vec<_>>();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].kind, SymbolKind::Function);
    assert_eq!(analysis.shadowed_definitions.len(), 1);
    assert_eq!(analysis.shadowed_definitions[0].id.kind, SymbolKind::Class);
}

#[test]
fn resolves_relative_submodules_and_module_aliases() {
    let package = analyze("app/__init__.py", "");
    let models = analyze(
        "app/models.py",
        r#"
class User:
    pass
"#,
    );
    let services = analyze(
        "app/services.py",
        r#"
class UserService:
    def create(self, data):
        return data
"#,
    );
    let routes = analyze(
        "app/routes.py",
        r#"
from . import models
import app.services as svc

def create(data: models.User):
    service = svc.UserService()
    return service.create(data)
"#,
    );

    let resolved = ReferenceResolver::default().resolve([package, models, services, routes]);
    let create = resolved.files[&PathBuf::from("app/routes.py")]
        .symbols
        .iter()
        .find(|symbol| symbol.name == "create")
        .expect("create function");

    assert!(create.references.iter().any(|reference| {
        reference.access_path == ["models", "User"]
            && reference
                .resolved_target
                .as_ref()
                .is_some_and(|target| target.qualified_name == "User")
    }));
    assert!(create.references.iter().any(|reference| {
        reference.access_path == ["svc", "UserService"]
            && reference.usage == ReferenceUsage::ConstructorCall
            && reference
                .resolved_target
                .as_ref()
                .is_some_and(|target| target.qualified_name == "UserService")
    }));
    assert!(create.references.iter().any(|reference| {
        reference.access_path == ["service", "create"]
            && reference
                .resolved_target
                .as_ref()
                .is_some_and(|target| target.qualified_name == "UserService.create")
    }));
}

#[test]
fn does_not_infer_receiver_types_across_control_flow() {
    let services = analyze(
        "app/services.py",
        r#"
class UserService:
    def create(self):
        return None
"#,
    );
    let routes = analyze(
        "app/routes.py",
        r#"
from app.services import UserService

def create(flag):
    if flag:
        service = UserService()
    return service.create()
"#,
    );
    let resolved = ReferenceResolver::default().resolve([services, routes]);
    let create = resolved.files[&PathBuf::from("app/routes.py")]
        .symbols
        .iter()
        .find(|symbol| symbol.name == "create")
        .expect("create function");
    let method = create
        .references
        .iter()
        .find(|reference| reference.access_path == ["service", "create"])
        .expect("method reference");

    assert_eq!(method.resolved_target, None);
}

#[test]
fn recognizes_every_supported_fastapi_operation() {
    let source = r#"
from fastapi import APIRouter
router = APIRouter()

@router.get("/get")
@router.post("/post")
@router.put("/put")
@router.patch("/patch")
@router.delete("/delete")
@router.options("/options")
@router.head("/head")
@router.trace("/trace")
@router.api_route("/api-route")
@router.websocket("/websocket")
def handler():
    pass
"#;
    let analysis = analyze("app/routes.py", source);
    let operations = analysis
        .routes()
        .map(|route| route.operation)
        .collect::<Vec<_>>();

    assert_eq!(
        operations,
        [
            FastApiOperation::Get,
            FastApiOperation::Post,
            FastApiOperation::Put,
            FastApiOperation::Patch,
            FastApiOperation::Delete,
            FastApiOperation::Options,
            FastApiOperation::Head,
            FastApiOperation::Trace,
            FastApiOperation::ApiRoute,
            FastApiOperation::WebSocket,
        ]
    );
}

#[test]
fn source_ranges_are_byte_accurate_and_paths_are_safe() {
    let source = "def café():\n    return \"☕\"\n";
    let analysis = analyze("app/unicode.py", source);
    let symbol = analysis.symbols.first().expect("unicode function");

    assert_eq!(&source[symbol.byte_range.clone()], source.trim_end());
    assert_eq!(symbol.line_range, 0..2);

    let mut parser = PythonParser::new().expect("Python grammar should load");
    assert!(matches!(
        parser.analyze("../outside.py", "pass"),
        Err(ParserError::InvalidRelativePath(_))
    ));
    assert!(matches!(
        SourceReference::parse("@../outside.py:run"),
        Err(ReferenceParseError::InvalidPath(_))
    ));
}

#[test]
fn local_bindings_block_same_named_global_and_import_resolution() {
    let helpers = analyze(
        "app/helpers.py",
        r#"
def callback():
    return None

class Service:
    pass
"#,
    );
    let consumer = analyze(
        "app/consumer.py",
        r#"
from app.helpers import callback, Service

def parameter_shadow(callback):
    return callback()

def assignment_shadow():
    Service, other = make_values()
    return Service()

def loop_shadow(callbacks):
    for callback in callbacks:
        callback()
"#,
    );
    let resolved = ReferenceResolver::default().resolve([helpers, consumer]);
    let consumer = &resolved.files[&PathBuf::from("app/consumer.py")];

    for function_name in ["parameter_shadow", "assignment_shadow", "loop_shadow"] {
        let function = consumer
            .symbols
            .iter()
            .find(|symbol| symbol.name == function_name)
            .expect("shadowing fixture function");
        assert!(
            function.references.iter().all(|reference| {
                !matches!(
                    reference.access_path.as_slice(),
                    [name] if matches!(name.as_str(), "callback" | "Service")
                ) || reference.resolved_target.is_none()
            }),
            "{function_name} should not resolve a shadowed local name"
        );
    }
}

#[test]
fn symbol_identity_is_stable_when_source_locations_move() {
    let original = analyze(
        "app/service.py",
        r#"
class Service:
    def run(self):
        return None
"#,
    );
    let shifted = analyze(
        "app/service.py",
        r#"


# A new comment should move metadata, not identity.
class Service:
    def run(self):
        return None
"#,
    );

    let original_ids = original
        .symbols
        .iter()
        .map(|symbol| symbol.id.clone())
        .collect::<Vec<_>>();
    let shifted_ids = shifted
        .symbols
        .iter()
        .map(|symbol| symbol.id.clone())
        .collect::<Vec<_>>();
    assert_eq!(original_ids, shifted_ids);
    assert_ne!(
        original.symbols[0].line_range,
        shifted.symbols[0].line_range
    );
}

#[test]
fn tree_sitter_import_extraction_handles_lists_aliases_and_wildcards() {
    let analysis = analyze(
        "app/imports.py",
        r#"
from app.models import (
    User,
    Item as RenamedItem,
)
from app.legacy import *
import app.services, app.repositories as repositories
"#,
    );

    assert!(analysis.imports.iter().any(|binding| {
        binding.local_name == "User"
            && binding.module == "app.models"
            && binding.imported_name.as_deref() == Some("User")
    }));
    assert!(analysis.imports.iter().any(|binding| {
        binding.local_name == "RenamedItem" && binding.imported_name.as_deref() == Some("Item")
    }));
    assert!(
        analysis
            .imports
            .iter()
            .any(|binding| { binding.module == "app.legacy" && binding.is_wildcard })
    );
    assert!(analysis.imports.iter().any(|binding| {
        binding.local_name == "app"
            && binding.module == "app.services"
            && binding.imported_name.is_none()
    }));
    assert!(analysis.imports.iter().any(|binding| {
        binding.local_name == "repositories" && binding.module == "app.repositories"
    }));
}

#[test]
fn circular_imports_resolve_without_recursive_traversal() {
    let first = analyze(
        "app/first.py",
        r#"
from app.second import second

def first():
    return second()
"#,
    );
    let second = analyze(
        "app/second.py",
        r#"
from app.first import first

def second():
    return first()
"#,
    );
    let resolved = ReferenceResolver::default().resolve([first, second]);

    assert_eq!(resolved.dependencies.len(), 2);
    assert!(resolved.dependencies.iter().any(|dependency| {
        dependency.source.qualified_name == "first" && dependency.target.qualified_name == "second"
    }));
    assert!(resolved.dependencies.iter().any(|dependency| {
        dependency.source.qualified_name == "second" && dependency.target.qualified_name == "first"
    }));
}

#[test]
fn ambiguous_module_roots_are_reported_instead_of_guessed() {
    let first_shared = analyze(
        "src_one/pkg/shared.py",
        r#"
class Shared:
    pass
"#,
    );
    let second_shared = analyze(
        "src_two/pkg/shared.py",
        r#"
class Shared:
    pass
"#,
    );
    let consumer = analyze(
        "src_one/consumer.py",
        r#"
from pkg.shared import Shared

def build():
    return Shared()
"#,
    );
    let resolver = ReferenceResolver::new([PathBuf::from("src_one"), PathBuf::from("src_two")]);
    let resolved = resolver.resolve([first_shared, second_shared, consumer]);

    assert!(
        resolved
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.kind == DiagnosticKind::AmbiguousModule)
    );
    let build = resolved.files[&PathBuf::from("src_one/consumer.py")]
        .symbols
        .iter()
        .find(|symbol| symbol.name == "build")
        .expect("build function");
    assert!(
        build
            .references
            .iter()
            .find(|reference| reference.access_path == ["Shared"])
            .expect("Shared reference")
            .resolved_target
            .is_none()
    );
}
