use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use analysis::{
    ExternalBoundary, FeatureBoundary, FeatureEdgeKind, FeatureIsolator, FeatureLimits,
    FeatureRequest, FeatureRole, FeatureTruncation, OwnershipClassifier, PythonParser,
    ReferenceResolver, ResolvedProject, SymbolId, SymbolOwnership,
};

fn analyze_project(files: &[(&str, &str)]) -> ResolvedProject {
    let mut parser = PythonParser::new().expect("Python grammar should load");
    let analyses = files
        .iter()
        .map(|(path, source)| {
            parser
                .analyze(path, source)
                .unwrap_or_else(|error| panic!("{path} should parse: {error}"))
        })
        .collect::<Vec<_>>();
    ReferenceResolver::default().resolve(analyses)
}

fn fixture_project() -> ResolvedProject {
    analyze_project(&[
        (
            "app/routes/users.py",
            include_str!("fixtures/feature_isolation/app/routes/users.py"),
        ),
        (
            "app/routes/posts.py",
            include_str!("fixtures/feature_isolation/app/routes/posts.py"),
        ),
        (
            "app/services/users.py",
            include_str!("fixtures/feature_isolation/app/services/users.py"),
        ),
        (
            "app/services/email.py",
            include_str!("fixtures/feature_isolation/app/services/email.py"),
        ),
        (
            "app/services/posts.py",
            include_str!("fixtures/feature_isolation/app/services/posts.py"),
        ),
        (
            "app/repositories/users.py",
            include_str!("fixtures/feature_isolation/app/repositories/users.py"),
        ),
        (
            "app/models/user.py",
            include_str!("fixtures/feature_isolation/app/models/user.py"),
        ),
        (
            "app/models/post.py",
            include_str!("fixtures/feature_isolation/app/models/post.py"),
        ),
        (
            "tests/test_create_user.py",
            include_str!("fixtures/feature_isolation/tests/test_create_user.py"),
        ),
        (
            "tests/test_posts.py",
            include_str!("fixtures/feature_isolation/tests/test_posts.py"),
        ),
    ])
}

fn symbol_id(project: &ResolvedProject, path: &str, qualified_name: &str) -> SymbolId {
    project.files[Path::new(path)]
        .symbols
        .iter()
        .find(|symbol| symbol.qualified_name == qualified_name)
        .unwrap_or_else(|| panic!("{path}:{qualified_name} should exist"))
        .id
        .clone()
}

fn member_names<'context>(
    members: impl IntoIterator<Item = &'context analysis::FeatureMember>,
) -> BTreeSet<String> {
    members
        .into_iter()
        .map(|member| member.symbol_id.qualified_name.clone())
        .collect()
}

fn external_boundaries(boundaries: &[FeatureBoundary]) -> impl Iterator<Item = &ExternalBoundary> {
    boundaries.iter().filter_map(|boundary| match boundary {
        FeatureBoundary::External(boundary) => Some(boundary),
        FeatureBoundary::Resolved(_) => None,
    })
}

#[test]
fn isolates_a_symbol_slice_without_unrelated_feature_members() {
    let project = fixture_project();
    let seed = symbol_id(&project, "app/routes/users.py", "create_user");
    let context = FeatureIsolator::new(&project)
        .isolate(FeatureRequest::new([seed.clone()]))
        .expect("feature should isolate");

    assert_eq!(context.seeds.as_slice(), std::slice::from_ref(&seed));
    assert_eq!(
        member_names(&context.core),
        ["create_user".to_owned()].into()
    );

    let supporting = member_names(&context.supporting);
    for expected in [
        "User",
        "UserRepository",
        "UserRepository.save",
        "UserService",
        "UserService.create_user",
        "validate_email",
    ] {
        assert!(supporting.contains(expected), "missing {expected}");
    }
    for unrelated in [
        "Post",
        "PostService",
        "PostService.create_post",
        "UserService.delete_user",
        "create_post",
    ] {
        assert!(
            !supporting.contains(unrelated),
            "included unrelated {unrelated}"
        );
    }

    let service_method = context
        .supporting
        .iter()
        .find(|member| member.symbol_id.qualified_name == "UserService.create_user")
        .expect("service method provenance");
    assert_eq!(service_method.discovered_from.as_ref(), Some(&seed));
    assert_eq!(service_method.edge_kind, Some(FeatureEdgeKind::Calls));
    assert_eq!(service_method.depth, 1);
    assert!(
        service_method
            .evidence
            .iter()
            .any(|evidence| !evidence.reference_ranges.is_empty())
    );

    assert_eq!(
        member_names(&context.verification),
        ["test_create_user".to_owned()].into()
    );
    assert!(context.member(&seed).is_some());
    assert!(!context.is_truncated());
}

#[test]
fn records_framework_stdlib_and_third_party_boundaries_with_provenance() {
    let project = fixture_project();
    let seed = symbol_id(&project, "app/routes/users.py", "create_user");
    let context = FeatureIsolator::new(&project)
        .isolate(FeatureRequest::new([seed]))
        .expect("feature should isolate");
    let boundaries = external_boundaries(&context.boundaries).collect::<Vec<_>>();

    let fastapi = boundaries
        .iter()
        .find(|boundary| boundary.imported_from.as_deref() == Some("fastapi"))
        .expect("FastAPI route boundary");
    assert_eq!(fastapi.role, FeatureRole::Boundary);
    assert_eq!(fastapi.ownership, SymbolOwnership::ThirdParty);
    assert_eq!(fastapi.edge_kind, FeatureEdgeKind::RouteTo);
    assert_eq!(fastapi.discovered_from.qualified_name, "create_user");

    let logging = boundaries
        .iter()
        .find(|boundary| boundary.imported_from.as_deref() == Some("logging.getLogger"))
        .expect("stdlib logging boundary");
    assert_eq!(logging.ownership, SymbolOwnership::Stdlib);
    assert_eq!(logging.edge_kind, FeatureEdgeKind::Calls);
    assert_eq!(logging.discovered_from.qualified_name, "validate_email");

    let sqlalchemy = boundaries
        .iter()
        .find(|boundary| boundary.imported_from.as_deref() == Some("sqlalchemy.orm.Session"))
        .expect("SQLAlchemy boundary");
    assert_eq!(sqlalchemy.ownership, SymbolOwnership::ThirdParty);
    assert_eq!(sqlalchemy.edge_kind, FeatureEdgeKind::UsesType);
    assert_eq!(
        sqlalchemy.discovered_from.qualified_name,
        "UserRepository.save"
    );
}

#[test]
fn preserves_pins_and_seeds_while_honoring_exclusions_and_limits() {
    let project = fixture_project();
    let seed = symbol_id(&project, "app/routes/users.py", "create_user");
    let pinned = symbol_id(&project, "app/services/posts.py", "PostService.create_post");
    let excluded = symbol_id(&project, "app/services/email.py", "validate_email");
    let context = FeatureIsolator::new(&project)
        .isolate(
            FeatureRequest::new([seed.clone()])
                .with_pinned([pinned.clone()])
                .with_excluded([pinned.clone(), excluded.clone()])
                .with_limits(FeatureLimits {
                    max_symbols: 2,
                    max_depth: 8,
                }),
        )
        .expect("feature should isolate");

    assert_eq!(context.core[0].symbol_id, seed);
    let pinned_member = context.member(&pinned).expect("pin must be preserved");
    assert!(pinned_member.is_pinned);
    assert_eq!(pinned_member.role, FeatureRole::Supporting);
    assert!(context.member(&excluded).is_none());
    assert!(
        context
            .truncations
            .contains(&FeatureTruncation::MaxSymbols { limit: 2 })
    );
}

#[test]
fn traversal_is_cycle_safe_and_reports_depth_truncation() {
    let project = analyze_project(&[(
        "app/cycle.py",
        r#"
def first():
    return second()

def second():
    return third()

def third():
    return first()

def unrelated():
    return None
"#,
    )]);
    let seed = symbol_id(&project, "app/cycle.py", "first");
    let context = FeatureIsolator::new(&project)
        .isolate(FeatureRequest::new([seed]).with_limits(FeatureLimits {
            max_symbols: 20,
            max_depth: 1,
        }))
        .expect("feature should isolate");

    assert_eq!(
        member_names(&context.supporting),
        ["second".to_owned()].into()
    );
    assert!(
        context
            .truncations
            .contains(&FeatureTruncation::MaxDepth { limit: 1 })
    );
}

#[test]
fn resolved_non_application_symbols_become_boundaries_and_are_not_traversed() {
    let project = analyze_project(&[
        (
            "app/use_vendor.py",
            r#"
from vendor.client import Client

def run():
    client = Client()
    return client.send()
"#,
        ),
        (
            "vendor/client.py",
            r#"
class Client:
    def send(self):
        return self.internal()

    def internal(self):
        return None
"#,
        ),
    ]);
    let seed = symbol_id(&project, "app/use_vendor.py", "run");
    let ownership = OwnershipClassifier::default()
        .with_path_rule(PathBuf::from("vendor"), SymbolOwnership::ThirdParty);
    let context = FeatureIsolator::new(&project)
        .with_ownership_classifier(ownership)
        .isolate(FeatureRequest::new([seed]))
        .expect("feature should isolate");

    let resolved = context
        .boundaries
        .iter()
        .filter_map(|boundary| match boundary {
            FeatureBoundary::Resolved(member) => Some(member),
            FeatureBoundary::External(_) => None,
        })
        .collect::<Vec<_>>();
    assert!(
        resolved
            .iter()
            .any(|member| member.symbol_id.qualified_name == "Client")
    );
    assert!(
        resolved
            .iter()
            .any(|member| member.symbol_id.qualified_name == "Client.send")
    );
    assert!(
        resolved
            .iter()
            .all(|member| member.ownership == SymbolOwnership::ThirdParty)
    );
    assert!(
        resolved
            .iter()
            .all(|member| member.symbol_id.qualified_name != "Client.internal")
    );
}
