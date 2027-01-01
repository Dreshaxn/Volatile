use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};

use crate::model::{
    DependencyEdge, FileAnalysis, ImportBinding, ReferenceUsage, ResolvedProject, Symbol, SymbolId,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FeatureRole {
    Core,
    Supporting,
    Boundary,
    Verification,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SymbolOwnership {
    Application,
    Test,
    ThirdParty,
    Stdlib,
    Generated,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FeatureEdgeKind {
    Calls,
    Instantiates,
    Reads,
    Writes,
    UsesType,
    Imports,
    Decorates,
    Tests,
    RouteTo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum InclusionReason {
    Seed,
    Pinned,
    Dependency,
    DependencyBoundary,
    ExternalInteraction,
    Verification,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureEvidence {
    pub discovered_from: Option<SymbolId>,
    pub edge_kind: Option<FeatureEdgeKind>,
    pub depth: usize,
    pub reason: InclusionReason,
    pub reference_ranges: Vec<Range<usize>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureMember {
    pub symbol_id: SymbolId,
    pub role: FeatureRole,
    pub ownership: SymbolOwnership,
    pub discovered_from: Option<SymbolId>,
    pub edge_kind: Option<FeatureEdgeKind>,
    pub depth: usize,
    pub is_pinned: bool,
    pub reason: InclusionReason,
    pub evidence: Vec<FeatureEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalBoundary {
    pub role: FeatureRole,
    pub ownership: SymbolOwnership,
    pub discovered_from: SymbolId,
    pub access_path: Vec<String>,
    pub imported_from: Option<String>,
    pub edge_kind: FeatureEdgeKind,
    pub depth: usize,
    pub reason: InclusionReason,
    pub reference_ranges: Vec<Range<usize>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeatureBoundary {
    Resolved(FeatureMember),
    External(ExternalBoundary),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeatureLimits {
    pub max_symbols: usize,
    pub max_depth: usize,
}

impl Default for FeatureLimits {
    fn default() -> Self {
        Self {
            max_symbols: 200,
            max_depth: 8,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum FeatureTruncation {
    MaxSymbols { limit: usize },
    MaxDepth { limit: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureContext {
    pub seeds: Vec<SymbolId>,
    pub core: Vec<FeatureMember>,
    pub supporting: Vec<FeatureMember>,
    pub boundaries: Vec<FeatureBoundary>,
    pub verification: Vec<FeatureMember>,
    pub truncations: Vec<FeatureTruncation>,
}

impl FeatureContext {
    pub fn member(&self, symbol_id: &SymbolId) -> Option<&FeatureMember> {
        self.core
            .iter()
            .chain(&self.supporting)
            .chain(&self.verification)
            .find(|member| member.symbol_id == *symbol_id)
            .or_else(|| {
                self.boundaries.iter().find_map(|boundary| match boundary {
                    FeatureBoundary::Resolved(member) if member.symbol_id == *symbol_id => {
                        Some(member)
                    }
                    _ => None,
                })
            })
    }

    pub fn is_truncated(&self) -> bool {
        !self.truncations.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct FeatureRequest {
    pub seeds: Vec<SymbolId>,
    pub pinned: Vec<SymbolId>,
    pub excluded: HashSet<SymbolId>,
    pub limits: FeatureLimits,
}

impl FeatureRequest {
    pub fn new(seeds: impl IntoIterator<Item = SymbolId>) -> Self {
        Self {
            seeds: seeds.into_iter().collect(),
            pinned: Vec::new(),
            excluded: HashSet::new(),
            limits: FeatureLimits::default(),
        }
    }

    pub fn with_pinned(mut self, pinned: impl IntoIterator<Item = SymbolId>) -> Self {
        self.pinned = pinned.into_iter().collect();
        self
    }

    pub fn with_excluded(mut self, excluded: impl IntoIterator<Item = SymbolId>) -> Self {
        self.excluded = excluded.into_iter().collect();
        self
    }

    pub fn with_limits(mut self, limits: FeatureLimits) -> Self {
        self.limits = limits;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeatureIsolationError {
    NoSeeds,
    UnknownSeed(SymbolId),
    UnknownPinnedSymbol(SymbolId),
}

impl fmt::Display for FeatureIsolationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSeeds => formatter.write_str("feature isolation requires at least one seed"),
            Self::UnknownSeed(symbol) => write!(
                formatter,
                "feature seed '{}' was not found in {}",
                symbol.qualified_name,
                symbol.relative_path.display()
            ),
            Self::UnknownPinnedSymbol(symbol) => write!(
                formatter,
                "pinned symbol '{}' was not found in {}",
                symbol.qualified_name,
                symbol.relative_path.display()
            ),
        }
    }
}

impl Error for FeatureIsolationError {}

#[derive(Debug, Clone)]
struct PathOwnershipRule {
    prefix: PathBuf,
    ownership: SymbolOwnership,
}

#[derive(Debug, Clone)]
struct ModuleOwnershipRule {
    prefix: String,
    ownership: SymbolOwnership,
}

#[derive(Debug, Clone)]
pub struct OwnershipClassifier {
    path_rules: Vec<PathOwnershipRule>,
    module_rules: Vec<ModuleOwnershipRule>,
    default_ownership: SymbolOwnership,
}

impl OwnershipClassifier {
    pub fn new(default_ownership: SymbolOwnership) -> Self {
        Self {
            path_rules: Vec::new(),
            module_rules: Vec::new(),
            default_ownership,
        }
    }

    pub fn with_path_rule(
        mut self,
        prefix: impl Into<PathBuf>,
        ownership: SymbolOwnership,
    ) -> Self {
        self.path_rules.push(PathOwnershipRule {
            prefix: prefix.into(),
            ownership,
        });
        self
    }

    pub fn with_module_rule(
        mut self,
        prefix: impl Into<String>,
        ownership: SymbolOwnership,
    ) -> Self {
        self.module_rules.push(ModuleOwnershipRule {
            prefix: prefix.into(),
            ownership,
        });
        self
    }

    pub fn classify_path(&self, path: &Path) -> SymbolOwnership {
        if let Some(rule) = self
            .path_rules
            .iter()
            .filter(|rule| path.starts_with(&rule.prefix))
            .max_by_key(|rule| rule.prefix.components().count())
        {
            return rule.ownership;
        }

        if path.components().any(|component| {
            matches!(
                component.as_os_str().to_str(),
                Some("site-packages" | "dist-packages")
            )
        }) {
            return SymbolOwnership::ThirdParty;
        }

        if path.components().any(|component| {
            matches!(
                component.as_os_str().to_str(),
                Some(
                    ".git"
                        | ".venv"
                        | "venv"
                        | "__pycache__"
                        | "build"
                        | "dist"
                        | "generated"
                        | "target"
                )
            )
        }) {
            return SymbolOwnership::Generated;
        }

        let file_name = path.file_name().and_then(|name| name.to_str());
        if path
            .components()
            .any(|component| matches!(component.as_os_str().to_str(), Some("test" | "tests")))
            || file_name.is_some_and(|name| name.starts_with("test_") || name.ends_with("_test.py"))
        {
            return SymbolOwnership::Test;
        }

        self.default_ownership
    }

    pub fn classify_module(&self, module: &str) -> SymbolOwnership {
        if let Some(rule) = self
            .module_rules
            .iter()
            .filter(|rule| module_matches_prefix(module, &rule.prefix))
            .max_by_key(|rule| rule.prefix.split('.').count())
        {
            return rule.ownership;
        }

        let root = module.split('.').next().unwrap_or(module);
        if is_known_stdlib_module(root) {
            SymbolOwnership::Stdlib
        } else {
            SymbolOwnership::ThirdParty
        }
    }
}

impl Default for OwnershipClassifier {
    fn default() -> Self {
        Self::new(SymbolOwnership::Application)
    }
}

pub struct FeatureIsolator<'project> {
    project: &'project ResolvedProject,
    ownership: OwnershipClassifier,
}

impl<'project> FeatureIsolator<'project> {
    pub fn new(project: &'project ResolvedProject) -> Self {
        Self {
            project,
            ownership: OwnershipClassifier::default(),
        }
    }

    pub fn with_ownership_classifier(mut self, ownership: OwnershipClassifier) -> Self {
        self.ownership = ownership;
        self
    }

    pub fn isolate(
        &self,
        request: FeatureRequest,
    ) -> Result<FeatureContext, FeatureIsolationError> {
        if request.seeds.is_empty() {
            return Err(FeatureIsolationError::NoSeeds);
        }

        let symbols = self
            .project
            .files
            .values()
            .flat_map(|file| &file.symbols)
            .map(|symbol| (symbol.id.clone(), symbol))
            .collect::<HashMap<_, _>>();

        for seed in &request.seeds {
            if !symbols.contains_key(seed) {
                return Err(FeatureIsolationError::UnknownSeed(seed.clone()));
            }
        }
        for pinned in &request.pinned {
            if !symbols.contains_key(pinned) {
                return Err(FeatureIsolationError::UnknownPinnedSymbol(pinned.clone()));
            }
        }

        let mut adjacency = BTreeMap::<SymbolId, Vec<&DependencyEdge>>::new();
        for edge in &self.project.dependencies {
            adjacency.entry(edge.source.clone()).or_default().push(edge);
        }
        for edges in adjacency.values_mut() {
            edges.sort_by(|left, right| left.target.cmp(&right.target));
        }

        let mut seeds = Vec::new();
        let mut protected = HashSet::new();
        let mut members = BTreeMap::<SymbolId, FeatureMember>::new();
        let mut queue = VecDeque::<SymbolId>::new();
        let mut queued = HashSet::<SymbolId>::new();
        let mut expanded = HashSet::<SymbolId>::new();
        let mut truncations = BTreeSet::<FeatureTruncation>::new();

        for seed in deduplicate_ids(request.seeds.clone()) {
            protected.insert(seed.clone());
            seeds.push(seed.clone());
            let ownership = self.ownership.classify_path(&seed.relative_path);
            members.insert(
                seed.clone(),
                initial_member(
                    seed.clone(),
                    FeatureRole::Core,
                    ownership,
                    false,
                    InclusionReason::Seed,
                ),
            );
            queued.insert(seed.clone());
            queue.push_back(seed);
        }

        for pinned in deduplicate_ids(request.pinned.clone()) {
            protected.insert(pinned.clone());
            if let Some(member) = members.get_mut(&pinned) {
                member.is_pinned = true;
                push_evidence(
                    member,
                    FeatureEvidence {
                        discovered_from: None,
                        edge_kind: None,
                        depth: 0,
                        reason: InclusionReason::Pinned,
                        reference_ranges: Vec::new(),
                    },
                );
                continue;
            }

            let ownership = self.ownership.classify_path(&pinned.relative_path);
            let role = role_for_pinned(ownership);
            members.insert(
                pinned.clone(),
                initial_member(
                    pinned.clone(),
                    role,
                    ownership,
                    true,
                    InclusionReason::Pinned,
                ),
            );
            if ownership == SymbolOwnership::Application {
                queued.insert(pinned.clone());
                queue.push_back(pinned);
            }
        }

        if members.len() > request.limits.max_symbols {
            truncations.insert(FeatureTruncation::MaxSymbols {
                limit: request.limits.max_symbols,
            });
        }

        let mut external_boundaries = Vec::<ExternalBoundary>::new();
        let mut external_index = HashMap::<ExternalBoundaryKey, usize>::new();

        while let Some(source_id) = queue.pop_front() {
            if !expanded.insert(source_id.clone()) {
                continue;
            }
            let source_depth = members
                .get(&source_id)
                .map(|member| member.depth)
                .unwrap_or_default();

            if source_depth >= request.limits.max_depth {
                if adjacency
                    .get(&source_id)
                    .is_some_and(|edges| !edges.is_empty())
                    || symbols.get(&source_id).is_some_and(|symbol| {
                        self.project
                            .files
                            .get(&source_id.relative_path)
                            .is_some_and(|file| {
                                !external_boundary_candidates(
                                    symbol,
                                    file,
                                    source_depth.saturating_add(1),
                                    &self.ownership,
                                )
                                .is_empty()
                            })
                    })
                {
                    truncations.insert(FeatureTruncation::MaxDepth {
                        limit: request.limits.max_depth,
                    });
                }
                continue;
            }

            for edge in adjacency.get(&source_id).into_iter().flatten() {
                let Some(edge_kind) = classify_edge(edge) else {
                    continue;
                };
                let target_ownership = self.ownership.classify_path(&edge.target.relative_path);
                let is_protected = protected.contains(&edge.target);
                if request.excluded.contains(&edge.target) && !is_protected {
                    continue;
                }

                let decision = classify_dependency(edge_kind, target_ownership);
                if decision == DependencyDecision::Ignore {
                    continue;
                }
                let target_depth = source_depth.saturating_add(1);
                if target_depth > request.limits.max_depth {
                    truncations.insert(FeatureTruncation::MaxDepth {
                        limit: request.limits.max_depth,
                    });
                    continue;
                }

                let evidence = FeatureEvidence {
                    discovered_from: Some(source_id.clone()),
                    edge_kind: Some(edge_kind),
                    depth: target_depth,
                    reason: decision.reason(),
                    reference_ranges: edge
                        .references
                        .iter()
                        .map(|reference| reference.byte_range.clone())
                        .collect(),
                };

                if let Some(member) = members.get_mut(&edge.target) {
                    push_evidence(member, evidence);
                    if decision.should_traverse()
                        && member.ownership == SymbolOwnership::Application
                        && !expanded.contains(&edge.target)
                        && queued.insert(edge.target.clone())
                    {
                        queue.push_back(edge.target.clone());
                    }
                    continue;
                }

                if members.len() + external_boundaries.len() >= request.limits.max_symbols {
                    truncations.insert(FeatureTruncation::MaxSymbols {
                        limit: request.limits.max_symbols,
                    });
                    continue;
                }

                let member = FeatureMember {
                    symbol_id: edge.target.clone(),
                    role: decision.role(),
                    ownership: target_ownership,
                    discovered_from: Some(source_id.clone()),
                    edge_kind: Some(edge_kind),
                    depth: target_depth,
                    is_pinned: false,
                    reason: decision.reason(),
                    evidence: vec![evidence],
                };
                members.insert(edge.target.clone(), member);

                if decision.should_traverse()
                    && target_ownership == SymbolOwnership::Application
                    && queued.insert(edge.target.clone())
                {
                    queue.push_back(edge.target.clone());
                }
            }

            let Some(symbol) = symbols.get(&source_id) else {
                continue;
            };
            let Some(file) = self.project.files.get(&source_id.relative_path) else {
                continue;
            };
            for candidate in external_boundary_candidates(
                symbol,
                file,
                source_depth.saturating_add(1),
                &self.ownership,
            ) {
                let key = ExternalBoundaryKey::from(&candidate);
                if let Some(index) = external_index.get(&key).copied() {
                    for range in candidate.reference_ranges {
                        if !external_boundaries[index].reference_ranges.contains(&range) {
                            external_boundaries[index].reference_ranges.push(range);
                        }
                    }
                    continue;
                }
                if members.len() + external_boundaries.len() >= request.limits.max_symbols {
                    truncations.insert(FeatureTruncation::MaxSymbols {
                        limit: request.limits.max_symbols,
                    });
                    continue;
                }
                external_index.insert(key, external_boundaries.len());
                external_boundaries.push(candidate);
            }
        }

        discover_verification(
            self.project,
            &self.ownership,
            &request,
            &protected,
            &mut members,
            external_boundaries.len(),
            &mut truncations,
        );

        let mut core = Vec::new();
        let mut supporting = Vec::new();
        let mut boundaries = Vec::new();
        let mut verification = Vec::new();
        for member in members.into_values() {
            match member.role {
                FeatureRole::Core => core.push(member),
                FeatureRole::Supporting => supporting.push(member),
                FeatureRole::Boundary => boundaries.push(FeatureBoundary::Resolved(member)),
                FeatureRole::Verification => verification.push(member),
            }
        }
        boundaries.extend(
            external_boundaries
                .into_iter()
                .map(FeatureBoundary::External),
        );

        Ok(FeatureContext {
            seeds,
            core,
            supporting,
            boundaries,
            verification,
            truncations: truncations.into_iter().collect(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DependencyDecision {
    Traverse,
    Include,
    Boundary,
    Verification,
    Ignore,
}

impl DependencyDecision {
    fn role(self) -> FeatureRole {
        match self {
            Self::Traverse | Self::Include => FeatureRole::Supporting,
            Self::Boundary => FeatureRole::Boundary,
            Self::Verification => FeatureRole::Verification,
            Self::Ignore => unreachable!("ignored dependencies are not included"),
        }
    }

    fn reason(self) -> InclusionReason {
        match self {
            Self::Traverse | Self::Include => InclusionReason::Dependency,
            Self::Boundary => InclusionReason::DependencyBoundary,
            Self::Verification => InclusionReason::Verification,
            Self::Ignore => unreachable!("ignored dependencies have no inclusion reason"),
        }
    }

    fn should_traverse(self) -> bool {
        self == Self::Traverse
    }
}

fn classify_dependency(
    edge_kind: FeatureEdgeKind,
    ownership: SymbolOwnership,
) -> DependencyDecision {
    match ownership {
        SymbolOwnership::Generated => DependencyDecision::Ignore,
        SymbolOwnership::Test => DependencyDecision::Verification,
        SymbolOwnership::ThirdParty | SymbolOwnership::Stdlib | SymbolOwnership::Unknown => {
            DependencyDecision::Boundary
        }
        SymbolOwnership::Application => match edge_kind {
            FeatureEdgeKind::Calls
            | FeatureEdgeKind::Instantiates
            | FeatureEdgeKind::Reads
            | FeatureEdgeKind::Writes
            | FeatureEdgeKind::Decorates
            | FeatureEdgeKind::RouteTo => DependencyDecision::Traverse,
            FeatureEdgeKind::UsesType => DependencyDecision::Include,
            FeatureEdgeKind::Imports => DependencyDecision::Ignore,
            FeatureEdgeKind::Tests => DependencyDecision::Verification,
        },
    }
}

fn classify_edge(edge: &DependencyEdge) -> Option<FeatureEdgeKind> {
    if edge
        .references
        .iter()
        .any(|reference| reference.usage == ReferenceUsage::ConstructorCall)
    {
        return Some(FeatureEdgeKind::Instantiates);
    }
    if edge.references.iter().any(|reference| {
        matches!(
            reference.usage,
            ReferenceUsage::Call | ReferenceUsage::MethodCall
        )
    }) {
        return Some(FeatureEdgeKind::Calls);
    }
    if edge
        .references
        .iter()
        .any(|reference| reference.usage == ReferenceUsage::Decorator)
    {
        return Some(FeatureEdgeKind::Decorates);
    }
    if edge
        .references
        .iter()
        .any(|reference| reference.usage == ReferenceUsage::AttributeAccess)
    {
        return Some(FeatureEdgeKind::Reads);
    }
    if edge.references.iter().any(|reference| {
        matches!(
            reference.usage,
            ReferenceUsage::TypeAnnotation | ReferenceUsage::BaseClass
        )
    }) {
        return Some(FeatureEdgeKind::UsesType);
    }
    None
}

fn initial_member(
    symbol_id: SymbolId,
    role: FeatureRole,
    ownership: SymbolOwnership,
    is_pinned: bool,
    reason: InclusionReason,
) -> FeatureMember {
    let evidence = FeatureEvidence {
        discovered_from: None,
        edge_kind: None,
        depth: 0,
        reason,
        reference_ranges: Vec::new(),
    };
    FeatureMember {
        symbol_id,
        role,
        ownership,
        discovered_from: None,
        edge_kind: None,
        depth: 0,
        is_pinned,
        reason,
        evidence: vec![evidence],
    }
}

fn role_for_pinned(ownership: SymbolOwnership) -> FeatureRole {
    match ownership {
        SymbolOwnership::Application => FeatureRole::Supporting,
        SymbolOwnership::Test => FeatureRole::Verification,
        SymbolOwnership::ThirdParty
        | SymbolOwnership::Stdlib
        | SymbolOwnership::Generated
        | SymbolOwnership::Unknown => FeatureRole::Boundary,
    }
}

fn push_evidence(member: &mut FeatureMember, evidence: FeatureEvidence) {
    if !member.evidence.contains(&evidence) {
        member.evidence.push(evidence);
    }
}

fn deduplicate_ids(ids: Vec<SymbolId>) -> Vec<SymbolId> {
    let mut seen = HashSet::new();
    ids.into_iter()
        .filter(|symbol| seen.insert(symbol.clone()))
        .collect()
}

fn discover_verification(
    project: &ResolvedProject,
    ownership: &OwnershipClassifier,
    request: &FeatureRequest,
    protected: &HashSet<SymbolId>,
    members: &mut BTreeMap<SymbolId, FeatureMember>,
    external_boundary_count: usize,
    truncations: &mut BTreeSet<FeatureTruncation>,
) {
    loop {
        let mut changed = false;
        for edge in &project.dependencies {
            if ownership.classify_path(&edge.source.relative_path) != SymbolOwnership::Test {
                continue;
            }
            if request.excluded.contains(&edge.source) && !protected.contains(&edge.source) {
                continue;
            }
            let Some(target) = members.get(&edge.target) else {
                continue;
            };
            if !matches!(
                target.role,
                FeatureRole::Core | FeatureRole::Supporting | FeatureRole::Verification
            ) {
                continue;
            }
            let Some(original_kind) = classify_edge(edge) else {
                continue;
            };
            if !is_strong_edge(original_kind) {
                continue;
            }

            let depth = target.depth.saturating_add(1);
            if depth > request.limits.max_depth {
                truncations.insert(FeatureTruncation::MaxDepth {
                    limit: request.limits.max_depth,
                });
                continue;
            }
            let evidence = FeatureEvidence {
                discovered_from: Some(edge.target.clone()),
                edge_kind: Some(FeatureEdgeKind::Tests),
                depth,
                reason: InclusionReason::Verification,
                reference_ranges: edge
                    .references
                    .iter()
                    .map(|reference| reference.byte_range.clone())
                    .collect(),
            };

            if let Some(existing) = members.get_mut(&edge.source) {
                push_evidence(existing, evidence);
                continue;
            }
            if members.len() + external_boundary_count >= request.limits.max_symbols {
                truncations.insert(FeatureTruncation::MaxSymbols {
                    limit: request.limits.max_symbols,
                });
                continue;
            }

            members.insert(
                edge.source.clone(),
                FeatureMember {
                    symbol_id: edge.source.clone(),
                    role: FeatureRole::Verification,
                    ownership: SymbolOwnership::Test,
                    discovered_from: Some(edge.target.clone()),
                    edge_kind: Some(FeatureEdgeKind::Tests),
                    depth,
                    is_pinned: false,
                    reason: InclusionReason::Verification,
                    evidence: vec![evidence],
                },
            );
            changed = true;
        }
        if !changed {
            break;
        }
    }
}

fn is_strong_edge(kind: FeatureEdgeKind) -> bool {
    matches!(
        kind,
        FeatureEdgeKind::Calls
            | FeatureEdgeKind::Instantiates
            | FeatureEdgeKind::Reads
            | FeatureEdgeKind::Writes
            | FeatureEdgeKind::Decorates
            | FeatureEdgeKind::RouteTo
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ExternalBoundaryKey {
    source: SymbolId,
    access_path: Vec<String>,
    imported_from: Option<String>,
    edge_kind: FeatureEdgeKind,
    ownership: SymbolOwnership,
}

impl From<&ExternalBoundary> for ExternalBoundaryKey {
    fn from(boundary: &ExternalBoundary) -> Self {
        Self {
            source: boundary.discovered_from.clone(),
            access_path: boundary.access_path.clone(),
            imported_from: boundary.imported_from.clone(),
            edge_kind: boundary.edge_kind,
            ownership: boundary.ownership,
        }
    }
}

fn external_boundary_candidates(
    symbol: &Symbol,
    file: &FileAnalysis,
    depth: usize,
    ownership: &OwnershipClassifier,
) -> Vec<ExternalBoundary> {
    let mut boundaries = Vec::new();
    for reference in &symbol.references {
        if reference.resolved_target.is_some() || reference.access_path.is_empty() {
            continue;
        }

        if let Some(binding) = latest_import_binding(&file.imports, &reference.access_path[0]) {
            let imported_from = if let Some(imported_name) = &binding.imported_name {
                if binding.module.is_empty() {
                    imported_name.clone()
                } else {
                    format!("{}.{}", binding.module, imported_name)
                }
            } else {
                binding.module.clone()
            };
            let boundary_ownership = if binding.relative_level > 0 {
                SymbolOwnership::Unknown
            } else {
                ownership.classify_module(&binding.module)
            };
            boundaries.push(ExternalBoundary {
                role: FeatureRole::Boundary,
                ownership: boundary_ownership,
                discovered_from: symbol.id.clone(),
                access_path: reference.access_path.clone(),
                imported_from: Some(imported_from),
                edge_kind: edge_kind_for_usage(reference.usage),
                depth,
                reason: InclusionReason::ExternalInteraction,
                reference_ranges: vec![reference.byte_range.clone()],
            });
            continue;
        }

        if reference.usage == ReferenceUsage::Decorator
            && symbol.routes.iter().any(|route| {
                reference.access_path.first() == Some(&route.receiver)
                    && reference.byte_range == route.byte_range
            })
        {
            boundaries.push(ExternalBoundary {
                role: FeatureRole::Boundary,
                ownership: ownership.classify_module("fastapi"),
                discovered_from: symbol.id.clone(),
                access_path: reference.access_path.clone(),
                imported_from: Some("fastapi".to_owned()),
                edge_kind: FeatureEdgeKind::RouteTo,
                depth,
                reason: InclusionReason::ExternalInteraction,
                reference_ranges: vec![reference.byte_range.clone()],
            });
        }
    }
    boundaries
}

fn latest_import_binding<'analysis>(
    imports: &'analysis [ImportBinding],
    local_name: &str,
) -> Option<&'analysis ImportBinding> {
    imports
        .iter()
        .filter(|binding| !binding.is_wildcard && binding.local_name == local_name)
        .max_by_key(|binding| binding.byte_range.start)
}

fn edge_kind_for_usage(usage: ReferenceUsage) -> FeatureEdgeKind {
    match usage {
        ReferenceUsage::Call | ReferenceUsage::MethodCall => FeatureEdgeKind::Calls,
        ReferenceUsage::ConstructorCall => FeatureEdgeKind::Instantiates,
        ReferenceUsage::TypeAnnotation | ReferenceUsage::BaseClass => FeatureEdgeKind::UsesType,
        ReferenceUsage::Decorator => FeatureEdgeKind::Decorates,
        ReferenceUsage::AttributeAccess => FeatureEdgeKind::Reads,
    }
}

fn module_matches_prefix(module: &str, prefix: &str) -> bool {
    module == prefix
        || module
            .strip_prefix(prefix)
            .is_some_and(|remainder| remainder.starts_with('.'))
}

fn is_known_stdlib_module(module: &str) -> bool {
    matches!(
        module,
        "abc"
            | "argparse"
            | "array"
            | "ast"
            | "asyncio"
            | "base64"
            | "binascii"
            | "bisect"
            | "builtins"
            | "calendar"
            | "collections"
            | "concurrent"
            | "contextlib"
            | "contextvars"
            | "copy"
            | "csv"
            | "dataclasses"
            | "datetime"
            | "decimal"
            | "difflib"
            | "email"
            | "enum"
            | "functools"
            | "gc"
            | "getopt"
            | "getpass"
            | "glob"
            | "graphlib"
            | "gzip"
            | "hashlib"
            | "heapq"
            | "hmac"
            | "html"
            | "http"
            | "importlib"
            | "inspect"
            | "io"
            | "ipaddress"
            | "itertools"
            | "json"
            | "logging"
            | "math"
            | "multiprocessing"
            | "operator"
            | "os"
            | "pathlib"
            | "pickle"
            | "platform"
            | "queue"
            | "random"
            | "re"
            | "secrets"
            | "shlex"
            | "shutil"
            | "signal"
            | "socket"
            | "sqlite3"
            | "ssl"
            | "statistics"
            | "string"
            | "subprocess"
            | "sys"
            | "tempfile"
            | "textwrap"
            | "threading"
            | "time"
            | "timeit"
            | "traceback"
            | "types"
            | "typing"
            | "unittest"
            | "urllib"
            | "uuid"
            | "warnings"
            | "weakref"
            | "xml"
            | "zipfile"
            | "zoneinfo"
    )
}
