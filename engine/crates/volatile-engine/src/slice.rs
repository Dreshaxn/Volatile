/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/
//! Cuts the smallest set of files out of a repository in which a few symbols still work.
//!
//! The slice follows names instead of resolved references. The resolver leaves a reference alone
//! when it cannot prove a target, which is right for a graph but would leave a practice file with
//! an undefined name. Following names can include a definition too many, never one too few, except
//! where Python itself decides at run time (`getattr`, plugin registries, import side effects).

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};

use analysis::{
    FileAnalysis, ImportBinding, ReferenceUsage, Symbol, SymbolId, SymbolKind, SymbolOwnership,
};
use serde::Serialize;
use tree_sitter::Node;

use crate::error::{Cancellation, EngineError, EngineResult, ErrorCode};
use crate::outline::{bound_names, header};
use crate::syntax::{children, definition, docstring, dotted, parse, text, walk};
use crate::workspace::{Workspace, wire_path};

/// Learners only open the files with their tasks, so the rest may be large. The limits stop a
/// session from copying most of a very big repository.
const MAX_FILES: usize = 400;
const MAX_BYTES: usize = 4_000_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SliceFile {
    pub path: String,
    pub text: String,
    /// `target` holds a symbol to rebuild, `support` what it needs, `test` its checks, and
    /// `package` is an `__init__.py` that only makes the folder importable.
    pub role: &'static str,
    /// Hash of the complete original file, to notice later changes.
    pub source_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Slice {
    pub files: Vec<SliceFile>,
    /// Folders to put on Python's import path, relative to the practice folder.
    pub source_roots: Vec<String>,
    /// Modules that must be installed, because they are not part of the repository.
    pub external_modules: Vec<String>,
    /// Import-time statements that were left out. They could matter to code that relies on them.
    pub omitted_statements: usize,
}

#[derive(Debug, Default)]
struct Names {
    /// Dotted names, each starting with a name to look up in the module.
    chains: BTreeSet<Vec<String>>,
    /// Attribute names used on any object, which decide the methods a class has to keep.
    attributes: BTreeSet<String>,
}

#[derive(Debug)]
struct Member {
    range: Range<usize>,
    name: Option<String>,
    /// Kept whenever the class is kept: fields, dunder methods and registered callbacks.
    always: bool,
    names: Names,
}

#[derive(Debug)]
enum ItemKind {
    /// The docstring, and `from __future__`, which changes the meaning of the whole file.
    Header,
    Import {
        bindings: Vec<ImportBinding>,
    },
    Class {
        members: Vec<Member>,
        body_start: usize,
    },
    Function,
    Statement {
        /// Imports below `if TYPE_CHECKING:` or `try:`.
        nested_imports: Vec<ImportBinding>,
    },
}

#[derive(Debug)]
struct Item {
    range: Range<usize>,
    kind: ItemKind,
    binds: BTreeSet<String>,
    names: Names,
    /// The statement calls a function of its own module while the module loads, as in `_init()`.
    /// Such a call can fill in values that nothing in the statement names.
    initializes: bool,
    /// Importing the module works the same without the statement.
    is_inert: bool,
}

#[derive(Debug, Default)]
struct Included {
    items: BTreeSet<usize>,
    members: BTreeMap<usize, BTreeSet<usize>>,
    bindings: BTreeMap<usize, BTreeSet<usize>>,
}

struct Module {
    items: Vec<Item>,
    included: Included,
    is_test: bool,
}

pub struct SliceRequest<'request> {
    /// Symbol ids that the learner rebuilds, and that the slice must contain in full.
    pub targets: &'request [String],
    /// Test functions or methods that check them.
    pub tests: &'request [String],
}

struct Slicer<'workspace> {
    workspace: &'workspace Workspace,
    modules: BTreeMap<PathBuf, Module>,
    pending: VecDeque<(PathBuf, Vec<String>)>,
    visited: HashSet<(PathBuf, Vec<String>)>,
    attributes: BTreeSet<String>,
    external: BTreeSet<String>,
    /// Files that were included completely.
    complete: BTreeSet<PathBuf>,
}

pub fn slice(
    workspace: &Workspace,
    request: &SliceRequest<'_>,
    cancellation: &Cancellation,
) -> EngineResult<Slice> {
    let mut slicer = Slicer {
        workspace,
        modules: BTreeMap::new(),
        pending: VecDeque::new(),
        visited: HashSet::new(),
        attributes: BTreeSet::new(),
        external: BTreeSet::new(),
        complete: BTreeSet::new(),
    };
    let mut target_files = BTreeSet::new();
    for id in request.targets.iter().chain(request.tests) {
        let symbol = workspace.symbol(id)?;
        let path = symbol.relative_path.clone();
        slicer.load(&path)?;
        // Naming a method keeps it in its class; the class itself is found by its own name.
        let chain = symbol
            .qualified_name
            .split('.')
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if symbol.kind == SymbolKind::Method {
            slicer.attributes.insert(symbol.name.clone());
        }
        slicer.pending.push_back((path, chain));
    }
    for id in request.targets {
        target_files.insert(workspace.symbol(id)?.relative_path.clone());
    }
    if !request.tests.is_empty() {
        slicer.load_test_support(request.tests)?;
    }
    slicer.follow(cancellation)?;
    slicer.finish(&target_files)
}

impl Slicer<'_> {
    fn load(&mut self, path: &Path) -> EngineResult<()> {
        if self.modules.contains_key(path) {
            return Ok(());
        }
        if self.modules.len() >= MAX_FILES {
            return Err(EngineError::new(
                ErrorCode::ScopeTooLarge,
                format!("This selection depends on more than {MAX_FILES} files"),
            ));
        }
        let source = self.workspace.source(path)?;
        let analysis = self.workspace.analysis(path)?;
        let is_test = self.workspace.ownership.classify_path(path) == SymbolOwnership::Test;
        let mut items = split_module(&source.text, analysis, is_test)?;
        for item in &mut items {
            let ItemKind::Class { members, .. } = &mut item.kind else {
                continue;
            };
            let class = analysis.symbols.iter().find(|symbol| {
                symbol.kind == SymbolKind::Class && item.binds.contains(&symbol.qualified_name)
            });
            if class.is_some_and(|class| self.has_outside_base(class, &mut HashSet::new())) {
                for member in members {
                    member.always = true;
                }
            }
        }
        let mut module = Module {
            items,
            included: Included::default(),
            is_test,
        };
        for (index, item) in module.items.iter().enumerate() {
            if matches!(item.kind, ItemKind::Header) {
                module.included.items.insert(index);
            }
        }
        self.modules.insert(path.to_path_buf(), module);
        // Importing `a.b.c` runs `a/__init__.py` and `a/b/__init__.py` first.
        let mut directory = path.parent();
        while let Some(parent) = directory {
            let initializer = parent.join("__init__.py");
            if initializer != path && self.workspace.contains(&initializer) {
                self.load(&initializer)?;
            }
            directory = parent.parent();
        }
        Ok(())
    }

    /// Whether code outside the repository may call the methods of a class, as `logging` calls
    /// `emit` and `ast.NodeVisitor` calls `visit_Name`. Such calls appear nowhere in the slice.
    fn has_outside_base(&self, class: &Symbol, visited: &mut HashSet<SymbolId>) -> bool {
        const HARMLESS: &[&str] = &[
            "object",
            "ABC",
            "ABCMeta",
            "Protocol",
            "Generic",
            "Enum",
            "IntEnum",
            "StrEnum",
            "NamedTuple",
            "TypedDict",
            "BaseModel",
            "Exception",
            "ValueError",
            "RuntimeError",
        ];
        visited.insert(class.id.clone())
            && class
                .references
                .iter()
                .filter(|reference| reference.usage == ReferenceUsage::BaseClass)
                .any(|reference| match &reference.resolved_target {
                    Some(base) => self
                        .workspace
                        .project()
                        .symbol(base)
                        .is_some_and(|base| self.has_outside_base(base, visited)),
                    None => !HARMLESS.contains(&reference.name.as_str()),
                })
    }

    /// Pytest finds fixtures by name in every `conftest.py` above a test.
    fn load_test_support(&mut self, tests: &[String]) -> EngineResult<()> {
        let mut supports = BTreeSet::new();
        for id in tests {
            let symbol = self.workspace.symbol(id)?;
            for directory in symbol.relative_path.ancestors().skip(1) {
                let support = directory.join("conftest.py");
                if self.workspace.contains(&support) {
                    supports.insert(support);
                }
            }
        }
        for support in supports {
            self.load(&support)?;
            let automatic = self.modules[&support]
                .items
                .iter()
                .filter(|item| {
                    let source = &self.workspace.source(&support).expect("loaded").text;
                    source[item.range.clone()].contains("autouse")
                })
                .flat_map(|item| item.binds.iter().cloned())
                .collect::<Vec<_>>();
            for name in automatic {
                self.pending.push_back((support.clone(), vec![name]));
            }
        }
        Ok(())
    }

    fn follow(&mut self, cancellation: &Cancellation) -> EngineResult<()> {
        loop {
            while let Some((path, chain)) = self.pending.pop_front() {
                cancellation.check()?;
                if self.visited.insert((path.clone(), chain.clone())) {
                    self.find(&path, &chain)?;
                }
            }
            if !self.keep_used_methods() && !self.keep_initializers()? {
                return Ok(());
            }
        }
    }

    fn find(&mut self, path: &Path, chain: &[String]) -> EngineResult<()> {
        self.load(path)?;
        let Some(name) = chain.first() else {
            return Ok(());
        };
        let module = &self.modules[path];
        let matches = module
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| item.binds.contains(name))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        if matches.is_empty() {
            if module.is_test {
                self.find_fixture(path, name);
            }
            return self.find_in_wildcards(path, chain);
        }
        for index in matches {
            self.include(path, index, chain)?;
        }
        Ok(())
    }

    fn find_fixture(&mut self, path: &Path, name: &str) {
        let supports = self
            .modules
            .iter()
            .filter(|(candidate, module)| {
                candidate.as_path() != path
                    && candidate
                        .file_name()
                        .is_some_and(|file| file == "conftest.py")
                    && candidate
                        .parent()
                        .is_some_and(|directory| path.starts_with(directory))
                    && module.items.iter().any(|item| item.binds.contains(name))
            })
            .map(|(candidate, _)| candidate.clone())
            .collect::<Vec<_>>();
        for support in supports {
            self.pending.push_back((support, vec![name.to_owned()]));
        }
    }

    fn find_in_wildcards(&mut self, path: &Path, chain: &[String]) -> EngineResult<()> {
        let mut wildcards = Vec::new();
        for (index, item) in self.modules[path].items.iter().enumerate() {
            if let ItemKind::Import { bindings } = &item.kind {
                for (position, binding) in bindings.iter().enumerate() {
                    if binding.is_wildcard {
                        wildcards.push((index, position, binding.clone()));
                    }
                }
            }
        }
        for (index, position, binding) in wildcards {
            let Some(module) = self.workspace.imported_module(path, &binding) else {
                continue;
            };
            let target = self.workspace.module_file(&module).map(Path::to_path_buf);
            if let Some(target) = &target {
                self.load(target)?;
                let exports = self.modules[target]
                    .items
                    .iter()
                    .any(|item| item.binds.contains(&chain[0]));
                if !exports {
                    continue;
                }
                self.pending.push_back((target.clone(), chain.to_vec()));
            } else if is_builtin(&chain[0]) {
                continue;
            } else {
                self.add_external(&binding, &module);
            }
            let included = &mut self.module_mut(path).included;
            included.items.insert(index);
            included.bindings.entry(index).or_default().insert(position);
        }
        Ok(())
    }

    fn module_mut(&mut self, path: &Path) -> &mut Module {
        self.modules.get_mut(path).expect("the module is loaded")
    }

    fn include(&mut self, path: &Path, index: usize, chain: &[String]) -> EngineResult<()> {
        let is_new = self.module_mut(path).included.items.insert(index);
        let name = &chain[0];
        let mut imports = Vec::new();
        {
            let module = self.modules.get_mut(path).expect("the module is loaded");
            match &module.items[index].kind {
                ItemKind::Import { bindings } => {
                    for (position, binding) in bindings.iter().enumerate() {
                        if binding.local_name == *name && !binding.is_wildcard {
                            module
                                .included
                                .bindings
                                .entry(index)
                                .or_default()
                                .insert(position);
                            imports.push(binding.clone());
                        }
                    }
                }
                ItemKind::Statement { nested_imports } => imports.extend(
                    nested_imports
                        .iter()
                        .filter(|binding| binding.local_name == *name)
                        .cloned(),
                ),
                _ => {}
            }
        }
        for binding in imports {
            self.follow_import(path, &binding, &chain[1..])?;
        }
        if is_new {
            let item = &self.modules[path].items[index];
            let chains = item.names.chains.iter().cloned().collect::<Vec<_>>();
            let attributes = item.names.attributes.iter().cloned().collect::<Vec<_>>();
            let guarded = match &item.kind {
                // Imports in a `try:` run even when the name that was asked for is another one.
                ItemKind::Statement { nested_imports } => nested_imports.clone(),
                _ => Vec::new(),
            };
            self.use_names(path, chains, attributes);
            for binding in guarded {
                self.pending
                    .push_back((path.to_path_buf(), vec![binding.local_name.clone()]));
            }
        }
        Ok(())
    }

    fn use_names(&mut self, path: &Path, chains: Vec<Vec<String>>, attributes: Vec<String>) {
        for chain in chains {
            self.pending.push_back((path.to_path_buf(), chain));
        }
        self.attributes.extend(attributes);
    }

    /// Adds methods that something in the slice may call. Returns whether any were added.
    fn keep_used_methods(&mut self) -> bool {
        let mut found = Vec::new();
        for (path, module) in &mut self.modules {
            for index in module.included.items.clone() {
                let ItemKind::Class { members, .. } = &module.items[index].kind else {
                    continue;
                };
                let kept = module.included.members.entry(index).or_default();
                for (position, member) in members.iter().enumerate() {
                    let used = member.always
                        || member
                            .name
                            .as_ref()
                            .is_some_and(|name| self.attributes.contains(name));
                    if used && kept.insert(position) {
                        found.push((
                            path.clone(),
                            member.name.clone(),
                            member.names.chains.iter().cloned().collect::<Vec<_>>(),
                            member.names.attributes.iter().cloned().collect::<Vec<_>>(),
                        ));
                    }
                }
            }
        }
        let changed = !found.is_empty();
        for (path, name, chains, attributes) in found {
            // An override in a subclass matters as soon as the base method is kept.
            self.attributes.extend(name);
            self.use_names(&path, chains, attributes);
        }
        changed
    }

    /// Adds the initializers of every module that takes part. Returns whether any were added.
    fn keep_initializers(&mut self) -> EngineResult<bool> {
        let mut found = Vec::new();
        for (path, module) in &self.modules {
            let is_used = module
                .included
                .items
                .iter()
                .any(|index| !matches!(module.items[*index].kind, ItemKind::Header));
            if is_used {
                found.extend(
                    (0..module.items.len())
                        .filter(|index| {
                            module.items[*index].initializes
                                && !module.included.items.contains(index)
                        })
                        .map(|index| (path.clone(), index)),
                );
            }
        }
        for (path, index) in &found {
            self.include(path, *index, &[String::new()])?;
        }
        Ok(!found.is_empty())
    }

    fn follow_import(
        &mut self,
        path: &Path,
        binding: &ImportBinding,
        rest: &[String],
    ) -> EngineResult<()> {
        let Some(base) = self.workspace.imported_module(path, binding) else {
            return Ok(());
        };
        let file = |module: &str| self.workspace.module_file(module).map(Path::to_path_buf);
        if let Some(name) = &binding.imported_name {
            // In a package, `from . import part` binds `part` itself. That is not a definition.
            if let Some(target) = file(&base).filter(|target| target != path) {
                self.load(&target)?;
                if self.modules[&target]
                    .items
                    .iter()
                    .any(|item| item.binds.contains(name))
                {
                    let chain = std::iter::once(name.clone())
                        .chain(rest.iter().cloned())
                        .collect();
                    self.pending.push_back((target, chain));
                    return Ok(());
                }
            }
            let submodule = if base.is_empty() {
                name.clone()
            } else {
                format!("{base}.{name}")
            };
            if let Some(target) = file(&submodule) {
                return self.use_module(&target, rest);
            }
            if let Some(target) = file(&base) {
                // The name comes from a wildcard import in the target module.
                self.pending.push_back((target, vec![name.clone()]));
                return Ok(());
            }
            if !self.include_creator(&base)? {
                self.add_external(binding, &base);
            }
            return Ok(());
        }

        let parts = base.split('.').map(str::to_owned).collect::<Vec<_>>();
        if binding.local_name != parts[0] || parts.len() == 1 {
            return match file(&base) {
                Some(target) => self.use_module(&target, rest),
                None => {
                    if !self.include_creator(&base)? {
                        self.add_external(binding, &base);
                    }
                    Ok(())
                }
            };
        }
        // `import a.b` binds `a`, so the module is the longest part of `a.b.name` that is a file.
        let full = std::iter::once(parts[0].clone())
            .chain(rest.iter().cloned())
            .collect::<Vec<_>>();
        let mut found = false;
        if let Some(target) = file(&base) {
            self.load(&target)?;
            found = true;
        }
        for length in (1..=full.len()).rev() {
            if let Some(target) = file(&full[..length].join(".")) {
                return self.use_module(&target, &full[length..]);
            }
        }
        if !found {
            self.add_external(binding, &base);
        }
        Ok(())
    }

    /// Keeps the whole file that a missing module belongs to, such as `six.py` for `six.moves`.
    /// It creates that module while it runs, so any of its statements may take part.
    fn include_creator(&mut self, module: &str) -> EngineResult<bool> {
        let mut parent = module;
        while let Some((shorter, _)) = parent.rsplit_once('.') {
            parent = shorter;
            let Some(target) = self.workspace.module_file(parent).map(Path::to_path_buf) else {
                continue;
            };
            if !self.complete.insert(target.clone()) {
                return Ok(true);
            }
            self.load(&target)?;
            for index in 0..self.modules[&target].items.len() {
                let mut names = self.modules[&target].items[index].binds.clone();
                // Statements that bind nothing are the ones that create modules.
                if names.is_empty() {
                    names.insert(String::new());
                }
                for name in names {
                    self.include(&target, index, &[name])?;
                }
            }
            return Ok(true);
        }
        Ok(false)
    }

    fn use_module(&mut self, target: &Path, rest: &[String]) -> EngineResult<()> {
        self.load(target)?;
        if let Some(name) = rest.first() {
            let is_defined = self.modules[target]
                .items
                .iter()
                .any(|item| item.binds.contains(name));
            if !is_defined
                && let Some(module) = self.workspace.modules(target).first()
                && let Some(submodule) = self.workspace.module_file(&format!("{module}.{name}"))
            {
                let submodule = submodule.to_path_buf();
                return self.use_module(&submodule, &rest[1..]);
            }
            self.pending
                .push_back((target.to_path_buf(), rest.to_vec()));
            return Ok(());
        }
        // The module itself is passed around, so any of its names may be used.
        let names = self.modules[target]
            .items
            .iter()
            .flat_map(|item| item.binds.iter().cloned())
            .collect::<BTreeSet<_>>();
        for name in names {
            self.pending.push_back((target.to_path_buf(), vec![name]));
        }
        Ok(())
    }

    fn add_external(&mut self, binding: &ImportBinding, module: &str) {
        // A relative import that leads nowhere is missing from the repository, not installable.
        if binding.relative_level == 0
            && self.workspace.ownership.classify_module(module) != SymbolOwnership::Stdlib
            && let Some(package) = module.split('.').next()
            && !matches!(package, "" | "__future__")
        {
            self.external.insert(package.to_owned());
        }
    }

    fn finish(self, target_files: &BTreeSet<PathBuf>) -> EngineResult<Slice> {
        let mut files = Vec::with_capacity(self.modules.len());
        let mut omitted_statements = 0;
        let mut total = 0;
        for (path, module) in &self.modules {
            let source = self.workspace.source(path)?;
            let is_empty = module
                .included
                .items
                .iter()
                .all(|index| matches!(module.items[*index].kind, ItemKind::Header));
            let is_initializer = path.file_name().is_some_and(|name| name == "__init__.py");
            let text = if self.complete.contains(path) {
                source.text.clone()
            } else if is_empty {
                String::new()
            } else {
                render(&source.text, module)
            };
            if !is_empty {
                omitted_statements += module
                    .items
                    .iter()
                    .enumerate()
                    .filter(|(index, item)| {
                        matches!(item.kind, ItemKind::Statement { .. })
                            && item.binds.is_empty()
                            && !item.is_inert
                            && !module.included.items.contains(index)
                    })
                    .count();
            }
            // Cutting must never produce a file that Python rejects. The complete file is a safe
            // fallback, because its unused parts change nothing about the task.
            let text = if text.is_empty()
                || !parse(&text)?.root_node().has_error()
                || parse(&source.text)?.root_node().has_error()
            {
                text
            } else {
                source.text.clone()
            };
            total += text.len();
            files.push(SliceFile {
                path: wire_path(path),
                role: if target_files.contains(path) {
                    "target"
                } else if module.is_test {
                    "test"
                } else if is_initializer && is_empty {
                    "package"
                } else {
                    "support"
                },
                source_hash: source.hash.clone(),
                text,
            });
        }
        if total > MAX_BYTES {
            return Err(EngineError::new(
                ErrorCode::ScopeTooLarge,
                format!(
                    "This selection needs {} KB of context, more than the limit of {} KB",
                    total / 1_000,
                    MAX_BYTES / 1_000
                ),
            ));
        }
        let source_roots = self
            .workspace
            .source_roots()
            .iter()
            .filter(|root| {
                root.as_os_str().is_empty()
                    || self.modules.keys().any(|path| path.starts_with(root))
            })
            .map(|root| wire_path(root))
            .collect();
        Ok(Slice {
            files,
            source_roots,
            external_modules: self.external.into_iter().collect(),
            omitted_statements,
        })
    }
}

/// Splits a module into the top-level statements that a slice keeps or drops as a unit.
fn split_module(source: &str, analysis: &FileAnalysis, is_test: bool) -> EngineResult<Vec<Item>> {
    let tree = parse(source)?;
    let root = tree.root_node();
    let module_docstring = docstring(root);
    let imports_in = |range: &Range<usize>| {
        analysis
            .imports
            .iter()
            .filter(|binding| {
                range.start <= binding.byte_range.start && binding.byte_range.end <= range.end
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    let functions = children(root)
        .into_iter()
        .filter_map(definition)
        .filter(|node| node.kind() == "function_definition")
        .filter_map(|node| node.child_by_field_name("name"))
        .map(|name| text(name, source))
        .collect::<BTreeSet<_>>();
    let mut items = Vec::new();
    let mut comment_start: Option<usize> = None;
    let mut previous_end = 0;
    for node in children(root) {
        // A comment belongs to the statement below it when no blank line separates them.
        let gap = &source[previous_end..node.start_byte()];
        if gap.matches('\n').count() > 1 {
            comment_start = None;
        }
        previous_end = node.end_byte();
        if node.kind() == "comment" {
            // A comment at the end of a line belongs to that line, not to the next statement.
            if gap.contains('\n') || gap.is_empty() && node.start_byte() == 0 {
                comment_start.get_or_insert(node.start_byte());
            }
            continue;
        }
        let range = comment_start.take().unwrap_or(node.start_byte())..node.end_byte();
        let bindings = imports_in(&node.byte_range());
        let (kind, binds, names) = match node.kind() {
            _ if Some(node) == module_docstring => {
                (ItemKind::Header, BTreeSet::new(), Names::default())
            }
            "future_import_statement" => (ItemKind::Header, BTreeSet::new(), Names::default()),
            "import_statement" | "import_from_statement" => {
                let binds = bindings
                    .iter()
                    .filter(|binding| !binding.is_wildcard)
                    .map(|binding| binding.local_name.clone())
                    .collect();
                (ItemKind::Import { bindings }, binds, Names::default())
            }
            _ => match definition(node) {
                Some(inner) => {
                    let name = inner
                        .child_by_field_name("name")
                        .map(|name| text(name, source).to_owned());
                    let binds = name.into_iter().collect();
                    if inner.kind() == "class_definition" {
                        let (kind, names) = split_class(node, inner, source, is_test);
                        (kind, binds, names)
                    } else {
                        let names = names_in(&[node], source, is_test);
                        (ItemKind::Function, binds, names)
                    }
                }
                None => {
                    let mut binds = bound_names(node, source);
                    binds.extend(bindings.iter().map(|binding| binding.local_name.clone()));
                    // `items.append(x)` and `CONFIG["a"] = 1` complete a value defined earlier.
                    binds.extend(mutated_name(node, source));
                    (
                        ItemKind::Statement {
                            nested_imports: bindings,
                        },
                        binds,
                        names_in(&[node], source, false),
                    )
                }
            },
        };
        items.push(Item {
            range,
            kind,
            binds,
            names,
            initializes: calls_own_function(node, source, &functions),
            is_inert: is_inert(node, source),
        });
    }
    Ok(items)
}

/// Whether a statement does nothing on import: a text without a use, `pass`, `del`, or the block
/// that only runs when the file is the program.
fn is_inert(statement: Node<'_>, source: &str) -> bool {
    match statement.kind() {
        "pass_statement" | "delete_statement" => true,
        "expression_statement" => children(statement)
            .iter()
            .all(|child| matches!(child.kind(), "string" | "concatenated_string")),
        "if_statement" => {
            statement.child_by_field_name("alternative").is_none()
                && statement
                    .child_by_field_name("condition")
                    .is_some_and(|condition| {
                        let operands = children(condition);
                        let is = |expected: &[&str]| {
                            operands
                                .iter()
                                .any(|operand| expected.contains(&text(*operand, source)))
                        };
                        condition.kind() == "comparison_operator"
                            && text(condition, source).contains("==")
                            && operands.len() == 2
                            && is(&["__name__"])
                            && is(&["'__main__'", "\"__main__\""])
                    })
        }
        _ => false,
    }
}

fn calls_own_function(statement: Node<'_>, source: &str, functions: &BTreeSet<&str>) -> bool {
    let runs = match statement.kind() {
        "expression_statement" => statement
            .named_child(0)
            .is_some_and(|expression| expression.kind() == "call"),
        // `if __name__ == "__main__":` never runs when the module is imported.
        "if_statement" => !statement
            .child_by_field_name("condition")
            .is_some_and(|condition| text(condition, source).contains("__name__")),
        "for_statement" | "while_statement" | "with_statement" | "try_statement" => true,
        _ => false,
    };
    let mut found = false;
    if runs {
        walk(statement, &mut |node| {
            found |= node.kind() == "call"
                && node.child_by_field_name("function").is_some_and(|callee| {
                    callee.kind() == "identifier" && functions.contains(text(callee, source))
                });
            !found && definition(node).is_none() && node.kind() != "lambda"
        });
    }
    found
}

fn mutated_name(statement: Node<'_>, source: &str) -> Option<String> {
    let expression = (statement.kind() == "expression_statement")
        .then(|| statement.named_child(0))
        .flatten()?;
    let object = match expression.kind() {
        "call" => expression
            .child_by_field_name("function")
            .filter(|function| function.kind() == "attribute")?
            .child_by_field_name("object")?,
        "assignment" | "augmented_assignment" => {
            let left = expression.child_by_field_name("left")?;
            left.child_by_field_name("object")
                .or_else(|| left.child_by_field_name("value"))?
        }
        _ => return None,
    };
    dotted(object, source).map(|path| path[0].clone())
}

fn split_class(node: Node<'_>, inner: Node<'_>, source: &str, is_test: bool) -> (ItemKind, Names) {
    let mut outer = Vec::new();
    if node.kind() == "decorated_definition" {
        outer.extend(
            children(node)
                .into_iter()
                .filter(|child| child.kind() == "decorator"),
        );
    }
    outer.extend(inner.child_by_field_name("superclasses"));
    let names = names_in(&outer, source, false);
    let Some(body) = inner.child_by_field_name("body") else {
        return (
            ItemKind::Class {
                members: Vec::new(),
                body_start: inner.end_byte(),
            },
            names,
        );
    };
    let mut members = Vec::new();
    let mut comment_start: Option<usize> = None;
    for child in children(body) {
        if child.kind() == "comment" {
            comment_start.get_or_insert(child.start_byte());
            continue;
        }
        let range = comment_start.take().unwrap_or(child.start_byte())..child.end_byte();
        let name = definition(child)
            .and_then(|definition| definition.child_by_field_name("name"))
            .map(|name| text(name, source).to_owned());
        let is_registered = child.kind() == "decorated_definition"
            && children(child)
                .into_iter()
                .filter(|part| part.kind() == "decorator")
                .any(|decorator| {
                    let decorator = text(decorator, source).trim_start_matches('@').trim();
                    !matches!(decorator, "property" | "staticmethod" | "classmethod")
                        && !decorator.ends_with(".setter")
                });
        let mut names = names_in(&[child], source, is_test);
        // Class-level code reads other members by their plain name: `alias = method`.
        let class_level = match child.kind() {
            "decorated_definition" => children(child)
                .into_iter()
                .filter(|part| part.kind() == "decorator")
                .collect(),
            "function_definition" | "class_definition" => Vec::new(),
            _ => vec![child],
        };
        let read = names_in(&class_level, source, false).chains;
        names.attributes.extend(
            read.into_iter()
                .filter_map(|chain| chain.into_iter().next()),
        );
        members.push(Member {
            always: name.as_ref().is_none_or(|name| {
                (name.starts_with("__") && name.ends_with("__"))
                    || is_registered
                    || is_test && is_test_lifecycle(name)
            }),
            names,
            name,
            range,
        });
    }
    (
        ItemKind::Class {
            members,
            body_start: header(inner).end,
        },
        names,
    )
}

fn is_test_lifecycle(name: &str) -> bool {
    matches!(
        name,
        "setUp"
            | "tearDown"
            | "setUpClass"
            | "tearDownClass"
            | "asyncSetUp"
            | "asyncTearDown"
            | "setup_method"
            | "teardown_method"
            | "setup_class"
            | "teardown_class"
    )
}

/// Collects the names a piece of code reads. Local names are included as well: looking up a name
/// that the module does not define finds nothing.
fn names_in(nodes: &[Node<'_>], source: &str, with_parameters: bool) -> Names {
    let mut names = Names::default();
    for node in nodes {
        walk(*node, &mut |node| {
            match node.kind() {
                "attribute" => {
                    if let Some(attribute) = node.child_by_field_name("attribute") {
                        names.attributes.insert(text(attribute, source).to_owned());
                    }
                    if let Some(chain) = dotted(node, source) {
                        names.attributes.extend(chain[1..].iter().cloned());
                        names.chains.insert(chain);
                        return false;
                    }
                }
                "identifier" => {
                    let is_label = node.parent().is_some_and(|parent| {
                        let is_name = parent.child_by_field_name("name") == Some(node);
                        match parent.kind() {
                            "keyword_argument" | "function_definition" | "class_definition" => {
                                is_name
                            }
                            // A pytest fixture is requested by naming a parameter after it.
                            "default_parameter" | "typed_default_parameter" => {
                                is_name && !with_parameters
                            }
                            "parameters" | "typed_parameter" => !with_parameters,
                            "attribute" => parent.child_by_field_name("attribute") == Some(node),
                            _ => false,
                        }
                    });
                    if !is_label {
                        names.chains.insert(vec![text(node, source).to_owned()]);
                    }
                }
                "type" => {
                    // Quoted annotations are evaluated later, by tools and by some frameworks.
                    walk(node, &mut |part| {
                        if part.kind() == "string_content" {
                            for word in text(part, source).split(|character: char| {
                                !character.is_alphanumeric() && character != '_'
                            }) {
                                if !word.is_empty() {
                                    names.chains.insert(vec![word.to_owned()]);
                                }
                            }
                        }
                        true
                    });
                }
                _ => {}
            }
            true
        });
    }
    names
}

fn render(source: &str, module: &Module) -> String {
    let mut output = String::new();
    let mut previous: Option<usize> = None;
    for index in &module.included.items {
        let item = &module.items[*index];
        let is_block =
            |item: &Item| matches!(item.kind, ItemKind::Class { .. } | ItemKind::Function);
        if let Some(previous) = previous {
            let before = &module.items[previous];
            let gap = &source[before.range.end..item.range.start];
            if previous + 1 == *index && gap.trim().is_empty() && gap.contains('\n') {
                output.push_str(gap);
            } else if is_block(before) || is_block(item) {
                output.push_str("\n\n\n");
            } else if is_import(before) != is_import(item) {
                output.push_str("\n\n");
            } else {
                output.push('\n');
            }
        }
        previous = Some(*index);
        match &item.kind {
            ItemKind::Import { bindings } => {
                let kept = module.included.bindings.get(index);
                if kept.is_some_and(|kept| kept.len() == bindings.len()) {
                    output.push_str(&source[item.range.clone()]);
                } else {
                    let kept = bindings
                        .iter()
                        .enumerate()
                        .filter(|(position, _)| kept.is_some_and(|kept| kept.contains(position)))
                        .map(|(_, binding)| binding)
                        .collect::<Vec<_>>();
                    output.push_str(&render_import(&kept));
                }
            }
            ItemKind::Class {
                members,
                body_start,
            } => render_class(
                source,
                item,
                members,
                *body_start,
                module.included.members.get(index),
                &mut output,
            ),
            _ => output.push_str(&source[item.range.clone()]),
        }
    }
    output.push('\n');
    output
}

fn is_import(item: &Item) -> bool {
    matches!(item.kind, ItemKind::Import { .. } | ItemKind::Header)
}

fn render_import(bindings: &[&ImportBinding]) -> String {
    let Some(first) = bindings.first() else {
        return String::new();
    };
    let is_from = first.imported_name.is_some() || first.is_wildcard;
    let names = bindings
        .iter()
        .map(|binding| {
            let name = if binding.is_wildcard {
                return "*".to_owned();
            } else {
                binding.imported_name.as_deref().unwrap_or(&binding.module)
            };
            let bound = if is_from {
                name
            } else {
                name.split('.').next().unwrap_or(name)
            };
            if bound == binding.local_name {
                name.to_owned()
            } else {
                format!("{name} as {}", binding.local_name)
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    if is_from {
        format!(
            "from {}{} import {names}",
            ".".repeat(first.relative_level),
            first.module
        )
    } else {
        format!("import {names}")
    }
}

fn render_class(
    source: &str,
    item: &Item,
    members: &[Member],
    body_start: usize,
    kept: Option<&BTreeSet<usize>>,
    output: &mut String,
) {
    let is_kept = |position: &usize| kept.is_some_and(|kept| kept.contains(position));
    if (0..members.len()).all(|position| is_kept(&position)) {
        output.push_str(&source[item.range.clone()]);
        return;
    }
    output.push_str(&source[item.range.start..body_start]);
    let indent = members
        .first()
        .map(|member| {
            let line = source[..member.range.start]
                .rfind('\n')
                .map_or(0, |newline| newline + 1);
            source[line..member.range.start].to_owned()
        })
        .filter(|indent| !indent.is_empty() && indent.trim().is_empty())
        .unwrap_or_else(|| "    ".to_owned());
    let mut previous: Option<usize> = None;
    for position in (0..members.len()).filter(is_kept) {
        let member = &members[position];
        let gap = previous.map(|previous| &source[members[previous].range.end..member.range.start]);
        match gap {
            Some(gap)
                if previous.is_some_and(|previous| previous + 1 == position)
                    && gap.trim().is_empty() =>
            {
                output.push_str(gap);
            }
            Some(_) => {
                output.push_str("\n\n");
                output.push_str(&indent);
            }
            None => {
                output.push('\n');
                output.push_str(&indent);
            }
        }
        output.push_str(&source[member.range.clone()]);
        previous = Some(position);
    }
    if previous.is_none() {
        output.push('\n');
        output.push_str(&indent);
        output.push_str("pass");
    }
}

/// Names that Python defines without an import.
pub fn is_builtin(name: &str) -> bool {
    const BUILTINS: &[&str] = &[
        "ArithmeticError",
        "AssertionError",
        "AttributeError",
        "BaseException",
        "BaseExceptionGroup",
        "BlockingIOError",
        "BrokenPipeError",
        "BufferError",
        "BytesWarning",
        "ChildProcessError",
        "ConnectionAbortedError",
        "ConnectionError",
        "ConnectionRefusedError",
        "ConnectionResetError",
        "DeprecationWarning",
        "EOFError",
        "Ellipsis",
        "EncodingWarning",
        "EnvironmentError",
        "Exception",
        "ExceptionGroup",
        "False",
        "FileExistsError",
        "FileNotFoundError",
        "FloatingPointError",
        "FutureWarning",
        "GeneratorExit",
        "IOError",
        "ImportError",
        "ImportWarning",
        "IndentationError",
        "IndexError",
        "InterruptedError",
        "IsADirectoryError",
        "KeyError",
        "KeyboardInterrupt",
        "LookupError",
        "MemoryError",
        "ModuleNotFoundError",
        "NameError",
        "None",
        "NotADirectoryError",
        "NotImplemented",
        "NotImplementedError",
        "OSError",
        "OverflowError",
        "PendingDeprecationWarning",
        "PermissionError",
        "ProcessLookupError",
        "RecursionError",
        "ReferenceError",
        "ResourceWarning",
        "RuntimeError",
        "RuntimeWarning",
        "StopAsyncIteration",
        "StopIteration",
        "SyntaxError",
        "SyntaxWarning",
        "SystemError",
        "SystemExit",
        "TabError",
        "TimeoutError",
        "True",
        "TypeError",
        "UnboundLocalError",
        "UnicodeDecodeError",
        "UnicodeEncodeError",
        "UnicodeError",
        "UnicodeTranslateError",
        "UnicodeWarning",
        "UserWarning",
        "ValueError",
        "Warning",
        "ZeroDivisionError",
        "__annotations__",
        "__builtins__",
        "__class__",
        "__debug__",
        "__dict__",
        "__doc__",
        "__file__",
        "__import__",
        "__loader__",
        "__module__",
        "__name__",
        "__package__",
        "__path__",
        "__qualname__",
        "__spec__",
        "abs",
        "aiter",
        "all",
        "anext",
        "any",
        "ascii",
        "bin",
        "bool",
        "breakpoint",
        "bytearray",
        "bytes",
        "callable",
        "chr",
        "classmethod",
        "compile",
        "complex",
        "copyright",
        "credits",
        "delattr",
        "dict",
        "dir",
        "divmod",
        "enumerate",
        "eval",
        "exec",
        "exit",
        "filter",
        "float",
        "format",
        "frozenset",
        "getattr",
        "globals",
        "hasattr",
        "hash",
        "help",
        "hex",
        "id",
        "input",
        "int",
        "isinstance",
        "issubclass",
        "iter",
        "len",
        "license",
        "list",
        "locals",
        "map",
        "max",
        "memoryview",
        "min",
        "next",
        "object",
        "oct",
        "open",
        "ord",
        "pow",
        "print",
        "property",
        "quit",
        "range",
        "repr",
        "reversed",
        "round",
        "set",
        "setattr",
        "slice",
        "sorted",
        "staticmethod",
        "str",
        "sum",
        "super",
        "tuple",
        "type",
        "vars",
        "zip",
    ];
    BUILTINS.binary_search(&name).is_ok()
}

#[cfg(test)]
mod tests {
    use super::is_builtin;

    #[test]
    fn builtins_are_sorted_for_binary_search() {
        for name in [
            "ArithmeticError",
            "Exception",
            "__name__",
            "abs",
            "len",
            "zip",
            "True",
        ] {
            assert!(is_builtin(name), "{name}");
        }
        assert!(!is_builtin("numpy"));
    }
}
