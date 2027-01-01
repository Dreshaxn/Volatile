/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/
//! Facts about one function or class that lessons are built from.
//!
//! Everything here is read off the syntax tree. The IDE turns these facts into step comments,
//! hints and questions, so a lesson never claims something about the code that is not in it.

use std::collections::BTreeSet;
use std::ops::Range;

use serde::Serialize;
use tree_sitter::Node;

use crate::syntax::{children, definition, docstring, docstring_text, dotted, text, walk};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Parameter {
    pub name: String,
    /// `positional`, `keywordOnly`, `args` or `kwargs`.
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum StepKind {
    Assign,
    Call,
    Condition,
    Otherwise,
    Loop,
    Repeat,
    Return,
    Yield,
    Raise,
    Try,
    Handle,
    Finally,
    With,
    Update,
    Define,
    Match,
    Exit,
    Other,
}

/// One statement of the original, in order. `detail` holds names and expressions, never prose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Step {
    pub depth: usize,
    pub kind: StepKind,
    /// What the statement works on: a condition, an iterable, a callee or an exception.
    pub subject: String,
    /// The name that receives the result, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Facts {
    pub name: String,
    /// `def name(...) -> T` or `class Name(Base)`, without decorators or the final colon.
    pub signature: String,
    pub is_class: bool,
    pub is_async: bool,
    pub decorators: Vec<String>,
    pub parameters: Vec<Parameter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub returns: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docstring: Option<String>,
    pub steps: Vec<Step>,
    pub raises: Vec<String>,
    /// Dotted names that the body calls, in source order.
    pub calls: Vec<String>,
    /// Stable identifiers of the language features and patterns in use.
    pub concepts: Vec<&'static str>,
    pub branches: usize,
    pub loops: usize,
    pub loop_depth: usize,
    pub is_recursive: bool,
    pub returns_value: bool,
    /// Statements in the body without its docstring.
    pub statements: usize,
    /// True when the body is only `pass`, `...` or `raise NotImplementedError`.
    pub is_placeholder: bool,
}

/// Expressions longer than this say more about the solution than about the step.
const MAX_DETAIL: usize = 60;

/// `receiver` is the name through which a method reaches its own object or class.
pub fn facts(node: Node<'_>, source: &str, receiver: Option<&str>) -> Option<Facts> {
    let inner = definition(node)?;
    let is_class = inner.kind() == "class_definition";
    let name = text(inner.child_by_field_name("name")?, source).to_owned();
    let body = inner.child_by_field_name("body")?;
    let doc = docstring(body);
    let statements = children(body)
        .into_iter()
        .filter(|statement| statement.kind() != "comment" && Some(*statement) != doc)
        .collect::<Vec<_>>();

    let mut collector = Collector {
        source,
        name: &name,
        receiver,
        concepts: BTreeSet::new(),
        raises: Vec::new(),
        calls: Vec::new(),
        branches: 0,
        loops: 0,
        loop_depth: 0,
        is_recursive: false,
        returns_value: false,
    };
    let mut steps = Vec::new();
    if !is_class {
        for statement in &statements {
            collector.steps(*statement, 0, &mut steps);
        }
        for statement in &statements {
            collector.inspect(*statement, 0);
        }
        if collector.is_recursive {
            collector.concepts.insert("recursion");
        }
    }
    let signature = signature(inner, source);
    let is_async = signature.starts_with("async ");
    if is_async {
        collector.concepts.insert("async");
    }
    let decorators = if node.kind() == "decorated_definition" {
        children(node)
            .into_iter()
            .filter(|child| child.kind() == "decorator")
            .map(|child| text(child, source).to_owned())
            .collect()
    } else {
        Vec::new()
    };
    Some(Facts {
        is_class,
        is_async,
        decorators,
        parameters: inner
            .child_by_field_name("parameters")
            .map(|node| parameters(node, source))
            .unwrap_or_default(),
        returns: inner
            .child_by_field_name("return_type")
            .map(|node| text(node, source).to_owned()),
        docstring: doc
            .map(|statement| docstring_text(statement, source))
            .filter(|text| !text.is_empty()),
        steps,
        raises: collector.raises,
        calls: collector.calls,
        concepts: collector.concepts.into_iter().collect(),
        branches: collector.branches,
        loops: collector.loops,
        loop_depth: collector.loop_depth,
        is_recursive: collector.is_recursive,
        returns_value: collector.returns_value,
        is_placeholder: !statements.is_empty()
            && statements
                .iter()
                .all(|statement| is_placeholder(*statement, source)),
        statements: statements.len(),
        signature,
        name,
    })
}

/// The definition line up to its colon, on one line.
fn signature(node: Node<'_>, source: &str) -> String {
    let range = header(node);
    text_line(source[range].trim_end().trim_end_matches(':'))
}

/// From `def`, `async def` or `class` through the colon that opens the body.
pub fn header(node: Node<'_>) -> Range<usize> {
    let colon = (0..node.child_count())
        .filter_map(|index| node.child(index))
        .rfind(|child| child.kind() == ":")
        .map_or(node.end_byte(), |colon| colon.end_byte());
    node.start_byte()..colon
}

fn text_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn shorten(text: &str) -> String {
    let line = text_line(text);
    if line.chars().count() <= MAX_DETAIL {
        return line;
    }
    line.chars().take(MAX_DETAIL - 1).chain(['…']).collect()
}

fn parameters(node: Node<'_>, source: &str) -> Vec<Parameter> {
    let mut kind = "positional";
    let mut result = Vec::new();
    for child in children(node) {
        let annotation = child
            .child_by_field_name("type")
            .map(|node| text(node, source).to_owned());
        let default = child
            .child_by_field_name("value")
            .map(|node| text(node, source).to_owned());
        // `*args: int` nests the splat pattern inside a typed parameter.
        let pattern = child
            .child_by_field_name("name")
            .or_else(|| {
                (child.kind() == "typed_parameter")
                    .then(|| child.named_child(0))
                    .flatten()
            })
            .unwrap_or(child);
        match pattern.kind() {
            "keyword_separator" => kind = "keywordOnly",
            "positional_separator" | "comment" => {}
            "list_splat_pattern" => {
                result.push(Parameter {
                    name: text(pattern, source).trim_start_matches('*').to_owned(),
                    kind: "args",
                    annotation,
                    default,
                });
                kind = "keywordOnly";
            }
            "dictionary_splat_pattern" => result.push(Parameter {
                name: text(pattern, source).trim_start_matches('*').to_owned(),
                kind: "kwargs",
                annotation,
                default,
            }),
            _ => result.push(Parameter {
                name: text(pattern, source).to_owned(),
                kind,
                annotation,
                default,
            }),
        }
    }
    result
}

fn is_placeholder(statement: Node<'_>, source: &str) -> bool {
    match statement.kind() {
        "pass_statement" => true,
        "expression_statement" => statement
            .named_child(0)
            .is_some_and(|expression| expression.kind() == "ellipsis"),
        "raise_statement" => text(statement, source)["raise".len()..]
            .trim_start()
            .starts_with("NotImplementedError"),
        _ => false,
    }
}

struct Collector<'source> {
    source: &'source str,
    name: &'source str,
    receiver: Option<&'source str>,
    concepts: BTreeSet<&'static str>,
    raises: Vec<String>,
    calls: Vec<String>,
    branches: usize,
    loops: usize,
    loop_depth: usize,
    is_recursive: bool,
    returns_value: bool,
}

impl Collector<'_> {
    fn text(&self, node: Node<'_>) -> &str {
        text(node, self.source)
    }

    fn field(&self, node: Node<'_>, field: &str) -> String {
        node.child_by_field_name(field)
            .map(|child| shorten(self.text(child)))
            .unwrap_or_default()
    }

    fn steps(&self, node: Node<'_>, depth: usize, steps: &mut Vec<Step>) {
        let mut push = |kind, subject: String, target: Option<String>| {
            steps.push(Step {
                depth,
                kind,
                subject,
                target,
            });
        };
        match node.kind() {
            "expression_statement" => {
                let Some(expression) = node.named_child(0) else {
                    return;
                };
                match expression.kind() {
                    "assignment" => {
                        let target = self.field(expression, "left");
                        match expression.child_by_field_name("right") {
                            Some(value) => {
                                let (kind, subject) = self.value(value);
                                push(kind, subject, Some(target));
                            }
                            // `name: Type` declares without computing anything.
                            None => push(StepKind::Define, target, None),
                        }
                    }
                    "augmented_assignment" => {
                        push(StepKind::Update, self.field(expression, "left"), None);
                    }
                    "yield" => push(StepKind::Yield, self.operand(expression), None),
                    _ => {
                        let (kind, subject) = self.value(expression);
                        push(
                            if kind == StepKind::Assign {
                                StepKind::Other
                            } else {
                                kind
                            },
                            subject,
                            None,
                        );
                    }
                }
            }
            "return_statement" => push(StepKind::Return, self.operand(node), None),
            "raise_statement" => push(
                StepKind::Raise,
                node.named_child(0)
                    .map(|value| self.exception(value))
                    .unwrap_or_default(),
                None,
            ),
            "if_statement" => {
                push(StepKind::Condition, self.field(node, "condition"), None);
                self.block(node.child_by_field_name("consequence"), depth, steps);
                for clause in children(node) {
                    match clause.kind() {
                        "elif_clause" => {
                            steps.push(Step {
                                depth,
                                kind: StepKind::Condition,
                                subject: self.field(clause, "condition"),
                                target: None,
                            });
                            self.block(clause.child_by_field_name("consequence"), depth, steps);
                        }
                        "else_clause" => self.otherwise(clause, depth, steps),
                        _ => {}
                    }
                }
            }
            "for_statement" => {
                push(
                    StepKind::Loop,
                    self.field(node, "right"),
                    Some(self.field(node, "left")),
                );
                self.block(node.child_by_field_name("body"), depth, steps);
                if let Some(clause) = node.child_by_field_name("alternative") {
                    self.otherwise(clause, depth, steps);
                }
            }
            "while_statement" => {
                push(StepKind::Repeat, self.field(node, "condition"), None);
                self.block(node.child_by_field_name("body"), depth, steps);
            }
            "with_statement" => {
                let resource = children(node)
                    .into_iter()
                    .find(|child| child.kind() == "with_clause")
                    .map(|clause| shorten(self.text(clause)))
                    .unwrap_or_default();
                push(StepKind::With, resource, None);
                self.block(node.child_by_field_name("body"), depth, steps);
            }
            "try_statement" => {
                push(StepKind::Try, String::new(), None);
                self.block(node.child_by_field_name("body"), depth, steps);
                for clause in children(node) {
                    let kind = match clause.kind() {
                        "except_clause" | "except_group_clause" => StepKind::Handle,
                        "finally_clause" => StepKind::Finally,
                        "else_clause" => StepKind::Otherwise,
                        _ => continue,
                    };
                    let parts = children(clause);
                    let subject = parts
                        .iter()
                        .find(|child| !matches!(child.kind(), "block" | "comment"))
                        .map(|child| shorten(self.text(*child)))
                        .unwrap_or_default();
                    steps.push(Step {
                        depth,
                        kind,
                        subject,
                        target: None,
                    });
                    self.block(
                        parts.into_iter().find(|child| child.kind() == "block"),
                        depth,
                        steps,
                    );
                }
            }
            "match_statement" => push(StepKind::Match, self.field(node, "subject"), None),
            "function_definition" | "class_definition" | "decorated_definition" => {
                let name = definition(node)
                    .map(|inner| self.field(inner, "name"))
                    .unwrap_or_default();
                push(StepKind::Define, name, None);
            }
            "break_statement" | "continue_statement" => {
                push(StepKind::Exit, self.text(node).to_owned(), None);
            }
            "comment" | "pass_statement" => {}
            _ => push(StepKind::Other, shorten(self.text(node)), None),
        }
    }

    fn otherwise(&self, clause: Node<'_>, depth: usize, steps: &mut Vec<Step>) {
        steps.push(Step {
            depth,
            kind: StepKind::Otherwise,
            subject: String::new(),
            target: None,
        });
        self.block(clause.child_by_field_name("body"), depth, steps);
    }

    fn block(&self, block: Option<Node<'_>>, depth: usize, steps: &mut Vec<Step>) {
        for statement in block.map(children).unwrap_or_default() {
            self.steps(statement, depth + 1, steps);
        }
    }

    fn operand(&self, node: Node<'_>) -> String {
        node.named_child(0)
            .map(|value| shorten(self.text(value)))
            .unwrap_or_default()
    }

    /// A call names its callee; anything else is an expression to work out.
    fn value(&self, node: Node<'_>) -> (StepKind, String) {
        let call = if node.kind() == "await" {
            node.named_child(0).unwrap_or(node)
        } else {
            node
        };
        if call.kind() == "call" {
            return (StepKind::Call, self.field(call, "function"));
        }
        (StepKind::Assign, shorten(self.text(node)))
    }

    fn exception(&self, node: Node<'_>) -> String {
        if node.kind() == "call" {
            self.field(node, "function")
        } else {
            shorten(self.text(node))
        }
    }

    fn inspect(&mut self, node: Node<'_>, loop_depth: usize) {
        let mut inner_depth = loop_depth;
        match node.kind() {
            "for_statement" | "while_statement" => {
                self.concepts.insert(if node.kind() == "for_statement" {
                    "iteration"
                } else {
                    "loop-invariants"
                });
                self.loops += 1;
                inner_depth += 1;
                self.loop_depth = self.loop_depth.max(inner_depth);
            }
            "if_statement" | "elif_clause" | "conditional_expression" => {
                self.branches += 1;
                self.concepts.insert("branching");
            }
            "match_statement" => {
                self.branches += 1;
                self.concepts.insert("pattern-matching");
            }
            "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression" => {
                self.concepts.insert("comprehensions");
                // A comprehension over a comprehension costs as much as nested loops.
                let clauses = children(node)
                    .iter()
                    .filter(|child| child.kind() == "for_in_clause")
                    .count();
                self.loops += clauses;
                inner_depth += clauses;
                self.loop_depth = self.loop_depth.max(inner_depth);
            }
            "yield" => {
                self.concepts.insert("generators");
                self.returns_value = true;
            }
            "await" => {
                self.concepts.insert("async");
            }
            "with_statement" => {
                self.concepts.insert("context-managers");
            }
            "try_statement" => {
                self.concepts.insert("error-handling");
            }
            "raise_statement" => {
                self.concepts.insert("error-signalling");
                if let Some(value) = node.named_child(0) {
                    let exception = self.exception(value);
                    if !self.raises.contains(&exception) {
                        self.raises.push(exception);
                    }
                }
            }
            "return_statement" => {
                self.returns_value |= node
                    .named_child(0)
                    .is_some_and(|value| value.kind() != "none");
            }
            "lambda" | "function_definition" => {
                self.concepts.insert("closures");
            }
            "dictionary" => {
                self.concepts.insert("hash-maps");
            }
            "set" => {
                self.concepts.insert("sets");
            }
            "slice" => {
                self.concepts.insert("slicing");
            }
            "binary_operator" => {
                if node
                    .child_by_field_name("operator")
                    .is_some_and(|operator| {
                        matches!(self.text(operator), "&" | "|" | "^" | "<<" | ">>")
                    })
                {
                    self.concepts.insert("bit-operations");
                }
            }
            "call" => self.inspect_call(node),
            _ => {}
        }
        for child in children(node) {
            self.inspect(child, inner_depth);
        }
    }

    fn inspect_call(&mut self, node: Node<'_>) {
        let Some(callee) = node.child_by_field_name("function") else {
            return;
        };
        let member = match callee.kind() {
            "attribute" => callee.child_by_field_name("attribute"),
            _ => Some(callee),
        }
        .map(|member| self.text(member).to_owned())
        .unwrap_or_default();
        if let Some(path) = dotted(callee, self.source) {
            let calls_itself = path == [self.name]
                || path.len() == 2
                    && self.receiver == Some(path[0].as_str())
                    && path[1] == self.name;
            self.is_recursive |= calls_itself;
            let path = path.join(".");
            if !self.calls.contains(&path) {
                self.calls.push(path);
            }
        }
        let concept = match member.as_str() {
            "deque" | "popleft" | "appendleft" => "queues",
            "heappush" | "heappop" | "heapify" | "nsmallest" | "nlargest" => "priority-queues",
            "sorted" | "sort" => "sorting",
            "dict" | "defaultdict" | "Counter" | "setdefault" => "hash-maps",
            "set" | "frozenset" => "sets",
            "bisect" | "bisect_left" | "bisect_right" | "insort" => "binary-search",
            "open" | "read_text" | "write_text" | "read_bytes" | "write_bytes" => "file-io",
            "Lock" | "RLock" | "Semaphore" | "acquire" => "locking",
            "gather" | "create_task" | "TaskGroup" | "wait_for" => "concurrency",
            "lru_cache" | "cache" => "memoization",
            _ => return,
        };
        self.concepts.insert(concept);
    }
}

/// Every name that `node` binds anywhere below it, including parameters and comprehensions.
pub fn bound_names(node: Node<'_>, source: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    walk(node, &mut |node| {
        let targets = match node.kind() {
            "assignment" | "augmented_assignment" | "for_statement" | "for_in_clause" => {
                node.child_by_field_name("left").into_iter().collect()
            }
            "named_expression" | "function_definition" | "class_definition" => {
                node.child_by_field_name("name").into_iter().collect()
            }
            "parameters" | "lambda_parameters" => {
                for parameter in parameters(node, source) {
                    names.insert(parameter.name);
                }
                Vec::new()
            }
            "as_pattern_target" | "global_statement" | "nonlocal_statement" | "case_pattern"
            | "type_parameter" => vec![node],
            "aliased_import" => node.child_by_field_name("alias").into_iter().collect(),
            "import_statement" | "import_from_statement" => {
                let mut cursor = node.walk();
                for name in node.children_by_field_name("name", &mut cursor) {
                    if name.kind() == "dotted_name" {
                        let first = text(name, source).split('.').next().unwrap_or_default();
                        names.insert(first.to_owned());
                    }
                }
                Vec::new()
            }
            _ => Vec::new(),
        };
        for target in targets {
            collect_targets(target, source, &mut names);
        }
        true
    });
    names
}

fn collect_targets(node: Node<'_>, source: &str, names: &mut BTreeSet<String>) {
    match node.kind() {
        "identifier" => {
            names.insert(text(node, source).to_owned());
        }
        // `self.x = 1` and `items[0] = 1` change an object but bind no name.
        "attribute" | "subscript" => {}
        _ => {
            for child in children(node) {
                collect_targets(child, source, names);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::parse;

    fn facts_of(source: &str) -> Facts {
        let tree = parse(source).unwrap();
        facts(tree.root_node().named_child(0).unwrap(), source, None).unwrap()
    }

    #[test]
    fn describes_a_traversal_without_prose() {
        let facts = facts_of(
            r#"def visit(graph: dict, start: str, *, limit: int = 10) -> list[str]:
    """Walk the graph.

    Breadth first.
    """
    if start not in graph:
        raise KeyError(start)
    queue = deque([start])
    seen = {start}
    while queue:
        node = queue.popleft()
        for near in graph[node]:
            if near not in seen:
                queue.append(near)
    return list(seen)
"#,
        );
        assert_eq!(
            facts.signature,
            "def visit(graph: dict, start: str, *, limit: int = 10) -> list[str]"
        );
        assert_eq!(
            facts.docstring.as_deref(),
            Some("Walk the graph.\n\nBreadth first.")
        );
        assert_eq!(
            facts
                .parameters
                .iter()
                .map(|parameter| (parameter.name.as_str(), parameter.kind))
                .collect::<Vec<_>>(),
            [
                ("graph", "positional"),
                ("start", "positional"),
                ("limit", "keywordOnly")
            ]
        );
        assert_eq!(facts.raises, ["KeyError"]);
        assert_eq!((facts.loops, facts.loop_depth), (2, 2));
        assert!(facts.returns_value && !facts.is_recursive && !facts.is_placeholder);
        for concept in ["queues", "sets", "iteration", "loop-invariants"] {
            assert!(facts.concepts.contains(&concept), "{concept}");
        }
        let outline = facts
            .steps
            .iter()
            .map(|step| (step.depth, step.kind, step.subject.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            outline[..4],
            [
                (0, StepKind::Condition, "start not in graph"),
                (1, StepKind::Raise, "KeyError"),
                (0, StepKind::Call, "deque"),
                (0, StepKind::Assign, "{start}"),
            ]
        );
    }

    #[test]
    fn recognizes_placeholders_and_recursion() {
        assert!(
            facts_of("def f():\n    '''Doc.'''\n    raise NotImplementedError('x')\n")
                .is_placeholder
        );
        assert!(facts_of("def f():\n    # note\n    ...\n").is_placeholder);
        assert!(!facts_of("def f():\n    raise ValueError\n").is_placeholder);
        assert!(facts_of("def f(n):\n    return f(n - 1)\n").is_recursive);
    }

    #[test]
    fn finds_every_kind_of_binding() {
        let source = "def f(a, *b, c=1, **d):\n    import os.path as e, sys\n    for g, (h, i) in a:\n        pass\n    with open(a) as j, open(b) as k:\n        pass\n    try:\n        pass\n    except E as l:\n        pass\n    if (m := 1):\n        n.o = p[q] = 2\n    return [r for r in a]\n";
        let tree = parse(source).unwrap();
        let names = bound_names(tree.root_node(), source);
        for name in [
            "f", "a", "b", "c", "d", "e", "sys", "g", "h", "i", "j", "k", "l", "m", "r",
        ] {
            assert!(names.contains(name), "{name}");
        }
        for name in ["n", "o", "p", "q", "E"] {
            assert!(!names.contains(name), "{name}");
        }
    }
}
