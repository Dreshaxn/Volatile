/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/
//! The in-memory index of one repository: file discovery, parsing, overlays and symbol lookup.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::thread;

use analysis::{
    FileAnalysis, ImportBinding, IncrementalProject, OwnershipClassifier, PythonParser,
    ReferenceUsage, ResolvedProject, Symbol, SymbolId, SymbolKind, SymbolOwnership,
};
use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Cancellation, EngineError, EngineResult, ErrorCode};
use crate::rank::EdgeKind;
use crate::text::{LineIndex, TextRange};

/// Syntax trees are walked recursively, and generated code can nest thousands of levels deep.
/// The system only provides the part of a stack that is really used.
pub const STACK_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct IndexLimits {
    pub max_files: usize,
    pub max_file_bytes: u64,
    pub max_total_bytes: u64,
}

impl Default for IndexLimits {
    fn default() -> Self {
        Self {
            max_files: 20_000,
            max_file_bytes: 1_000_000,
            max_total_bytes: 256_000_000,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexSummary {
    pub files: usize,
    pub symbols: usize,
    pub edges: usize,
    pub bytes: u64,
    pub skipped_files: usize,
    /// True when a limit left files out, so an absent dependency proves nothing.
    pub truncated: bool,
    pub source_roots: Vec<String>,
    pub elapsed_ms: f64,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateResult {
    pub changed_files: usize,
    pub resolved_files: usize,
    pub elapsed_ms: f64,
}

pub struct SourceFile {
    pub text: String,
    pub hash: String,
    pub lines: LineIndex,
}

impl SourceFile {
    fn new(text: String) -> Self {
        Self {
            hash: hash(&text),
            lines: LineIndex::new(&text),
            text,
        }
    }
}

/// How a symbol is described to the IDE.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WireSymbol {
    pub id: String,
    pub name: String,
    pub qualified_name: String,
    pub kind: &'static str,
    pub path: String,
    pub range: TextRange,
    pub ownership: &'static str,
    pub parameters: Vec<String>,
    pub is_async: bool,
}

/// Incoming edges by target, as indices into the project's sorted dependencies.
type IncomingIndex = HashMap<SymbolId, Vec<usize>>;

pub struct Workspace {
    pub root: PathBuf,
    limits: IndexLimits,
    files: HashMap<PathBuf, SourceFile>,
    /// Files whose text comes from an unsaved editor instead of the disk.
    overlays: BTreeSet<PathBuf>,
    project: IncrementalProject,
    source_roots: Vec<PathBuf>,
    incoming: OnceLock<IncomingIndex>,
    skipped_files: usize,
    truncated: bool,
    pub ownership: OwnershipClassifier,
}

impl Workspace {
    pub fn open(
        root: &Path,
        limits: IndexLimits,
        cancellation: &Cancellation,
    ) -> EngineResult<Self> {
        let root = root.canonicalize().map_err(|error| {
            EngineError::new(
                ErrorCode::UnknownFile,
                format!("Cannot open {}: {error}", root.display()),
            )
        })?;
        let mut ownership = OwnershipClassifier::default();
        let discovery = discover(&root, &ownership, limits, None, cancellation)?;
        let packages = discovery
            .files
            .iter()
            .flat_map(|path| path.ancestors().skip(1))
            .filter(|directory| is_package_named_like_output(&root, directory))
            .collect::<BTreeSet<_>>();
        for package in packages {
            ownership = ownership.with_path_rule(package, SymbolOwnership::Application);
        }
        let source_roots = detect_source_roots(&root, &discovery.files);
        let mut workspace = Self {
            root,
            limits,
            files: HashMap::with_capacity(discovery.files.len()),
            overlays: BTreeSet::new(),
            project: IncrementalProject::new(source_roots.iter().cloned()),
            source_roots,
            incoming: OnceLock::new(),
            skipped_files: discovery.skipped,
            truncated: discovery.truncated,
            ownership,
        };
        let parsed = parse_files(&workspace.root, discovery.files, cancellation)?;
        workspace.skipped_files += parsed.failed;
        cancellation.check()?;
        let mut analyses = Vec::with_capacity(parsed.files.len());
        for (source, analysis) in parsed.files {
            workspace
                .files
                .insert(analysis.relative_path.clone(), source);
            analyses.push(analysis);
        }
        workspace.project.update(analyses, []);
        Ok(workspace)
    }

    pub fn summary(&self, elapsed_ms: f64) -> IndexSummary {
        IndexSummary {
            files: self.files.len(),
            symbols: self
                .project()
                .files
                .values()
                .map(|file| file.symbols.len())
                .sum(),
            edges: self.project().dependencies.len(),
            bytes: self
                .files
                .values()
                .map(|source| source.text.len() as u64)
                .sum(),
            skipped_files: self.skipped_files,
            truncated: self.truncated,
            source_roots: self
                .source_roots
                .iter()
                .map(|root| wire_path(root))
                .collect(),
            elapsed_ms,
        }
    }

    pub fn project(&self) -> &ResolvedProject {
        self.project.project()
    }

    pub fn module_file(&self, module: &str) -> Option<&Path> {
        self.project.module_file(module)
    }

    pub fn imported_module(&self, path: &Path, binding: &ImportBinding) -> Option<String> {
        self.project.imported_module(path, binding)
    }

    pub fn modules(&self, path: &Path) -> &[String] {
        self.project.modules(path)
    }

    pub fn source_roots(&self) -> &[PathBuf] {
        &self.source_roots
    }

    pub fn source(&self, path: &Path) -> EngineResult<&SourceFile> {
        self.files.get(path).ok_or_else(|| {
            EngineError::new(
                ErrorCode::UnknownFile,
                format!("{} is not an indexed Python file", wire_path(path)),
            )
        })
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.files.contains_key(path)
    }

    /// Uses the text of an unsaved editor for one file until the file is saved or reverted.
    pub fn set_overlay(&mut self, path: &Path, text: String) -> EngineResult<UpdateResult> {
        // A file that only exists in the editor so far cannot be discovered, but it can be used.
        let is_accepted = self.contains(path)
            || !is_excluded(&self.root, &self.ownership, path)
                && (!self.root.join(path).exists() || self.discoverable(&[path])?.contains(path));
        if !is_accepted {
            return Ok(UpdateResult::default());
        }
        self.overlays.insert(path.to_path_buf());
        self.apply(vec![(path.to_path_buf(), Some(text))])
    }

    /// Reads files again after the IDE reports that they changed, appeared or disappeared.
    ///
    /// Moving or deleting a folder is reported once, for the folder, so a folder stands for every
    /// file below it. Unsaved text in there is kept, because its editor is still open.
    pub fn reload(&mut self, paths: &[PathBuf]) -> EngineResult<UpdateResult> {
        let (known, unknown) = paths
            .iter()
            .map(PathBuf::as_path)
            .partition::<HashSet<_>, _>(|path| self.contains(path));
        let mut affected = known
            .into_iter()
            .map(Path::to_path_buf)
            .collect::<BTreeSet<_>>();
        if !unknown.is_empty() {
            let new = unknown
                .iter()
                .copied()
                .filter(|path| {
                    !is_excluded(&self.root, &self.ownership, path)
                        && (is_python(path) || self.root.join(path).is_dir())
                })
                .collect::<Vec<_>>();
            let below = self
                .files
                .keys()
                .filter(|file| file.ancestors().any(|folder| unknown.contains(folder)))
                .cloned();
            affected.extend(
                below
                    .chain(self.discoverable(&new)?)
                    .filter(|file| !self.overlays.contains(file)),
            );
        }
        let mut changes = Vec::new();
        for path in affected {
            self.overlays.remove(&path);
            let is_known = self.contains(&path);
            if !is_known && self.files.len() + changes.len() >= self.limits.max_files {
                continue;
            }
            let text = read_source(&self.root, &path, self.limits.max_file_bytes);
            if text.is_some() || is_known {
                changes.push((path, text));
            }
        }
        self.apply(changes)
    }

    /// The files at or below `paths` that opening the repository would find, by the same rules.
    fn discoverable(&self, paths: &[&Path]) -> EngineResult<BTreeSet<PathBuf>> {
        if paths.is_empty() {
            return Ok(BTreeSet::new());
        }
        let discovery = discover(
            &self.root,
            &self.ownership,
            self.limits,
            Some(Within::new(paths)),
            &Cancellation::default(),
        )?;
        Ok(discovery.files.into_iter().collect())
    }

    fn apply(&mut self, changes: Vec<(PathBuf, Option<String>)>) -> EngineResult<UpdateResult> {
        let started = std::time::Instant::now();
        let mut parser = PythonParser::new()
            .map_err(|error| EngineError::new(ErrorCode::Internal, error.to_string()))?;
        let mut changed = Vec::new();
        let mut removed = Vec::new();
        for (path, text) in changes {
            let Some(text) = text else {
                self.files.remove(&path);
                removed.push(path);
                continue;
            };
            // Saving a file without changes, or typing and undoing, costs only a hash.
            let source = SourceFile::new(text);
            if self
                .files
                .get(&path)
                .is_some_and(|existing| existing.hash == source.hash)
            {
                continue;
            }
            let analysis = parser
                .analyze(&path, &source.text)
                .map_err(|error| EngineError::new(ErrorCode::InvalidParams, error.to_string()))?;
            self.files.insert(path, source);
            changed.push(analysis);
        }
        let summary = self.project.update(changed, removed);
        if summary.changed_files > 0 {
            self.incoming = OnceLock::new();
        }
        Ok(UpdateResult {
            changed_files: summary.changed_files,
            resolved_files: summary.resolved_files,
            elapsed_ms: started.elapsed().as_secs_f64() * 1_000.0,
        })
    }

    /// The dependencies that point at a symbol, built once for each version of the project.
    pub fn dependents_of(&self, id: &SymbolId) -> impl Iterator<Item = &analysis::DependencyEdge> {
        let dependencies = &self.project().dependencies;
        let incoming = self.incoming.get_or_init(|| {
            let mut incoming = IncomingIndex::new();
            for (index, edge) in dependencies.iter().enumerate() {
                incoming.entry(edge.target.clone()).or_default().push(index);
            }
            incoming
        });
        incoming
            .get(id)
            .into_iter()
            .flatten()
            .map(|index| &dependencies[*index])
    }

    pub fn analysis(&self, path: &Path) -> EngineResult<&FileAnalysis> {
        self.project().files.get(path).ok_or_else(|| {
            EngineError::new(
                ErrorCode::UnknownFile,
                format!("{} is not an indexed Python file", wire_path(path)),
            )
        })
    }

    /// Finds a symbol by its wire id, `path/to/file.py:Qualified.name`.
    pub fn symbol(&self, id: &str) -> EngineResult<&Symbol> {
        let unknown = || {
            EngineError::new(
                ErrorCode::UnknownSymbol,
                format!("{id} is not in the index"),
            )
        };
        let (path, name) = id.rsplit_once(':').ok_or_else(unknown)?;
        self.project()
            .files
            .get(&relative_path(path)?)
            .and_then(|file| {
                file.symbols
                    .iter()
                    .find(|symbol| symbol.qualified_name == name)
            })
            .ok_or_else(unknown)
    }

    pub fn wire_symbol(&self, symbol: &Symbol) -> EngineResult<WireSymbol> {
        let source = self.source(&symbol.relative_path)?;
        Ok(WireSymbol {
            id: wire_id(&symbol.id),
            name: symbol.name.clone(),
            qualified_name: symbol.qualified_name.clone(),
            kind: kind_name(symbol.kind),
            path: wire_path(&symbol.relative_path),
            range: source.lines.range(&source.text, &symbol.byte_range),
            ownership: ownership_name(self.ownership.classify_path(&symbol.relative_path)),
            parameters: symbol.parameters.clone(),
            is_async: symbol.is_async,
        })
    }

    pub fn wire_range(&self, path: &Path, bytes: &Range<usize>) -> EngineResult<TextRange> {
        let source = self.source(path)?;
        Ok(source.lines.range(&source.text, bytes))
    }

    pub fn is_test(&self, id: &SymbolId) -> bool {
        self.ownership.classify_path(&id.relative_path) == SymbolOwnership::Test
    }
}

pub fn wire_path(path: &Path) -> String {
    path.components()
        .filter_map(|component| component.as_os_str().to_str())
        .collect::<Vec<_>>()
        .join("/")
}

pub fn wire_id(id: &SymbolId) -> String {
    format!("{}:{}", wire_path(&id.relative_path), id.qualified_name)
}

/// Accepts only normalized paths below the repository root.
pub fn relative_path(path: &str) -> EngineResult<PathBuf> {
    let path = PathBuf::from(path);
    if path.as_os_str().is_empty()
        || !path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return Err(EngineError::new(
            ErrorCode::InvalidParams,
            format!("Expected a path inside the repository: {}", path.display()),
        ));
    }
    Ok(path)
}

pub fn kind_name(kind: SymbolKind) -> &'static str {
    match kind {
        SymbolKind::Class => "class",
        SymbolKind::Function => "function",
        SymbolKind::Method => "method",
    }
}

pub fn ownership_name(ownership: SymbolOwnership) -> &'static str {
    match ownership {
        SymbolOwnership::Application => "application",
        SymbolOwnership::Test => "test",
        SymbolOwnership::ThirdParty => "thirdParty",
        SymbolOwnership::Stdlib => "stdlib",
        SymbolOwnership::Generated => "generated",
        SymbolOwnership::Unknown => "unknown",
    }
}

pub fn edge_kind(usage: ReferenceUsage) -> EdgeKind {
    match usage {
        ReferenceUsage::Call | ReferenceUsage::MethodCall | ReferenceUsage::Decorator => {
            EdgeKind::Calls
        }
        ReferenceUsage::ConstructorCall => EdgeKind::Instantiates,
        ReferenceUsage::TypeAnnotation | ReferenceUsage::BaseClass => EdgeKind::UsesType,
        ReferenceUsage::AttributeAccess => EdgeKind::Reads,
    }
}

pub fn hash(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

struct Discovery {
    files: Vec<PathBuf>,
    skipped: usize,
    truncated: bool,
}

fn is_excluded(root: &Path, ownership: &OwnershipClassifier, path: &Path) -> bool {
    let mut reduced = PathBuf::new();
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        if !is_package_named_like_output(root, &current) {
            reduced.push(component);
        }
    }
    matches!(
        ownership.classify_path(&reduced),
        SymbolOwnership::Generated | SymbolOwnership::ThirdParty
    ) || path
        .components()
        .any(|component| component.as_os_str() == "node_modules")
}

/// `build` usually holds build output, but with an `__init__.py` it is a package someone wrote.
fn is_package_named_like_output(root: &Path, directory: &Path) -> bool {
    directory
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| matches!(name, "build" | "dist" | "generated" | "target"))
        && root.join(directory).join("__init__.py").is_file()
}

fn is_python(path: &Path) -> bool {
    path.extension().and_then(|extension| extension.to_str()) == Some("py")
}

/// Limits a search to some files and folders.
struct Within {
    paths: HashSet<PathBuf>,
    /// The folders on the way to them.
    parents: HashSet<PathBuf>,
}

impl Within {
    fn new(paths: &[&Path]) -> Self {
        Self {
            paths: paths.iter().map(|path| path.to_path_buf()).collect(),
            parents: paths
                .iter()
                .flat_map(|path| path.ancestors().skip(1))
                .map(Path::to_path_buf)
                .collect(),
        }
    }

    fn contains(&self, path: &Path) -> bool {
        self.parents.contains(path) || path.ancestors().any(|path| self.paths.contains(path))
    }
}

/// Lists Python files in a stable order. Ignored files, hidden files and links are left out.
fn discover(
    root: &Path,
    ownership: &OwnershipClassifier,
    limits: IndexLimits,
    within: Option<Within>,
    cancellation: &Cancellation,
) -> EngineResult<Discovery> {
    let filter_root = root.to_path_buf();
    let filter_ownership = ownership.clone();
    let walker = WalkBuilder::new(root)
        .follow_links(false)
        .require_git(false)
        .filter_entry(move |entry| {
            let path = entry.path();
            let relative = path.strip_prefix(&filter_root).unwrap_or(path);
            relative.as_os_str().is_empty()
                || within
                    .as_ref()
                    .is_none_or(|within| within.contains(relative))
                    && !(is_excluded(&filter_root, &filter_ownership, relative)
                    // A virtual environment can have any name, but it always has this file.
                    || (path.is_dir() && path.join("pyvenv.cfg").is_file()))
        })
        .build();
    let mut files = Vec::new();
    let mut skipped = 0;
    let mut truncated = false;
    let mut total = 0;
    for entry in walker {
        cancellation.check()?;
        let Ok(entry) = entry else {
            skipped += 1;
            continue;
        };
        let path = entry.path();
        if !entry.file_type().is_some_and(|kind| kind.is_file()) || !is_python(path) {
            continue;
        }
        let size = entry.metadata().map_or(0, |metadata| metadata.len());
        if size > limits.max_file_bytes {
            skipped += 1;
            continue;
        }
        if files.len() >= limits.max_files || total + size > limits.max_total_bytes {
            truncated = true;
            break;
        }
        total += size;
        if let Ok(relative) = path.strip_prefix(root) {
            files.push(relative.to_path_buf());
        }
    }
    files.sort();
    Ok(Discovery {
        files,
        skipped,
        truncated,
    })
}

/// Directories that Python would have on its import path: the repository itself, the parent of
/// every top-level package, and every directory with a project file.
fn detect_source_roots(root: &Path, files: &[PathBuf]) -> Vec<PathBuf> {
    let packages = files
        .iter()
        .filter(|path| path.file_name().is_some_and(|name| name == "__init__.py"))
        .filter_map(|path| path.parent())
        .collect::<BTreeSet<_>>();
    let mut roots = BTreeSet::new();
    for package in &packages {
        if let Some(parent) = package.parent()
            && !packages.contains(parent)
        {
            roots.insert(parent.to_path_buf());
        }
    }
    let directories = files
        .iter()
        .flat_map(|path| path.ancestors().skip(1))
        .collect::<BTreeSet<_>>();
    for directory in directories {
        let absolute = root.join(directory);
        if ["pyproject.toml", "setup.py", "setup.cfg", "manage.py"]
            .iter()
            .any(|name| absolute.join(name).is_file())
        {
            roots.insert(directory.to_path_buf());
            let source = directory.join("src");
            if absolute.join("src").is_dir() && !packages.contains(source.as_path()) {
                roots.insert(source);
            }
        }
    }
    roots.remove(Path::new(""));
    // The repository comes first, because relative imports use the first module name of a file.
    std::iter::once(PathBuf::new()).chain(roots).collect()
}

fn read_source(root: &Path, path: &Path, max_bytes: u64) -> Option<String> {
    let absolute = root.join(path);
    let metadata = fs::symlink_metadata(&absolute).ok()?;
    if !metadata.is_file() || metadata.len() > max_bytes {
        return None;
    }
    // A linked parent directory must not lead outside the repository.
    if !absolute.canonicalize().ok()?.starts_with(root) {
        return None;
    }
    String::from_utf8(fs::read(absolute).ok()?).ok()
}

struct ParsedFiles {
    files: Vec<(SourceFile, FileAnalysis)>,
    failed: usize,
}

fn parse_files(
    root: &Path,
    paths: Vec<PathBuf>,
    cancellation: &Cancellation,
) -> EngineResult<ParsedFiles> {
    let workers = thread::available_parallelism()
        .map_or(1, |count| count.get().min(8))
        .min(paths.len().max(1));
    let size = paths.len().div_ceil(workers).max(1);
    let total = paths.len();
    let results = thread::scope(|scope| {
        let handles = paths
            .chunks(size)
            .map(|chunk| {
                let builder = thread::Builder::new().stack_size(STACK_BYTES);
                builder.spawn_scoped(
                    scope,
                    move || -> EngineResult<Vec<(SourceFile, FileAnalysis)>> {
                        let mut parser = PythonParser::new().map_err(|error| {
                            EngineError::new(ErrorCode::Internal, error.to_string())
                        })?;
                        let mut parsed = Vec::with_capacity(chunk.len());
                        for path in chunk {
                            cancellation.check()?;
                            // One unreadable file must not prevent the rest from being useful.
                            if let Some(text) = read_source(root, path, u64::MAX)
                                && let Ok(analysis) = parser.analyze(path, &text)
                            {
                                parsed.push((SourceFile::new(text), analysis));
                            }
                        }
                        Ok(parsed)
                    },
                )
            })
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .map(|handle| {
                let handle = handle
                    .map_err(|error| EngineError::new(ErrorCode::Internal, error.to_string()))?;
                handle.join().unwrap_or_else(|_| {
                    Err(EngineError::new(
                        ErrorCode::Internal,
                        "A parser thread failed",
                    ))
                })
            })
            .collect::<EngineResult<Vec<_>>>()
    })?;
    let files = results.into_iter().flatten().collect::<Vec<_>>();
    Ok(ParsedFiles {
        failed: total - files.len(),
        files,
    })
}

/// The hashes of files and symbols that a learning session was made from.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Fingerprints {
    /// Absent files and symbols are missing from these maps.
    pub files: BTreeMap<String, String>,
    pub symbols: BTreeMap<String, String>,
}

impl Workspace {
    pub fn fingerprints(&self, paths: &[String], symbols: &[String]) -> Fingerprints {
        let mut fingerprints = Fingerprints::default();
        for path in paths {
            if let Ok(relative) = relative_path(path)
                && let Some(source) = self.files.get(&relative)
            {
                fingerprints.files.insert(path.clone(), source.hash.clone());
            }
        }
        for id in symbols {
            if let Ok(symbol) = self.symbol(id) {
                fingerprints
                    .symbols
                    .insert(id.clone(), self.symbol_hash(symbol));
            }
        }
        fingerprints
    }

    pub fn symbol_text(&self, symbol: &Symbol) -> &str {
        self.files
            .get(&symbol.relative_path)
            .map_or("", |source| &source.text[symbol.byte_range.clone()])
    }

    pub fn symbol_hash(&self, symbol: &Symbol) -> String {
        hash(self.symbol_text(symbol))
    }
}
