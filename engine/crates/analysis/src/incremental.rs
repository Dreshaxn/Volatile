/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

//! A resolved project that stays resolved while files change.
//!
//! A `SymbolId` holds no source location, so editing a body never invalidates another file. Only a
//! change to the symbols a module defines, to the imports through which it passes on names, or to
//! the module itself reaches the files that read it. Those are the files that import it, and those
//! that got a name through it from another module. That keeps an ordinary edit proportional to one
//! file instead of the whole project.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::thread;

use crate::model::{AnalysisDiagnostic, FileAnalysis, ImportBinding, ResolvedProject, SymbolId};
use crate::resolver::{FileResolution, ProjectIndex, module_imports};

/// Below this many files, starting threads costs more than it saves.
const PARALLEL_THRESHOLD: usize = 64;

/// How much work one update caused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdateSummary {
    pub changed_files: usize,
    pub resolved_files: usize,
}

pub struct IncrementalProject {
    project: ResolvedProject,
    index: ProjectIndex,
    diagnostics: BTreeMap<PathBuf, Vec<AnalysisDiagnostic>>,
    /// Modules that resolving each file looked at, and the reverse map that finds who to resolve
    /// again.
    modules_read: HashMap<PathBuf, BTreeSet<String>>,
    readers: HashMap<String, BTreeSet<PathBuf>>,
}

impl IncrementalProject {
    pub fn new(source_roots: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            project: ResolvedProject {
                files: BTreeMap::new(),
                dependencies: Vec::new(),
                diagnostics: Vec::new(),
            },
            index: ProjectIndex::new(source_roots),
            diagnostics: BTreeMap::new(),
            modules_read: HashMap::new(),
            readers: HashMap::new(),
        }
    }

    pub fn project(&self) -> &ResolvedProject {
        &self.project
    }

    pub fn into_project(self) -> ResolvedProject {
        self.project
    }

    /// The analyzed file that defines an absolute module name.
    pub fn module_file(&self, module: &str) -> Option<&Path> {
        self.index.module_file(module)
    }

    /// The module names of an analyzed file, one for each source root that contains it.
    pub fn modules(&self, path: &Path) -> &[String] {
        self.index.modules(path)
    }

    /// The absolute module that an import statement in `path` names, before its imported member.
    pub fn imported_module(&self, path: &Path, binding: &ImportBinding) -> Option<String> {
        self.index.imported_module_name(path, binding)
    }

    /// Replaces `changed` files, forgets `removed` ones, and resolves whatever that affects.
    pub fn update(
        &mut self,
        changed: impl IntoIterator<Item = FileAnalysis>,
        removed: impl IntoIterator<Item = PathBuf>,
    ) -> UpdateSummary {
        let changed = changed
            .into_iter()
            .map(|file| (file.relative_path.clone(), file))
            .collect::<BTreeMap<_, _>>();
        let removed = removed
            .into_iter()
            .filter(|path| !changed.contains_key(path))
            .collect::<BTreeSet<_>>();
        let changed_files = changed.len() + removed.len();

        // Modules whose readers may now resolve differently.
        let mut affected_modules = BTreeSet::<String>::new();
        let mut stale = BTreeSet::<PathBuf>::new();
        for path in &removed {
            affected_modules.extend(self.index.modules(path).iter().cloned());
            if self.remove_file(path).is_some() {
                stale.insert(path.clone());
            }
        }
        for (path, file) in changed {
            let previous = self.remove_file(&path);
            self.index.insert_file(&file);
            let keeps_surface = previous
                .as_ref()
                .is_some_and(|previous| surface(previous) == surface(&file));
            if !keeps_surface {
                affected_modules.extend(self.index.modules(&path).iter().cloned());
            }
            self.project.files.insert(path.clone(), file);
            stale.insert(path);
        }
        for module in &affected_modules {
            if let Some(readers) = self.readers.get(module) {
                stale.extend(readers.iter().cloned());
            }
        }

        if stale.is_empty() {
            return UpdateSummary {
                changed_files,
                resolved_files: 0,
            };
        }

        let files = stale
            .iter()
            .filter_map(|path| self.project.files.remove(path))
            .collect::<Vec<_>>();
        let resolved_files = files.len();
        // Edges are sorted by source path, so each file owns one contiguous run.
        self.project
            .dependencies
            .retain(|edge| !stale.contains(&edge.source.relative_path));
        for path in &stale {
            self.diagnostics.remove(path);
            self.forget_modules_read(path);
        }
        for (file, resolution) in self.resolve_files(files) {
            let path = &file.relative_path;
            self.project.dependencies.extend(resolution.edges);
            if !resolution.diagnostics.is_empty() {
                self.diagnostics
                    .insert(path.clone(), resolution.diagnostics);
            }
            for module in &resolution.modules_read {
                self.readers
                    .entry(module.clone())
                    .or_default()
                    .insert(path.clone());
            }
            self.modules_read
                .insert(path.clone(), resolution.modules_read);
            self.project.files.insert(path.clone(), file);
        }
        self.project.dependencies.sort_by(|left, right| {
            (&left.source, &left.target).cmp(&(&right.source, &right.target))
        });
        self.project.diagnostics = self.diagnostics.values().flatten().cloned().collect();

        UpdateSummary {
            changed_files,
            resolved_files,
        }
    }

    fn remove_file(&mut self, path: &Path) -> Option<FileAnalysis> {
        let file = self.project.files.remove(path)?;
        self.index.remove_file(&file);
        Some(file)
    }

    fn forget_modules_read(&mut self, path: &Path) {
        for module in self.modules_read.remove(path).unwrap_or_default() {
            if let Some(readers) = self.readers.get_mut(&module) {
                readers.remove(path);
                if readers.is_empty() {
                    self.readers.remove(&module);
                }
            }
        }
    }

    fn resolve_files(&self, mut files: Vec<FileAnalysis>) -> Vec<(FileAnalysis, FileResolution)> {
        let resolve = |mut file: FileAnalysis| {
            let resolution = self.index.resolve_file(&mut file);
            (file, resolution)
        };
        let workers = thread::available_parallelism().map_or(1, |count| count.get().min(8));
        if files.len() < PARALLEL_THRESHOLD || workers == 1 {
            return files.into_iter().map(resolve).collect();
        }
        let size = files.len().div_ceil(workers);
        let mut chunks = Vec::new();
        while !files.is_empty() {
            chunks.push(files.split_off(files.len().saturating_sub(size)));
        }
        thread::scope(|scope| {
            let handles = chunks
                .into_iter()
                .map(|chunk| {
                    scope.spawn(move || chunk.into_iter().map(resolve).collect::<Vec<_>>())
                })
                .collect::<Vec<_>>();
            handles
                .into_iter()
                .flat_map(|handle| handle.join().expect("reference resolution panicked"))
                .collect()
        })
    }
}

/// The part of a file that other files can resolve to, or through.
fn surface(file: &FileAnalysis) -> (BTreeSet<&SymbolId>, Vec<ImportBinding>) {
    // Where an import is written does not matter, only what it binds and in which order.
    let imports = module_imports(file).map(|binding| ImportBinding {
        byte_range: 0..0,
        ..binding.clone()
    });
    (
        file.symbols.iter().map(|symbol| &symbol.id).collect(),
        imports.collect(),
    )
}
