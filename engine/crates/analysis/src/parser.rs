use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use tree_sitter::{Node, Parser};

use crate::model::{
    AnalysisDiagnostic, AttributeFact, BindingAction, BindingFact, DecoratorInfo, DiagnosticKind,
    FastApiOperation, FileAnalysis, ImportBinding, ReferenceUsage, RouteInfo, ShadowedDefinition,
    Symbol, SymbolId, SymbolKind, SymbolReference,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParserError {
    LanguageError,
    InvalidRelativePath(PathBuf),
    ParsingFailed,
}

impl fmt::Display for ParserError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRelativePath(path) => {
                write!(
                    formatter,
                    "analysis path must be a normalized project-relative Python path: {}",
                    path.display()
                )
            }
            Self::ParsingFailed => formatter.write_str("Failed to produce a syntax tree"),
            Self::LanguageError => formatter.write_str("Parser initialization failed"),
        }
    }
}

impl Error for ParserError {}

pub struct PythonParser {
    parser: Parser,
}

impl PythonParser {
    pub fn new() -> Result<Self, ParserError> {
        let mut parser = Parser::new();
        let python_language = tree_sitter_python::LANGUAGE.into();
        parser
            .set_language(&python_language)
            .map_err(|_| ParserError::LanguageError)?;
        Ok(Self { parser })
    }

    pub fn analyze(
        &mut self,
        relative_path: impl AsRef<Path>,
        source: &str,
    ) -> Result<FileAnalysis, ParserError> {
        // validates a relative path and parses source code using treesitter
        let relative_path = validate_relative_path(relative_path.as_ref())?;
        let tree = self
            .parser
            .parse(source, None)
            .ok_or(ParserError::ParsingFailed)?;
        // sends parsed code off to finish analylizing, returning a FileAnalysis
        let mut analyzer: Analyzer<'_> = Analyzer::new(source, relative_path);
        analyzer.visit_children(tree.root_node(), VisitContext::Value);
        Ok(analyzer.finish())
    }
}

/// Whether a path names a file that can be analyzed, judging by its extension.
pub fn is_source_file(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "py")
}

/// The name that a method uses for its own object or class: `self`, `cls`, or whatever else its
/// first parameter is called. A static method has none.
///
/// `method` is a function in a class body, with or without its decorators.
pub fn receiver<'source>(method: Node<'_>, source: &'source str) -> Option<&'source str> {
    let mut cursor = method.walk();
    let is_static = method.named_children(&mut cursor).any(|child| {
        child.kind() == "decorator"
            && child.named_child(0).is_some_and(|decorator| {
                // Also `builtins.staticmethod` and the older `abc.abstractstaticmethod`.
                let name = source[decorator.byte_range()].rsplit('.').next();
                matches!(name, Some("staticmethod" | "abstractstaticmethod"))
            })
    });
    if is_static {
        return None;
    }
    let parameters = method
        .child_by_field_name("definition")
        .unwrap_or(method)
        .child_by_field_name("parameters")?;
    let mut cursor = parameters.walk();
    let first = parameters
        .named_children(&mut cursor)
        .find(|child| child.kind() != "comment")?;
    let name = match first.kind() {
        "identifier" => first,
        "typed_parameter" => first.named_child(0)?,
        _ => first.child_by_field_name("name")?,
    };
    // `*args` can hold the object, but it does not name it.
    (name.kind() == "identifier").then(|| &source[name.byte_range()])
}

fn validate_relative_path(path: &Path) -> Result<PathBuf, ParserError> {
    // Validates a relative Python file path and normalizes it by removing `.` components.
    // Rejects empty paths, absolute paths, non-Python files, and invalid path components.
    let is_valid_component =
        |component: Component<'_>| matches!(component, Component::Normal(_) | Component::CurDir);
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || !is_source_file(path)
        || !path.components().all(is_valid_component)
    {
        return Err(ParserError::InvalidRelativePath(path.to_path_buf()));
    }

    let normalized = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(value) => Some(value),
            _ => None,
        })
        .collect::<PathBuf>();
    Ok(normalized)
}

#[derive(Clone, Copy)]
enum VisitContext {
    Value,
    TypeAnnotation,
    BaseClass,
}

struct PendingDecorator<'tree> {
    info: DecoratorInfo,
    call: Option<PendingDecoratorCall<'tree>>,
}

struct PendingDecoratorCall<'tree> {
    access_path: Vec<String>,
    path: Option<String>,
    arguments: Vec<Node<'tree>>,
}

struct PendingParameter<'tree> {
    name: String,
    type_node: Option<Node<'tree>>,
    value_node: Option<Node<'tree>>,
    byte_offset: usize,
}

struct Analyzer<'source> {
    source: &'source str,
    relative_path: PathBuf,
    symbols: Vec<Symbol>,
    imports: Vec<ImportBinding>,
    diagnostics: Vec<AnalysisDiagnostic>,
    shadowed_definitions: Vec<ShadowedDefinition>,
    binding_facts: Vec<BindingFact>,
    attribute_facts: Vec<AttributeFact>,
    symbol_stack: Vec<usize>,
    local_bindings: HashMap<usize, HashSet<String>>,
    fastapi_constructors: HashSet<String>,
    fastapi_modules: HashSet<String>,
    fastapi_receivers: HashSet<String>,
}

impl<'source> Analyzer<'source> {
    fn new(source: &'source str, relative_path: PathBuf) -> Self {
        Self {
            source,
            relative_path,
            symbols: Vec::new(),
            imports: Vec::new(),
            diagnostics: Vec::new(),
            shadowed_definitions: Vec::new(),
            binding_facts: Vec::new(),
            attribute_facts: Vec::new(),
            symbol_stack: Vec::new(),
            local_bindings: HashMap::new(),
            fastapi_constructors: HashSet::new(),
            fastapi_modules: HashSet::new(),
            fastapi_receivers: HashSet::new(),
        }
    }

    fn finish(mut self) -> FileAnalysis {
        //remove early duplicate definitions of relative paths and qualified names from self.symbols
        let mut last_definition: HashMap<(PathBuf, String), usize> =
            HashMap::<(PathBuf, String), usize>::new();
        for (index, symbol) in self.symbols.iter().enumerate() {
            last_definition.insert(
                (
                    symbol.id.relative_path.clone(),
                    symbol.id.qualified_name.clone(),
                ),
                index,
            );
        }
        // create a new list of only active symbols predicated on the last_definition
        let mut active_symbols: Vec<Symbol> = Vec::with_capacity(last_definition.len());
        for (index, symbol) in self.symbols.into_iter().enumerate() {
            let symbol_key: (PathBuf, String) = (
                symbol.id.relative_path.clone(),
                symbol.id.qualified_name.clone(),
            );
            if last_definition.get(&symbol_key) == Some(&index) {
                active_symbols.push(symbol);
            } else {
                // create a diagnostic showing that there is later definition for self.symbol[index]
                let diagnostic = AnalysisDiagnostic {
                    kind: DiagnosticKind::ShadowedDefinition,
                    message: format!(
                        "{} is shadowed by a later definition",
                        symbol.id.qualified_name
                    ),
                    byte_range: symbol.byte_range.clone(),
                    line_range: symbol.line_range.clone(),
                };
                self.shadowed_definitions.push(ShadowedDefinition {
                    id: symbol.id,
                    byte_range: symbol.byte_range,
                    line_range: symbol.line_range,
                });
                self.diagnostics.push(diagnostic);
            }
        }

        FileAnalysis {
            relative_path: self.relative_path,
            symbols: active_symbols,
            imports: self.imports,
            diagnostics: self.diagnostics,
            shadowed_definitions: self.shadowed_definitions,
            binding_facts: self.binding_facts,
            attribute_facts: self.attribute_facts,
        }
    }

    fn visit_node(&mut self, node: Node<'_>, context: VisitContext) {
        self.record_syntax_diagnostic(node);

        match node.kind() {
            "decorated_definition" => self.visit_decorated_definition(node),
            "function_definition" => self.visit_function(node, node, Vec::new()),
            "class_definition" => self.visit_class(node, node, Vec::new()),
            "import_statement" | "import_from_statement" => self.visit_import(node),
            "assignment" | "annotated_assignment" => self.visit_assignment(node),
            "augmented_assignment" => self.visit_invalidating_assignment(node),
            "for_statement" => self.visit_for_statement(node),
            "call" => self.visit_call(node, context),
            "attribute" => self.visit_attribute(node, context),
            "identifier" => self.visit_identifier(node, context),
            _ => self.visit_children(node, context),
        }
    }

    fn visit_children(&mut self, node: Node<'_>, context: VisitContext) {
        for index in 0..node.child_count() {
            let Some(child) = node.child(index) else {
                continue;
            };
            if !child.is_named() {
                continue;
            }

            let field = node.field_name_for_child(index as u32);
            if field == Some("name")
                && matches!(
                    node.kind(),
                    "keyword_argument"
                        | "function_definition"
                        | "class_definition"
                        | "default_parameter"
                        | "typed_parameter"
                        | "typed_default_parameter"
                )
            {
                continue;
            }

            let child_context = match field {
                Some("type" | "return_type") => VisitContext::TypeAnnotation,
                Some("superclasses") => VisitContext::BaseClass,
                _ => context,
            };
            self.visit_node(child, child_context);
        }
    }

    fn visit_decorated_definition(&mut self, node: Node<'_>) {
        let mut decorators = Vec::new();
        let mut definition = None;

        for index in 0..node.named_child_count() {
            let Some(child) = node.named_child(index) else {
                continue;
            };
            if child.kind() == "decorator" {
                if let Some(decorator) = self.read_decorator(child) {
                    decorators.push(decorator);
                }
            } else if matches!(child.kind(), "function_definition" | "class_definition") {
                definition = Some(child);
            } else {
                self.visit_node(child, VisitContext::Value);
            }
        }

        match definition {
            Some(child) if child.kind() == "function_definition" => {
                self.visit_function(child, node, decorators);
            }
            Some(child) if child.kind() == "class_definition" => {
                self.visit_class(child, node, decorators);
            }
            Some(child) => self.visit_node(child, VisitContext::Value),
            None => {}
        }
    }

    fn visit_function(
        &mut self,
        definition: Node<'_>,
        full_definition: Node<'_>,
        decorators: Vec<PendingDecorator<'_>>,
    ) {
        let Some(name_node) = definition.child_by_field_name("name") else {
            self.visit_children(definition, VisitContext::Value);
            return;
        };
        let name = self.text(name_node).to_owned();
        let parent = self.current_symbol().map(|symbol| symbol.id.clone());
        let kind = if self
            .current_symbol()
            .is_some_and(|symbol| symbol.kind == SymbolKind::Class)
        {
            SymbolKind::Method
        } else {
            SymbolKind::Function
        };
        let qualified_name = self.qualify(&name);
        let id = SymbolId {
            relative_path: self.relative_path.clone(),
            qualified_name: qualified_name.clone(),
            kind,
        };
        let pending_parameters = definition
            .child_by_field_name("parameters")
            .map(|node| self.read_parameters(node))
            .unwrap_or_default();
        let parameters = pending_parameters
            .iter()
            .map(|parameter| parameter.name.clone())
            .collect::<Vec<_>>();
        let receiver = (kind == SymbolKind::Method)
            .then(|| receiver(full_definition, self.source))
            .flatten()
            .map(str::to_owned);
        let is_async = self.text(definition).trim_start().starts_with("async def ");

        let decorator_infos = decorators
            .iter()
            .map(|decorator| decorator.info.clone())
            .collect::<Vec<_>>();
        let index = self.push_symbol(Symbol {
            id: id.clone(),
            name,
            qualified_name,
            kind,
            relative_path: self.relative_path.clone(),
            byte_range: full_definition.byte_range(),
            line_range: line_range(full_definition),
            parent,
            parameters: parameters.clone(),
            receiver,
            references: Vec::new(),
            decorators: decorator_infos,
            routes: Vec::new(),
            is_async,
        });
        self.local_bindings
            .entry(index)
            .or_default()
            .extend(parameters);

        self.add_decorators_and_routes(&id, decorators);
        self.visit_parameters(pending_parameters, &id);
        if let Some(return_type) = definition.child_by_field_name("return_type") {
            self.visit_node(return_type, VisitContext::TypeAnnotation);
        }
        if let Some(body) = definition.child_by_field_name("body") {
            self.visit_node(body, VisitContext::Value);
        }
        self.symbol_stack.pop();
    }

    fn visit_class(
        &mut self,
        definition: Node<'_>,
        full_definition: Node<'_>,
        decorators: Vec<PendingDecorator<'_>>,
    ) {
        let Some(name_node) = definition.child_by_field_name("name") else {
            self.visit_children(definition, VisitContext::Value);
            return;
        };
        let name = self.text(name_node).to_owned();
        let parent = self.current_symbol().map(|symbol| symbol.id.clone());
        let qualified_name = self.qualify(&name);
        let id = SymbolId {
            relative_path: self.relative_path.clone(),
            qualified_name: qualified_name.clone(),
            kind: SymbolKind::Class,
        };
        let decorator_infos = decorators
            .iter()
            .map(|decorator| decorator.info.clone())
            .collect::<Vec<_>>();
        self.push_symbol(Symbol {
            id: id.clone(),
            name,
            qualified_name,
            kind: SymbolKind::Class,
            relative_path: self.relative_path.clone(),
            byte_range: full_definition.byte_range(),
            line_range: line_range(full_definition),
            parent,
            parameters: Vec::new(),
            receiver: None,
            references: Vec::new(),
            decorators: decorator_infos,
            routes: Vec::new(),
            is_async: false,
        });

        self.add_decorators_and_routes(&id, decorators);
        if let Some(superclasses) = definition.child_by_field_name("superclasses") {
            self.visit_node(superclasses, VisitContext::BaseClass);
        }
        if let Some(body) = definition.child_by_field_name("body") {
            self.visit_node(body, VisitContext::Value);
        }
        self.symbol_stack.pop();
    }

    fn push_symbol(&mut self, symbol: Symbol) -> usize {
        let index = self.symbols.len();
        self.symbols.push(symbol);
        self.symbol_stack.push(index);
        index
    }

    fn add_decorators_and_routes(
        &mut self,
        symbol_id: &SymbolId,
        decorators: Vec<PendingDecorator<'_>>,
    ) {
        for decorator in decorators {
            if let Some(call) = decorator.call {
                self.add_reference(
                    call.access_path.clone(),
                    ReferenceUsage::Decorator,
                    decorator.info.byte_range.clone(),
                );

                if symbol_id.kind != SymbolKind::Class
                    && call.access_path.len() == 2
                    && self.fastapi_receivers.contains(&call.access_path[0])
                {
                    let receiver = &call.access_path[0];
                    let operation_name = &call.access_path[1];
                    if let (Some(operation), Some(path)) =
                        (FastApiOperation::from_name(operation_name), call.path)
                        && let Some(symbol) = self.current_symbol_mut()
                    {
                        symbol.routes.push(RouteInfo {
                            handler: symbol_id.clone(),
                            receiver: receiver.clone(),
                            operation,
                            path,
                            byte_range: decorator.info.byte_range.clone(),
                        });
                    }
                }

                for argument in call.arguments {
                    self.visit_node(argument, VisitContext::Value);
                }
            } else if !decorator.info.access_path.is_empty() {
                self.add_reference(
                    decorator.info.access_path,
                    ReferenceUsage::Decorator,
                    decorator.info.byte_range,
                );
            }
        }
    }

    fn read_decorator<'tree>(&self, decorator: Node<'tree>) -> Option<PendingDecorator<'tree>> {
        let expression = decorator.named_child(0)?;
        let (callee, arguments_node) = if expression.kind() == "call" {
            (
                expression.child_by_field_name("function")?,
                expression.child_by_field_name("arguments"),
            )
        } else {
            (expression, None)
        };
        let access_path = self.access_path(callee)?;
        let arguments = arguments_node
            .map(|arguments| {
                (0..arguments.named_child_count())
                    .filter_map(|index| arguments.named_child(index))
                    .collect()
            })
            .unwrap_or_default();
        let path = arguments_node
            .and_then(|arguments| arguments.named_child(0))
            .and_then(|argument| self.plain_string(argument));

        Some(PendingDecorator {
            info: DecoratorInfo {
                access_path: access_path.clone(),
                byte_range: decorator.byte_range(),
            },
            call: (expression.kind() == "call").then_some(PendingDecoratorCall {
                access_path,
                path,
                arguments,
            }),
        })
    }

    fn visit_parameters(&mut self, parameters: Vec<PendingParameter<'_>>, scope: &SymbolId) {
        for parameter in parameters {
            let inferred_type = parameter
                .type_node
                .and_then(|type_node| self.type_path(type_node));
            self.binding_facts.push(BindingFact {
                scope: scope.clone(),
                local_name: parameter.name,
                action: inferred_type
                    .map(BindingAction::BindType)
                    .unwrap_or(BindingAction::Invalidate),
                byte_offset: parameter.byte_offset,
            });
            if let Some(type_node) = parameter.type_node {
                self.visit_node(type_node, VisitContext::TypeAnnotation);
            }
            if let Some(value) = parameter.value_node {
                self.visit_node(value, VisitContext::Value);
            }
        }
    }

    fn read_parameters<'tree>(&self, parameters: Node<'tree>) -> Vec<PendingParameter<'tree>> {
        (0..parameters.named_child_count())
            .filter_map(|index| parameters.named_child(index))
            .filter_map(|parameter| {
                Some(PendingParameter {
                    name: self.parameter_name(parameter)?,
                    type_node: parameter.child_by_field_name("type"),
                    value_node: parameter.child_by_field_name("value"),
                    byte_offset: parameter.start_byte(),
                })
            })
            .collect()
    }

    fn parameter_name(&self, parameter: Node<'_>) -> Option<String> {
        if parameter.kind() == "identifier" {
            return Some(self.text(parameter).to_owned());
        }
        parameter
            .child_by_field_name("name")
            .or_else(|| {
                (0..parameter.named_child_count())
                    .filter_map(|index| parameter.named_child(index))
                    .find(|child| child.kind() == "identifier")
            })
            .map(|node| self.text(node).to_owned())
    }

    fn visit_import(&mut self, node: Node<'_>) {
        let bindings = self.import_bindings(node);
        for binding in &bindings {
            if binding.relative_level == 0 && binding.module == "fastapi" {
                match binding.imported_name.as_deref() {
                    Some("FastAPI" | "APIRouter") => {
                        self.fastapi_constructors.insert(binding.local_name.clone());
                    }
                    None => {
                        self.fastapi_modules.insert(binding.local_name.clone());
                    }
                    _ => {}
                }
            }
        }
        self.imports.extend(bindings);
    }

    fn import_bindings(&self, node: Node<'_>) -> Vec<ImportBinding> {
        let is_module_level = self.symbol_stack.is_empty();
        let is_conditional = is_in_branch(node);
        if node.kind() == "import_statement" {
            return self
                .field_children(node, "name")
                .filter_map(|item| {
                    let (module, alias, range) = self.import_item(item)?;
                    let local_name = alias.unwrap_or_else(|| {
                        module
                            .split('.')
                            .next()
                            .unwrap_or(module.as_str())
                            .to_owned()
                    });
                    Some(ImportBinding {
                        local_name,
                        module,
                        imported_name: None,
                        relative_level: 0,
                        is_wildcard: false,
                        is_module_level,
                        is_conditional,
                        byte_range: range,
                    })
                })
                .collect();
        }

        let Some(module_node) = node.child_by_field_name("module_name") else {
            return Vec::new();
        };
        let (module, relative_level) = if module_node.kind() == "relative_import" {
            let prefix = (0..module_node.named_child_count())
                .filter_map(|index| module_node.named_child(index))
                .find(|child| child.kind() == "import_prefix")
                .map(|prefix| self.text(prefix).chars().count())
                .unwrap_or_default();
            let module = (0..module_node.named_child_count())
                .filter_map(|index| module_node.named_child(index))
                .find(|child| child.kind() == "dotted_name")
                .map(|module| self.text(module).to_owned())
                .unwrap_or_default();
            (module, prefix)
        } else {
            (self.text(module_node).to_owned(), 0)
        };

        let mut bindings = self
            .field_children(node, "name")
            .filter_map(|item| {
                let (imported_name, alias, range) = self.import_item(item)?;
                let local_name = alias.unwrap_or_else(|| {
                    imported_name
                        .split('.')
                        .next()
                        .unwrap_or(imported_name.as_str())
                        .to_owned()
                });
                Some(ImportBinding {
                    local_name,
                    module: module.clone(),
                    imported_name: Some(imported_name),
                    relative_level,
                    is_wildcard: false,
                    is_module_level,
                    is_conditional,
                    byte_range: range,
                })
            })
            .collect::<Vec<_>>();

        let wildcard = (0..node.named_child_count())
            .filter_map(|index| node.named_child(index))
            .find(|child| child.kind() == "wildcard_import");
        if let Some(wildcard) = wildcard {
            bindings.push(ImportBinding {
                local_name: "*".to_owned(),
                module,
                imported_name: None,
                relative_level,
                is_wildcard: true,
                is_module_level,
                is_conditional,
                byte_range: wildcard.byte_range(),
            });
        }
        bindings
    }

    fn import_item(&self, item: Node<'_>) -> Option<(String, Option<String>, Range<usize>)> {
        if item.kind() == "aliased_import" {
            let name = item.child_by_field_name("name")?;
            let alias = item.child_by_field_name("alias")?;
            return Some((
                self.text(name).to_owned(),
                Some(self.text(alias).to_owned()),
                item.byte_range(),
            ));
        }
        (item.kind() == "dotted_name")
            .then(|| (self.text(item).to_owned(), None, item.byte_range()))
    }

    fn field_children<'tree>(
        &self,
        node: Node<'tree>,
        field_name: &'static str,
    ) -> impl Iterator<Item = Node<'tree>> {
        (0..node.child_count()).filter_map(move |index| {
            (node.field_name_for_child(index as u32) == Some(field_name))
                .then(|| node.child(index))
                .flatten()
        })
    }

    fn visit_assignment(&mut self, node: Node<'_>) {
        let left = node
            .child_by_field_name("left")
            .or_else(|| node.child_by_field_name("name"));
        let value = node
            .child_by_field_name("right")
            .or_else(|| node.child_by_field_name("value"));
        let type_node = node.child_by_field_name("type");

        if let Some(left) = left {
            self.record_attribute_fact(left, type_node, value);
            let binding_names = self.binding_names(left);
            if let Some(index) = self.symbol_stack.last().copied() {
                self.local_bindings
                    .entry(index)
                    .or_default()
                    .extend(binding_names.iter().cloned());
            }

            if self.symbol_stack.is_empty() && binding_names.len() == 1 {
                self.update_fastapi_receiver(&binding_names[0], value);
            }

            if let Some(scope) = self.current_symbol().map(|symbol| symbol.id.clone()) {
                let inferred_type = (binding_names.len() == 1 && is_straight_line_assignment(node))
                    .then(|| {
                        value
                            .filter(|value| value.kind() == "call")
                            .and_then(|value| value.child_by_field_name("function"))
                            .and_then(|callee| self.access_path(callee))
                            .or_else(|| type_node.and_then(|node| self.type_path(node)))
                    })
                    .flatten();
                let inferred_type = value
                    .filter(|_| binding_names.len() == 1)
                    .and_then(|value| self.created_instance(value))
                    .or(inferred_type);
                for local_name in binding_names {
                    self.binding_facts.push(BindingFact {
                        scope: scope.clone(),
                        local_name,
                        action: inferred_type
                            .clone()
                            .map(BindingAction::BindType)
                            .unwrap_or(BindingAction::Invalidate),
                        byte_offset: node.start_byte(),
                    });
                }
            }
        }

        if let Some(type_node) = type_node {
            self.visit_node(type_node, VisitContext::TypeAnnotation);
        }
        if let Some(value) = value {
            self.visit_node(value, VisitContext::Value);
        }
    }

    /// The class of `instance` in `instance = object.__new__(cls)`, however `__new__` is reached.
    fn created_instance(&self, value: Node<'_>) -> Option<Vec<String>> {
        let method = self.current_symbol()?;
        let receiver = method.receiver.as_deref()?;
        let callee = value.child_by_field_name("function")?;
        let called = callee.child_by_field_name("attribute")?;
        let class = value.child_by_field_name("arguments")?.named_child(0)?;
        if self.text(called) != "__new__" || self.text(class) != receiver {
            return None;
        }
        let class = method.parent.as_ref()?;
        Some(class.qualified_name.split('.').map(str::to_owned).collect())
    }

    /// Records `self.name = value` in a method and `name: Type` in a class body.
    fn record_attribute_fact(
        &mut self,
        left: Node<'_>,
        type_node: Option<Node<'_>>,
        value: Option<Node<'_>>,
    ) {
        let Some(symbol) = self.current_symbol() else {
            return;
        };
        let (class, attribute) = if symbol.kind == SymbolKind::Class {
            // An unannotated class attribute says nothing about the type of an instance attribute.
            if left.kind() != "identifier" || type_node.is_none() {
                return;
            }
            (symbol.id.clone(), self.text(left).to_owned())
        } else {
            let Some(path) = self.access_path(left) else {
                return;
            };
            let Some(class) = symbol.parent.clone() else {
                return;
            };
            if path.len() != 2 || symbol.receiver.as_ref() != Some(&path[0]) {
                return;
            }
            (class, path[1].clone())
        };
        // `self.name = None` is a placeholder for the assignment that carries the type.
        if type_node.is_none() && value.is_some_and(|value| value.kind() == "none") {
            return;
        }

        let scope = symbol.id.clone();
        let type_path = match (type_node, value) {
            (Some(type_node), _) => self.type_path(type_node),
            (None, Some(value)) if value.kind() == "call" => value
                .child_by_field_name("function")
                .and_then(|callee| self.access_path(callee)),
            (None, Some(value)) if value.kind() == "identifier" => {
                let name = self.text(value);
                self.binding_facts
                    .iter()
                    .rev()
                    .find(|fact| fact.scope == scope && fact.local_name == name)
                    .and_then(|fact| match &fact.action {
                        BindingAction::BindType(path) => Some(path.clone()),
                        BindingAction::Invalidate => None,
                    })
            }
            _ => None,
        };
        self.attribute_facts.push(AttributeFact {
            class,
            attribute,
            type_path,
        });
    }

    fn visit_invalidating_assignment(&mut self, node: Node<'_>) {
        if let Some(left) = node.child_by_field_name("left")
            && left.kind() == "identifier"
        {
            let local_name = self.text(left).to_owned();
            if let Some(scope) = self.current_symbol().map(|symbol| symbol.id.clone()) {
                self.binding_facts.push(BindingFact {
                    scope,
                    local_name,
                    action: BindingAction::Invalidate,
                    byte_offset: node.start_byte(),
                });
            }
        }
        if let Some(right) = node.child_by_field_name("right") {
            self.visit_node(right, VisitContext::Value);
        }
    }

    fn visit_for_statement(&mut self, node: Node<'_>) {
        if let Some(left) = node.child_by_field_name("left") {
            let binding_names = self.binding_names(left);
            if let Some(index) = self.symbol_stack.last().copied() {
                self.local_bindings
                    .entry(index)
                    .or_default()
                    .extend(binding_names.iter().cloned());
            }
            if let Some(scope) = self.current_symbol().map(|symbol| symbol.id.clone()) {
                for local_name in binding_names {
                    self.binding_facts.push(BindingFact {
                        scope: scope.clone(),
                        local_name,
                        action: BindingAction::Invalidate,
                        byte_offset: node.start_byte(),
                    });
                }
            }
        }
        for field in ["right", "body", "alternative"] {
            if let Some(child) = node.child_by_field_name(field) {
                self.visit_node(child, VisitContext::Value);
            }
        }
    }

    fn update_fastapi_receiver(&mut self, local_name: &str, value: Option<Node<'_>>) {
        let is_fastapi_receiver = value
            .filter(|value| value.kind() == "call")
            .and_then(|value| value.child_by_field_name("function"))
            .and_then(|callee| self.access_path(callee))
            .is_some_and(|path| {
                (path.len() == 1 && self.fastapi_constructors.contains(&path[0]))
                    || (path.len() == 2
                        && self.fastapi_modules.contains(&path[0])
                        && matches!(path[1].as_str(), "FastAPI" | "APIRouter"))
            });

        if is_fastapi_receiver {
            self.fastapi_receivers.insert(local_name.to_owned());
        } else {
            self.fastapi_receivers.remove(local_name);
        }
    }

    fn visit_call(&mut self, node: Node<'_>, context: VisitContext) {
        let callee = node.child_by_field_name("function");
        if let Some(callee) = callee {
            if let Some(access_path) = self.access_path(callee) {
                let usage = match context {
                    VisitContext::TypeAnnotation => ReferenceUsage::TypeAnnotation,
                    VisitContext::BaseClass => ReferenceUsage::BaseClass,
                    VisitContext::Value if access_path.len() > 1 => ReferenceUsage::MethodCall,
                    VisitContext::Value => ReferenceUsage::Call,
                };
                self.add_reference(access_path, usage, callee.byte_range());
            } else {
                if let Some((access_path, byte_range)) = self.fresh_instance_method(callee) {
                    self.add_reference(access_path, ReferenceUsage::MethodCall, byte_range);
                }
                self.visit_node(callee, context);
            }
        }
        if let Some(arguments) = node.child_by_field_name("arguments") {
            self.visit_children(arguments, VisitContext::Value);
        }
    }

    /// `Service(repository).create` as `Service.create`, with the range of the method name.
    ///
    /// Only names that look like classes qualify. What a function returns is not known here.
    fn fresh_instance_method(&self, callee: Node<'_>) -> Option<(Vec<String>, Range<usize>)> {
        if callee.kind() != "attribute" {
            return None;
        }
        let mut object = callee.child_by_field_name("object")?;
        while object.kind() == "parenthesized_expression" {
            object = object.named_child(0)?;
        }
        if object.kind() != "call" {
            return None;
        }
        let mut path = self.access_path(object.child_by_field_name("function")?)?;
        if !path.last()?.starts_with(char::is_uppercase) {
            return None;
        }
        let method = callee.child_by_field_name("attribute")?;
        path.push(self.text(method).to_owned());
        Some((path, method.byte_range()))
    }

    fn visit_attribute(&mut self, node: Node<'_>, context: VisitContext) {
        if let Some(access_path) = self.access_path(node) {
            let usage = match context {
                VisitContext::TypeAnnotation => ReferenceUsage::TypeAnnotation,
                VisitContext::BaseClass => ReferenceUsage::BaseClass,
                VisitContext::Value => ReferenceUsage::AttributeAccess,
            };
            self.add_reference(access_path, usage, node.byte_range());
        } else {
            self.visit_children(node, context);
        }
    }

    fn visit_identifier(&mut self, node: Node<'_>, context: VisitContext) {
        let name = self.text(node);
        if name.is_empty() || self.is_current_local(name) {
            return;
        }
        let usage = match context {
            VisitContext::TypeAnnotation => ReferenceUsage::TypeAnnotation,
            VisitContext::BaseClass => ReferenceUsage::BaseClass,
            VisitContext::Value => ReferenceUsage::AttributeAccess,
        };
        self.add_reference(vec![name.to_owned()], usage, node.byte_range());
    }

    fn add_reference(
        &mut self,
        access_path: Vec<String>,
        usage: ReferenceUsage,
        byte_range: Range<usize>,
    ) {
        let Some(name) = access_path.last().cloned() else {
            return;
        };
        if let Some(symbol) = self.current_symbol_mut() {
            symbol.references.push(SymbolReference {
                name,
                access_path,
                usage,
                byte_range,
                resolved_target: None,
            });
        }
    }

    fn record_syntax_diagnostic(&mut self, node: Node<'_>) {
        let (kind, message) = if node.is_error() {
            (DiagnosticKind::SyntaxError, "invalid Python syntax")
        } else if node.is_missing() {
            (DiagnosticKind::MissingSyntax, "missing Python syntax")
        } else {
            return;
        };
        self.diagnostics.push(AnalysisDiagnostic {
            kind,
            message: message.to_owned(),
            byte_range: node.byte_range(),
            line_range: line_range(node),
        });
    }

    fn access_path(&self, node: Node<'_>) -> Option<Vec<String>> {
        match node.kind() {
            "identifier" => Some(vec![self.text(node).to_owned()]),
            "attribute" => {
                let object = node.child_by_field_name("object")?;
                let attribute = node.child_by_field_name("attribute")?;
                let mut path = self.access_path(object)?;
                path.push(self.text(attribute).to_owned());
                Some(path)
            }
            "parenthesized_expression" => node
                .named_child(0)
                .and_then(|child| self.access_path(child)),
            _ => None,
        }
    }

    /// The single class that an annotation names, looking through `Optional[T]`, `T | None`,
    /// `Annotated[T, ...]` and quoted annotations. Any other union or container has no single type.
    fn type_path(&self, node: Node<'_>) -> Option<Vec<String>> {
        match node.kind() {
            "type" => self.type_path(node.named_child(0)?),
            "string" => {
                let path = self
                    .plain_string(node)?
                    .split('.')
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                path.iter()
                    .all(|part| {
                        !part.is_empty()
                            && part
                                .chars()
                                .all(|character| character.is_alphanumeric() || character == '_')
                    })
                    .then_some(path)
            }
            "generic_type" | "subscript" => {
                let mut children =
                    (0..node.named_child_count()).filter_map(|index| node.named_child(index));
                let container = self.access_path(children.next()?)?;
                if !matches!(
                    container.last().map(String::as_str),
                    Some("Optional" | "Annotated")
                ) {
                    return None;
                }
                let argument = children.next()?;
                if argument.kind() == "type_parameter" {
                    self.type_path(argument.named_child(0)?)
                } else {
                    self.type_path(argument)
                }
            }
            "union_type" | "binary_operator" => {
                let mut members = (0..node.named_child_count())
                    .filter_map(|index| node.named_child(index))
                    .filter(|child| self.text(*child) != "None");
                let member = members.next()?;
                members
                    .next()
                    .is_none()
                    .then(|| self.type_path(member))
                    .flatten()
            }
            _ => self.access_path(node),
        }
    }

    fn binding_names(&self, node: Node<'_>) -> Vec<String> {
        if node.kind() == "identifier" {
            return vec![self.text(node).to_owned()];
        }
        if matches!(node.kind(), "attribute" | "subscript") {
            return Vec::new();
        }

        (0..node.named_child_count())
            .filter_map(|index| node.named_child(index))
            .flat_map(|child| self.binding_names(child))
            .collect()
    }

    fn plain_string(&self, node: Node<'_>) -> Option<String> {
        if node.kind() != "string" {
            return None;
        }
        let text = self.text(node);
        if text.starts_with('"') && text.ends_with('"') && text.len() >= 2 {
            return Some(text[1..text.len() - 1].to_owned());
        }
        if text.starts_with('\'') && text.ends_with('\'') && text.len() >= 2 {
            return Some(text[1..text.len() - 1].to_owned());
        }
        None
    }

    fn qualify(&self, name: &str) -> String {
        self.current_symbol().map_or_else(
            || name.to_owned(),
            |parent| format!("{}.{}", parent.qualified_name, name),
        )
    }

    fn current_symbol(&self) -> Option<&Symbol> {
        self.symbol_stack
            .last()
            .and_then(|index| self.symbols.get(*index))
    }

    fn current_symbol_mut(&mut self) -> Option<&mut Symbol> {
        let index = *self.symbol_stack.last()?;
        self.symbols.get_mut(index)
    }

    fn is_current_local(&self, name: &str) -> bool {
        self.symbol_stack.last().is_some_and(|index| {
            self.local_bindings
                .get(index)
                .is_some_and(|bindings| bindings.contains(name))
        })
    }

    fn text(&self, node: Node<'_>) -> &'source str {
        &self.source[node.byte_range()]
    }
}

fn line_range(node: Node<'_>) -> Range<usize> {
    node.start_position().row..node.end_position().row.saturating_add(1)
}

/// Whether a statement runs only in some cases, so that another branch can take its place.
fn is_in_branch(statement: Node<'_>) -> bool {
    std::iter::successors(statement.parent(), Node::parent).any(|parent| {
        matches!(
            parent.kind(),
            "if_statement" | "try_statement" | "match_statement"
        )
    })
}

fn is_straight_line_assignment(node: Node<'_>) -> bool {
    let Some(mut block) = node.parent() else {
        return false;
    };
    if block.kind() == "expression_statement" {
        let Some(parent) = block.parent() else {
            return false;
        };
        block = parent;
    }
    if block.kind() != "block" {
        return false;
    }
    block
        .parent()
        .is_some_and(|parent| matches!(parent.kind(), "function_definition" | "class_definition"))
}
