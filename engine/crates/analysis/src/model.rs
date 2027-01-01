use std::collections::BTreeMap;
use std::ops::Range;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SymbolKind {
    Class,
    Function,
    Method,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SymbolId {
    pub relative_path: PathBuf,
    pub qualified_name: String,
    pub kind: SymbolKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReferenceUsage {
    Call,
    ConstructorCall,
    MethodCall,
    TypeAnnotation,
    Decorator,
    BaseClass,
    AttributeAccess,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolReference {
    pub name: String,
    pub access_path: Vec<String>,
    pub usage: ReferenceUsage,
    pub byte_range: Range<usize>,
    pub resolved_target: Option<SymbolId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecoratorInfo {
    pub access_path: Vec<String>,
    pub byte_range: Range<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FastApiOperation {
    Get,
    Post,
    Put,
    Patch,
    Delete,
    Options,
    Head,
    Trace,
    ApiRoute,
    WebSocket,
}

impl FastApiOperation {
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        match name {
            "get" => Some(Self::Get),
            "post" => Some(Self::Post),
            "put" => Some(Self::Put),
            "patch" => Some(Self::Patch),
            "delete" => Some(Self::Delete),
            "options" => Some(Self::Options),
            "head" => Some(Self::Head),
            "trace" => Some(Self::Trace),
            "api_route" => Some(Self::ApiRoute),
            "websocket" => Some(Self::WebSocket),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteInfo {
    pub handler: SymbolId,
    pub receiver: String,
    pub operation: FastApiOperation,
    pub path: String,
    pub byte_range: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    pub id: SymbolId,
    pub name: String,
    pub qualified_name: String,
    pub kind: SymbolKind,
    pub relative_path: PathBuf,
    pub byte_range: Range<usize>,
    pub line_range: Range<usize>,
    pub parent: Option<SymbolId>,
    pub parameters: Vec<String>,
    /// The parameter through which a method reaches its own object or class.
    pub receiver: Option<String>,
    pub references: Vec<SymbolReference>,
    pub decorators: Vec<DecoratorInfo>,
    pub routes: Vec<RouteInfo>,
    pub is_async: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportBinding {
    pub local_name: String,
    pub module: String,
    pub imported_name: Option<String>,
    pub relative_level: usize,
    pub is_wildcard: bool,
    /// Bound while the module loads, so that other modules can import the name from this one.
    pub is_module_level: bool,
    /// Written in a branch, like the imports of a fallback in `try` and `except`.
    pub is_conditional: bool,
    pub byte_range: Range<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticKind {
    SyntaxError,
    MissingSyntax,
    ShadowedDefinition,
    AmbiguousModule,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalysisDiagnostic {
    pub kind: DiagnosticKind,
    pub message: String,
    pub byte_range: Range<usize>,
    pub line_range: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowedDefinition {
    pub id: SymbolId,
    pub byte_range: Range<usize>,
    pub line_range: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileAnalysis {
    pub relative_path: PathBuf,
    pub symbols: Vec<Symbol>,
    pub imports: Vec<ImportBinding>,
    pub diagnostics: Vec<AnalysisDiagnostic>,
    pub shadowed_definitions: Vec<ShadowedDefinition>,
    pub(crate) binding_facts: Vec<BindingFact>,
    pub(crate) attribute_facts: Vec<AttributeFact>,
}

impl FileAnalysis {
    pub fn routes(&self) -> impl Iterator<Item = &RouteInfo> {
        self.symbols.iter().flat_map(|symbol| &symbol.routes)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BindingAction {
    BindType(Vec<String>),
    Invalidate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BindingFact {
    pub scope: SymbolId,
    pub local_name: String,
    pub action: BindingAction,
    pub byte_offset: usize,
}

/// One assignment to, or declaration of, an instance attribute. `type_path` is `None` when the
/// assigned value has no known type, which makes the attribute unresolvable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AttributeFact {
    pub class: SymbolId,
    pub attribute: String,
    pub type_path: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencyEdge {
    pub source: SymbolId,
    pub target: SymbolId,
    pub references: Vec<DependencyReference>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencyReference {
    pub usage: ReferenceUsage,
    pub byte_range: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProject {
    pub files: BTreeMap<PathBuf, FileAnalysis>,
    /// Sorted by source and then target, which `dependencies_of` relies on.
    pub dependencies: Vec<DependencyEdge>,
    pub diagnostics: Vec<AnalysisDiagnostic>,
}

impl ResolvedProject {
    pub fn symbol(&self, id: &SymbolId) -> Option<&Symbol> {
        self.files
            .get(&id.relative_path)?
            .symbols
            .iter()
            .find(|symbol| symbol.id == *id)
    }

    /// The outgoing edges of one symbol, found by binary search.
    pub fn dependencies_of(&self, id: &SymbolId) -> &[DependencyEdge] {
        let start = self.dependencies.partition_point(|edge| edge.source < *id);
        let length = self.dependencies[start..].partition_point(|edge| edge.source == *id);
        &self.dependencies[start..start + length]
    }
}
