use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use crate::incremental::IncrementalProject;
use crate::model::{
    AnalysisDiagnostic, AttributeFact, BindingAction, DependencyEdge, DependencyReference,
    DiagnosticKind, FileAnalysis, ImportBinding, ReferenceUsage, ResolvedProject, SymbolId,
    SymbolKind, SymbolReference,
};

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

pub(crate) struct ProjectIndex {
    source_roots: Vec<PathBuf>,
    parents: HashMap<SymbolId, Option<SymbolId>>,
    by_file_qualified: HashMap<PathBuf, HashMap<String, Vec<SymbolId>>>,
    by_file_name: HashMap<PathBuf, HashMap<String, Vec<SymbolId>>>,
    module_files: HashMap<String, Vec<PathBuf>>,
    modules_by_file: HashMap<PathBuf, Vec<String>>,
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

    /// Every module whose appearance, removal or symbols can change how `file` resolves.
    pub(crate) fn modules_read_by(&self, file: &FileAnalysis) -> Vec<String> {
        let mut modules = Vec::new();
        for binding in &file.imports {
            let Some(base) = self.imported_module_name(&file.relative_path, binding) else {
                continue;
            };
            if let Some(name) = &binding.imported_name {
                modules.push(if base.is_empty() {
                    name.clone()
                } else {
                    format!("{base}.{name}")
                });
            }
            modules.push(base);
        }
        modules
    }

    /// Resolves every reference of one file in place and returns its outgoing edges in id order.
    pub(crate) fn resolve_file(
        &self,
        file: &mut FileAnalysis,
    ) -> (Vec<DependencyEdge>, Vec<AnalysisDiagnostic>) {
        let FileAnalysis {
            relative_path,
            symbols,
            imports,
            binding_facts,
            attribute_facts,
            ..
        } = file;
        let scope = FileScope::new(imports, binding_facts, attribute_facts);
        let mut diagnostics = Vec::new();
        let mut dependencies = BTreeMap::<(SymbolId, SymbolId), Vec<DependencyReference>>::new();
        for symbol in symbols {
            for reference in &mut symbol.references {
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
                    &symbol.id,
                    reference,
                    &scope,
                    &mut diagnostics,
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
                        .entry((symbol.id.clone(), target.clone()))
                        .or_default()
                        .push(DependencyReference {
                            usage: reference.usage,
                            byte_range: reference.byte_range.clone(),
                        });
                }
            }
        }
        let edges = dependencies
            .into_iter()
            .map(|((source, target), references)| DependencyEdge {
                source,
                target,
                references,
            })
            .collect();
        (edges, diagnostics)
    }

    fn resolve_reference(
        &self,
        current_path: &Path,
        source_id: &SymbolId,
        reference: &SymbolReference,
        file: &FileScope<'_>,
        diagnostics: &mut Vec<AnalysisDiagnostic>,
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
                diagnostics,
            );
        }

        let first = &reference.access_path[0];
        let remainder = &reference.access_path[1..];

        if first == "self" {
            let parent = self.parents.get(source_id)?.as_ref()?;
            if parent.kind != SymbolKind::Class {
                return None;
            }
            return self
                .lookup_qualified(
                    &parent.relative_path,
                    &format!("{}.{}", parent.qualified_name, remainder.join(".")),
                )
                .or_else(|| {
                    let (attribute, member) = remainder.split_first()?;
                    if member.is_empty() {
                        return None;
                    }
                    let class = self.resolve_attribute_type(
                        current_path,
                        source_id,
                        parent,
                        attribute,
                        file,
                        diagnostics,
                    )?;
                    self.lookup_qualified(
                        &class.relative_path,
                        &format!("{}.{}", class.qualified_name, member.join(".")),
                    )
                });
        }

        let local_binding = file.local_binding(source_id, first, reference.byte_range.start);
        if local_binding.is_none() {
            if let Some(target) =
                self.resolve_module_access(current_path, &reference.access_path, file, diagnostics)
            {
                return Some(target);
            }

            if let Some(base) =
                self.resolve_single_name(current_path, source_id, first, file, diagnostics)
                && base.kind == SymbolKind::Class
            {
                return self.lookup_qualified(
                    &base.relative_path,
                    &format!("{}.{}", base.qualified_name, remainder.join(".")),
                );
            }
        }

        if let Some(BindingAction::BindType(type_path)) = local_binding
            && let Some(base) =
                self.resolve_type_path(current_path, source_id, type_path, file, diagnostics)
            && base.kind == SymbolKind::Class
        {
            return self.lookup_qualified(
                &base.relative_path,
                &format!("{}.{}", base.qualified_name, remainder.join(".")),
            );
        }

        None
    }

    fn resolve_type_path(
        &self,
        current_path: &Path,
        source_id: &SymbolId,
        access_path: &[String],
        file: &FileScope<'_>,
        diagnostics: &mut Vec<AnalysisDiagnostic>,
    ) -> Option<SymbolId> {
        match access_path {
            [] => None,
            [name] => self.resolve_single_name(current_path, source_id, name, file, diagnostics),
            _ => self
                .resolve_module_access(current_path, access_path, file, diagnostics)
                .or_else(|| {
                    let base = self.resolve_single_name(
                        current_path,
                        source_id,
                        &access_path[0],
                        file,
                        diagnostics,
                    )?;
                    (base.kind == SymbolKind::Class).then(|| {
                        self.lookup_qualified(
                            &base.relative_path,
                            &format!("{}.{}", base.qualified_name, access_path[1..].join(".")),
                        )
                    })?
                }),
        }
    }

    fn resolve_single_name(
        &self,
        current_path: &Path,
        source_id: &SymbolId,
        name: &str,
        file: &FileScope<'_>,
        diagnostics: &mut Vec<AnalysisDiagnostic>,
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
        self.resolve_import_symbol(current_path, binding, diagnostics)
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
        diagnostics: &mut Vec<AnalysisDiagnostic>,
    ) -> Option<SymbolId> {
        let binding = file.imports.get(access_path[0].as_str())?;
        let base_module = self.imported_module_name(current_path, binding)?;
        let imported_submodule = binding.imported_name.as_ref().map(|imported_name| {
            if base_module.is_empty() {
                imported_name.clone()
            } else {
                format!("{base_module}.{imported_name}")
            }
        });
        let target_module = match imported_submodule {
            // `from library import Store` binds a member of the module. Reading `Store.load` as a
            // module access would find an unrelated top-level `load`.
            Some(module) if !self.module_files.contains_key(&module) => return None,
            Some(module) => module,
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
            self.unique_module_file(&target_module, current_path, binding, diagnostics)?;
        self.lookup_qualified(&module_file, &symbol_path.join("."))
    }

    fn resolve_import_symbol(
        &self,
        current_path: &Path,
        binding: &ImportBinding,
        diagnostics: &mut Vec<AnalysisDiagnostic>,
    ) -> Option<SymbolId> {
        let imported_name = binding.imported_name.as_deref()?;
        let module = self.imported_module_name(current_path, binding)?;
        if let Some(module_file) =
            self.unique_module_file(&module, current_path, binding, diagnostics)
            && let Some(symbol) = self.lookup_qualified(&module_file, imported_name)
        {
            return Some(symbol);
        }

        let submodule = if module.is_empty() {
            imported_name.to_owned()
        } else {
            format!("{module}.{imported_name}")
        };
        let submodule_file =
            self.unique_module_file(&submodule, current_path, binding, diagnostics)?;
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
        diagnostics: &mut Vec<AnalysisDiagnostic>,
    ) -> Option<PathBuf> {
        let paths = self.module_files.get(module)?;
        match paths.as_slice() {
            [path] => Some(path.clone()),
            [] => None,
            _ => {
                diagnostics.push(AnalysisDiagnostic {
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
        diagnostics: &mut Vec<AnalysisDiagnostic>,
    ) -> Option<SymbolId> {
        let mut resolved: Option<SymbolId> = None;
        for fact in file.attributes.get(&(class, attribute))? {
            let target = self.resolve_type_path(
                current_path,
                source_id,
                fact.type_path.as_ref()?,
                file,
                diagnostics,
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
    if relative
        .extension()
        .and_then(|extension| extension.to_str())
        != Some("py")
    {
        return None;
    }

    let mut parts = relative
        .components()
        .filter_map(|component| component.as_os_str().to_str().map(str::to_owned))
        .collect::<Vec<_>>();
    let file = parts.pop()?;
    let stem = file.strip_suffix(".py")?;
    if stem != "__init__" {
        parts.push(stem.to_owned());
    }
    (!parts.is_empty()).then(|| parts.join("."))
}
