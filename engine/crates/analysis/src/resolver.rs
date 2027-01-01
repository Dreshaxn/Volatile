use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use crate::incremental::IncrementalProject;
use crate::model::{
    AnalysisDiagnostic, AttributeFact, BindingAction, DependencyEdge, DependencyReference,
    DiagnosticKind, FileAnalysis, ImportBinding, ReferenceUsage, ResolvedProject, Symbol, SymbolId,
    SymbolKind, SymbolReference,
};
use crate::parser::is_source_file;

pub struct ReferenceResolver {
    source_roots: Vec<PathBuf>,
}

impl ReferenceResolver {
    pub fn new(source_roots: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            source_roots: source_roots.into_iter().collect(),
        }
    }

    /// Resolves a complete project once. Callers that edit files keep an `IncrementalProject`.
    pub fn resolve(&self, files: impl IntoIterator<Item = FileAnalysis>) -> ResolvedProject {
        let mut project = IncrementalProject::new(self.source_roots.iter().cloned());
        project.update(files, []);
        project.into_project()
    }
}

impl Default for ReferenceResolver {
    fn default() -> Self {
        Self::new([PathBuf::new()])
    }
}

pub(crate) fn normalize_source_root(root: PathBuf) -> PathBuf {
    root.components()
        .filter_map(|component| match component {
            std::path::Component::Normal(value) => Some(value),
            _ => None,
        })
        .collect()
}

/// The names one file brings into scope, indexed so that resolving a reference never scans them.
struct FileScope<'file> {
    imports: HashMap<&'file str, &'file ImportBinding>,
    bindings: HashMap<(&'file SymbolId, &'file str), Vec<(usize, &'file BindingAction)>>,
    attributes: HashMap<(&'file SymbolId, &'file str), Vec<&'file AttributeFact>>,
}

impl<'file> FileScope<'file> {
    fn new(
        imports: &'file [ImportBinding],
        binding_facts: &'file [crate::model::BindingFact],
        attribute_facts: &'file [AttributeFact],
    ) -> Self {
        let mut latest_imports = HashMap::<&str, &ImportBinding>::new();
        for binding in imports.iter().filter(|binding| !binding.is_wildcard) {
            let latest = latest_imports.entry(&binding.local_name).or_insert(binding);
            if binding.byte_range.start >= latest.byte_range.start {
                *latest = binding;
            }
        }
        let mut bindings = HashMap::<_, Vec<_>>::new();
        for fact in binding_facts {
            bindings
                .entry((&fact.scope, fact.local_name.as_str()))
                .or_default()
                .push((fact.byte_offset, &fact.action));
        }
        let mut attributes = HashMap::<_, Vec<_>>::new();
        for fact in attribute_facts {
            attributes
                .entry((&fact.class, fact.attribute.as_str()))
                .or_default()
                .push(fact);
        }
        Self {
            imports: latest_imports,
            bindings,
            attributes,
        }
    }

    /// The last binding of a local name before `before`, in source order.
    fn local_binding(
        &self,
        scope: &'file SymbolId,
        name: &'file str,
        before: usize,
    ) -> Option<&'file BindingAction> {
        self.bindings
            .get(&(scope, name))?
            .iter()
            .filter(|(offset, _)| *offset < before)
            .max_by_key(|(offset, _)| *offset)
            .map(|(_, action)| *action)
    }
}

/// What resolving one file found out.
#[derive(Default)]
pub(crate) struct FileResolution {
    /// Outgoing dependencies in id order.
    pub(crate) edges: Vec<DependencyEdge>,
    pub(crate) diagnostics: Vec<AnalysisDiagnostic>,
    /// Every module whose appearance, removal, symbols or imports can change the result.
    pub(crate) modules_read: BTreeSet<String>,
}

/// What a name in a module stands for.
#[derive(Clone, PartialEq, Eq)]
enum Export {
    Symbol(SymbolId),
    Module(String),
}

#[derive(Clone)]
enum ExportLookup {
    Found(Export),
    /// The module has no definition or import of that name.
    Missing,
    /// The name leads out of the repository.
    Outside,
    /// More than one thing in the repository can be meant.
    Ambiguous,
}

/// The answers of one search. A name that is still being looked for counts as missing, which ends
/// modules that import from each other.
type ExportAnswers<'index> = HashMap<(&'index Path, &'index str), ExportLookup>;

/// Real packages pass a name on a few times. The limit stops a repository made of nothing but
/// wildcard imports from using up the time and the stack.
const MAX_EXPORT_STEPS: usize = 256;

pub(crate) struct ProjectIndex {
    source_roots: Vec<PathBuf>,
    parents: HashMap<SymbolId, Option<SymbolId>>,
    by_file_qualified: HashMap<PathBuf, HashMap<String, Vec<SymbolId>>>,
    by_file_name: HashMap<PathBuf, HashMap<String, Vec<SymbolId>>>,
    module_files: HashMap<String, Vec<PathBuf>>,
    modules_by_file: HashMap<PathBuf, Vec<String>>,
    /// The imports through which a file passes on names that it does not define, in source order.
    module_imports: HashMap<PathBuf, Vec<ImportBinding>>,
}

impl ProjectIndex {
    pub(crate) fn new(source_roots: impl IntoIterator<Item = PathBuf>) -> Self {
        let mut source_roots = source_roots
            .into_iter()
            .map(normalize_source_root)
            .collect::<Vec<_>>();
        if source_roots.is_empty() {
            source_roots.push(PathBuf::new());
        }
        Self {
            source_roots,
            parents: HashMap::new(),
            by_file_qualified: HashMap::new(),
            by_file_name: HashMap::new(),
            module_files: HashMap::new(),
            modules_by_file: HashMap::new(),
            module_imports: HashMap::new(),
        }
    }

    pub(crate) fn insert_file(&mut self, file: &FileAnalysis) {
        let path = &file.relative_path;
        let mut qualified = HashMap::<String, Vec<SymbolId>>::new();
        let mut names = HashMap::<String, Vec<SymbolId>>::new();
        for symbol in &file.symbols {
            self.parents
                .insert(symbol.id.clone(), symbol.parent.clone());
            qualified
                .entry(symbol.qualified_name.clone())
                .or_default()
                .push(symbol.id.clone());
            names
                .entry(symbol.name.clone())
                .or_default()
                .push(symbol.id.clone());
        }
        self.by_file_qualified.insert(path.clone(), qualified);
        self.by_file_name.insert(path.clone(), names);
        self.module_imports
            .insert(path.clone(), module_imports(file).cloned().collect());

        let mut modules = Vec::new();
        for source_root in &self.source_roots {
            if let Some(module) = module_name(path, source_root)
                && !modules.contains(&module)
            {
                let paths = self.module_files.entry(module.clone()).or_default();
                if let Err(position) = paths.binary_search(path) {
                    paths.insert(position, path.clone());
                }
                modules.push(module);
            }
        }
        if !modules.is_empty() {
            self.modules_by_file.insert(path.clone(), modules);
        }
    }

    pub(crate) fn remove_file(&mut self, file: &FileAnalysis) {
        let path = &file.relative_path;
        for symbol in &file.symbols {
            self.parents.remove(&symbol.id);
        }
        self.by_file_qualified.remove(path);
        self.by_file_name.remove(path);
        self.module_imports.remove(path);
        for module in self.modules_by_file.remove(path).unwrap_or_default() {
            if let Some(paths) = self.module_files.get_mut(&module) {
                paths.retain(|candidate| candidate != path);
                if paths.is_empty() {
                    self.module_files.remove(&module);
                }
            }
        }
    }

    pub(crate) fn modules(&self, path: &Path) -> &[String] {
        self.modules_by_file.get(path).map_or(&[], Vec::as_slice)
    }

    /// The analyzed file for an absolute module name, unless source roots make it ambiguous.
    pub(crate) fn module_file(&self, module: &str) -> Option<&Path> {
        match self.module_files.get(module)?.as_slice() {
            [path] => Some(path),
            _ => None,
        }
    }

    /// The modules that the imports of a file name directly.
    fn imported_modules(&self, file: &FileAnalysis) -> BTreeSet<String> {
        let mut modules = BTreeSet::new();
        for binding in &file.imports {
            let Some(base) = self.imported_module_name(&file.relative_path, binding) else {
                continue;
            };
            if let Some(name) = &binding.imported_name {
                modules.insert(submodule(&base, name));
            }
            modules.insert(base);
        }
        modules
    }

    /// Resolves every reference of one file in place.
    pub(crate) fn resolve_file(&self, file: &mut FileAnalysis) -> FileResolution {
        let mut resolution = FileResolution {
            modules_read: self.imported_modules(file),
            ..FileResolution::default()
        };
        let FileAnalysis {
            relative_path,
            symbols,
            imports,
            binding_facts,
            attribute_facts,
            ..
        } = file;
        let scope = FileScope::new(imports, binding_facts, attribute_facts);
        let mut dependencies = BTreeMap::<(SymbolId, SymbolId), Vec<DependencyReference>>::new();
        for symbol in symbols {
            let Symbol {
                id,
                receiver,
                references,
                ..
            } = symbol;
            for reference in references {
                // An earlier resolution may have turned this call into a constructor call.
                if reference.usage == ReferenceUsage::ConstructorCall {
                    reference.usage = if reference.access_path.len() > 1 {
                        ReferenceUsage::MethodCall
                    } else {
                        ReferenceUsage::Call
                    };
                }
                reference.resolved_target = self.resolve_reference(
                    relative_path,
                    id,
                    receiver.as_deref(),
                    reference,
                    &scope,
                    &mut resolution,
                );
                if let Some(target) = &reference.resolved_target {
                    if matches!(
                        reference.usage,
                        ReferenceUsage::Call | ReferenceUsage::MethodCall
                    ) && target.kind == SymbolKind::Class
                    {
                        reference.usage = ReferenceUsage::ConstructorCall;
                    }
                    dependencies
                        .entry((id.clone(), target.clone()))
                        .or_default()
                        .push(DependencyReference {
                            usage: reference.usage,
                            byte_range: reference.byte_range.clone(),
                        });
                }
            }
        }
        resolution.edges = dependencies
            .into_iter()
            .map(|((source, target), references)| DependencyEdge {
                source,
                target,
                references,
            })
            .collect();
        resolution
    }

    fn resolve_reference(
        &self,
        current_path: &Path,
        source_id: &SymbolId,
        receiver: Option<&str>,
        reference: &SymbolReference,
        file: &FileScope<'_>,
        resolution: &mut FileResolution,
    ) -> Option<SymbolId> {
        if reference.access_path.is_empty() {
            return None;
        }

        if reference.access_path.len() == 1 {
            if file
                .local_binding(
                    source_id,
                    &reference.access_path[0],
                    reference.byte_range.start,
                )
                .is_some()
            {
                return None;
            }
            return self.resolve_single_name(
                current_path,
                source_id,
                &reference.access_path[0],
                file,
                resolution,
            );
        }

        let first = &reference.access_path[0];
        let remainder = &reference.access_path[1..];

        if receiver == Some(first.as_str()) {
            let class = self.parents.get(source_id)?.as_ref()?;
            let member = self.lookup_member(class, remainder).or_else(|| {
                let (attribute, member) = remainder.split_first()?;
                if member.is_empty() {
                    return None;
                }
                let class = self.resolve_attribute_type(
                    current_path,
                    source_id,
                    class,
                    attribute,
                    file,
                    resolution,
                )?;
                self.lookup_member(&class, member)
            });
            // A receiver can also be annotated with a class that has more members than its own.
            if member.is_some() {
                return member;
            }
        }

        let local_binding = file.local_binding(source_id, first, reference.byte_range.start);
        if local_binding.is_none() {
            if let Some(target) =
                self.resolve_module_access(current_path, &reference.access_path, file, resolution)
            {
                return Some(target);
            }

            if let Some(base) =
                self.resolve_single_name(current_path, source_id, first, file, resolution)
                && base.kind == SymbolKind::Class
            {
                return self.lookup_member(&base, remainder);
            }
        }

        if let Some(BindingAction::BindType(type_path)) = local_binding
            && let Some(base) =
                self.resolve_type_path(current_path, source_id, type_path, file, resolution)
            && base.kind == SymbolKind::Class
        {
            return self.lookup_member(&base, remainder);
        }

        None
    }

    fn resolve_type_path(
        &self,
        current_path: &Path,
        source_id: &SymbolId,
        access_path: &[String],
        file: &FileScope<'_>,
        resolution: &mut FileResolution,
    ) -> Option<SymbolId> {
        match access_path {
            [] => None,
            [name] => self.resolve_single_name(current_path, source_id, name, file, resolution),
            _ => self
                .resolve_module_access(current_path, access_path, file, resolution)
                .or_else(|| {
                    let base = self.resolve_single_name(
                        current_path,
                        source_id,
                        &access_path[0],
                        file,
                        resolution,
                    )?;
                    (base.kind == SymbolKind::Class)
                        .then(|| self.lookup_member(&base, &access_path[1..]))?
                }),
        }
    }

    fn resolve_single_name(
        &self,
        current_path: &Path,
        source_id: &SymbolId,
        name: &str,
        file: &FileScope<'_>,
        resolution: &mut FileResolution,
    ) -> Option<SymbolId> {
        if source_id.qualified_name == name {
            return Some(source_id.clone());
        }

        if let Some(nested) = self.resolve_lexical_child(current_path, source_id, name) {
            return Some(nested);
        }

        if let Some(top_level) = self.lookup_qualified(current_path, name) {
            return Some(top_level);
        }

        let binding = file.imports.get(name)?;
        self.resolve_import_symbol(current_path, binding, resolution)
    }

    fn resolve_lexical_child(
        &self,
        current_path: &Path,
        source_id: &SymbolId,
        name: &str,
    ) -> Option<SymbolId> {
        let mut scope = Some(source_id.clone());
        while let Some(scope_id) = scope {
            let qualified = format!("{}.{}", scope_id.qualified_name, name);
            if let Some(target) = self.lookup_qualified(current_path, &qualified) {
                return Some(target);
            }
            scope = self
                .parents
                .get(&scope_id)?
                .as_ref()
                .filter(|parent| parent.kind != SymbolKind::Class)
                .cloned();
        }
        None
    }

    fn resolve_module_access(
        &self,
        current_path: &Path,
        access_path: &[String],
        file: &FileScope<'_>,
        resolution: &mut FileResolution,
    ) -> Option<SymbolId> {
        let binding = file.imports.get(access_path[0].as_str())?;
        let base_module = self.imported_module_name(current_path, binding)?;
        let target_module = match &binding.imported_name {
            Some(name) => {
                let module = submodule(&base_module, name);
                if self.module_files.contains_key(&module) {
                    module
                } else if let Some(Export::Module(module)) =
                    self.exported(&base_module, name, resolution)
                {
                    module
                } else {
                    // `from library import Store` binds a member of the module. Reading
                    // `Store.load` as a module access would find an unrelated top-level `load`.
                    return None;
                }
            }
            None => base_module,
        };
        let module_components = target_module.split('.').collect::<Vec<_>>();
        let consumed = if binding.imported_name.is_none()
            && binding.local_name == module_components.first().copied().unwrap_or_default()
            && access_path
                .iter()
                .map(String::as_str)
                .zip(&module_components)
                .all(|(left, right)| left == *right)
            && access_path.len() >= module_components.len()
        {
            module_components.len()
        } else {
            1
        };
        let symbol_path = &access_path[consumed..];
        if symbol_path.is_empty() {
            return None;
        }
        let module_file =
            self.unique_module_file(&target_module, current_path, binding, resolution)?;
        self.lookup_qualified(&module_file, &symbol_path.join("."))
            .or_else(|| {
                // After `import a.b`, `a.name` says nothing about the members of `a.b`.
                let is_module_named = consumed == module_components.len()
                    || binding.imported_name.is_some()
                    || binding.local_name != module_components[0];
                is_module_named
                    .then(|| self.resolve_export_path(&target_module, symbol_path, resolution))?
            })
    }

    fn resolve_import_symbol(
        &self,
        current_path: &Path,
        binding: &ImportBinding,
        resolution: &mut FileResolution,
    ) -> Option<SymbolId> {
        let imported_name = binding.imported_name.as_deref()?;
        let module = self.imported_module_name(current_path, binding)?;
        if self
            .unique_module_file(&module, current_path, binding, resolution)
            .is_some()
            && let Some(Export::Symbol(symbol)) = self.exported(&module, imported_name, resolution)
        {
            return Some(symbol);
        }

        let submodule = submodule(&module, imported_name);
        let submodule_file =
            self.unique_module_file(&submodule, current_path, binding, resolution)?;
        self.lookup_qualified(&submodule_file, imported_name)
            .or_else(|| {
                self.by_file_name
                    .get(&submodule_file)?
                    .get(imported_name)
                    .and_then(|matches| unique(matches))
            })
    }

    pub(crate) fn imported_module_name(
        &self,
        current_path: &Path,
        binding: &ImportBinding,
    ) -> Option<String> {
        if binding.relative_level == 0 {
            return Some(binding.module.clone());
        }

        let current_module = self.modules_by_file.get(current_path)?.first()?;
        let mut package = current_module
            .split('.')
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if current_path.file_name().and_then(|name| name.to_str()) != Some("__init__.py") {
            package.pop();
        }
        for _ in 1..binding.relative_level {
            package.pop()?;
        }
        if !binding.module.is_empty() {
            package.extend(binding.module.split('.').map(str::to_owned));
        }
        Some(package.join("."))
    }

    fn unique_module_file(
        &self,
        module: &str,
        current_path: &Path,
        binding: &ImportBinding,
        resolution: &mut FileResolution,
    ) -> Option<PathBuf> {
        let paths = self.module_files.get(module)?;
        match paths.as_slice() {
            [path] => Some(path.clone()),
            [] => None,
            _ => {
                resolution.diagnostics.push(AnalysisDiagnostic {
                    kind: DiagnosticKind::AmbiguousModule,
                    message: format!(
                        "{} imports module '{module}', which matches multiple analyzed files",
                        current_path.display()
                    ),
                    byte_range: binding.byte_range.clone(),
                    line_range: 0..0,
                });
                None
            }
        }
    }

    /// The class of `self.attribute`, when every assignment in the class agrees on one.
    fn resolve_attribute_type(
        &self,
        current_path: &Path,
        source_id: &SymbolId,
        class: &SymbolId,
        attribute: &str,
        file: &FileScope<'_>,
        resolution: &mut FileResolution,
    ) -> Option<SymbolId> {
        let mut resolved: Option<SymbolId> = None;
        for fact in file.attributes.get(&(class, attribute))? {
            let target = self.resolve_type_path(
                current_path,
                source_id,
                fact.type_path.as_ref()?,
                file,
                resolution,
            )?;
            if target.kind != SymbolKind::Class
                || resolved.as_ref().is_some_and(|other| *other != target)
            {
                return None;
            }
            resolved = Some(target);
        }
        resolved
    }

    fn lookup_qualified(&self, path: &Path, qualified_name: &str) -> Option<SymbolId> {
        unique(self.by_file_qualified.get(path)?.get(qualified_name)?)
    }

    fn lookup_member(&self, class: &SymbolId, member: &[String]) -> Option<SymbolId> {
        self.lookup_qualified(
            &class.relative_path,
            &format!("{}.{}", class.qualified_name, member.join(".")),
        )
    }

    /// Finds what `name` stands for in a module, also when the module only passes it on.
    fn exported<'index>(
        &'index self,
        module: &str,
        name: &'index str,
        resolution: &mut FileResolution,
    ) -> Option<Export> {
        match self.find_export(module, name, &mut HashMap::new(), resolution) {
            ExportLookup::Found(export) => Some(export),
            ExportLookup::Missing | ExportLookup::Outside | ExportLookup::Ambiguous => None,
        }
    }

    fn find_export<'index>(
        &'index self,
        module: &str,
        name: &'index str,
        answers: &mut ExportAnswers<'index>,
        resolution: &mut FileResolution,
    ) -> ExportLookup {
        resolution.modules_read.insert(module.to_owned());
        let files = self.module_files.get(module).map(Vec::as_slice);
        let path = match files.unwrap_or_default() {
            [path] => path.as_path(),
            [] => return ExportLookup::Outside,
            _ => return ExportLookup::Ambiguous,
        };
        if let Some(answer) = answers.get(&(path, name)) {
            return answer.clone();
        }
        if answers.len() >= MAX_EXPORT_STEPS {
            return ExportLookup::Ambiguous;
        }
        answers.insert((path, name), ExportLookup::Missing);
        let answer = match self.lookup_qualified(path, name) {
            Some(symbol) => ExportLookup::Found(Export::Symbol(symbol)),
            None => self.find_import(path, name, answers, resolution),
        };
        answers.insert((path, name), answer.clone());
        answer
    }

    /// Finds what a name stands for that a module imports. The last import wins, as it does when
    /// the module runs, except that imports in branches are alternatives. They have to agree, and
    /// those from outside the repository do not count against one that is known.
    fn find_import<'index>(
        &'index self,
        path: &'index Path,
        name: &'index str,
        answers: &mut ExportAnswers<'index>,
        resolution: &mut FileResolution,
    ) -> ExportLookup {
        let mut found: Option<Export> = None;
        let mut leads_outside = false;
        // A wildcard import from outside the repository could bind any name. After that, no other
        // wildcard can prove anything, but an import that spells out the name is still trusted.
        let mut trusts_wildcards = !name.starts_with('_');
        for binding in self.module_imports.get(path).into_iter().flatten().rev() {
            let lookup = if !binding.is_wildcard {
                if binding.local_name != name {
                    continue;
                }
                self.follow_import(path, binding, answers, resolution)
            } else if trusts_wildcards {
                let base = self.imported_module_name(path, binding);
                base.map_or(ExportLookup::Outside, |base| {
                    self.find_export(&base, name, answers, resolution)
                })
            } else {
                continue;
            };
            let binds_name = match lookup {
                ExportLookup::Found(export) => {
                    if found.as_ref().is_some_and(|other| *other != export) {
                        return ExportLookup::Ambiguous;
                    }
                    found = Some(export);
                    true
                }
                ExportLookup::Missing => false,
                ExportLookup::Ambiguous => return ExportLookup::Ambiguous,
                ExportLookup::Outside => {
                    leads_outside = true;
                    trusts_wildcards &= !binding.is_wildcard;
                    !binding.is_wildcard
                }
            };
            if binds_name && !binding.is_conditional {
                break;
            }
        }
        match found {
            Some(export) => ExportLookup::Found(export),
            None if leads_outside => ExportLookup::Outside,
            None => ExportLookup::Missing,
        }
    }

    /// Finds what the import of one name refers to.
    fn follow_import<'index>(
        &'index self,
        path: &Path,
        binding: &'index ImportBinding,
        answers: &mut ExportAnswers<'index>,
        resolution: &mut FileResolution,
    ) -> ExportLookup {
        let Some(base) = self.imported_module_name(path, binding) else {
            return ExportLookup::Outside;
        };
        let module = match &binding.imported_name {
            Some(name) => {
                let found = self.find_export(&base, name, answers, resolution);
                if matches!(found, ExportLookup::Found(_) | ExportLookup::Ambiguous) {
                    return found;
                }
                submodule(&base, name)
            }
            // `import a.b` binds `a`, unlike `import a.b as c`.
            None => match base.split_once('.') {
                Some((first, _)) if first == binding.local_name => first.to_owned(),
                _ => base,
            },
        };
        resolution.modules_read.insert(module.clone());
        match self.module_files.get(&module).map_or(0, Vec::len) {
            0 => ExportLookup::Outside,
            1 => ExportLookup::Found(Export::Module(module)),
            _ => ExportLookup::Ambiguous,
        }
    }

    /// Follows names from a module through what it passes on, up to a definition.
    fn resolve_export_path(
        &self,
        module: &str,
        access_path: &[String],
        resolution: &mut FileResolution,
    ) -> Option<SymbolId> {
        let mut module = module.to_owned();
        let mut remainder = access_path;
        while let Some((name, rest)) = remainder.split_first() {
            match self.exported(&module, name, resolution)? {
                Export::Symbol(symbol) if rest.is_empty() => return Some(symbol),
                Export::Symbol(symbol) => return self.lookup_member(&symbol, rest),
                Export::Module(next) => module = next,
            }
            remainder = rest;
        }
        None
    }
}

/// The imports that bind names in the module itself and not only in one of its functions.
pub(crate) fn module_imports(file: &FileAnalysis) -> impl Iterator<Item = &ImportBinding> {
    file.imports
        .iter()
        .filter(|binding| binding.is_module_level)
}

fn submodule(module: &str, name: &str) -> String {
    if module.is_empty() {
        name.to_owned()
    } else {
        format!("{module}.{name}")
    }
}

fn unique(values: &[SymbolId]) -> Option<SymbolId> {
    match values {
        [value] => Some(value.clone()),
        _ => None,
    }
}

fn module_name(path: &Path, source_root: &Path) -> Option<String> {
    let relative = if source_root.as_os_str().is_empty() {
        path
    } else {
        path.strip_prefix(source_root).ok()?
    };
    if !is_source_file(relative) {
        return None;
    }

    let mut parts = relative
        .components()
        .filter_map(|component| component.as_os_str().to_str().map(str::to_owned))
        .collect::<Vec<_>>();
    parts.pop()?;
    let stem = relative.file_stem()?.to_str()?;
    if stem != "__init__" {
        parts.push(stem.to_owned());
    }
    (!parts.is_empty()).then(|| parts.join("."))
}
