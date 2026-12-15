//! A static, syntactic model of pytest fixtures and marks.
//!
//! Rules see one file at a time, but pytest wires fixtures across files:
//! a test sees the fixtures of its own module (and of any enclosing test
//! class), then those of the `conftest.py` in its directory and in every
//! ancestor directory up to the root. A nearer definition shadows a
//! farther one.
//!
//! This module provides the pieces a rule needs to follow that wiring
//! without importing anything:
//!
//! - [`FixtureDef`] / [`FixtureLayer`] — the fixtures one module or
//!   class body defines, read from `@pytest.fixture` decorators
//!   (`scope=`, `autouse=`, `params=`, `name=`) and the function's
//!   parameters (each one an edge to the fixture of that name).
//! - [`FixtureIndex`] — the `conftest.py` layers of a whole run, built by
//!   a pre-pass in [`crate::lint`] when an enabled rule asks for it
//!   ([`crate::rules::Rule::needs_fixture_index`]). Only `conftest.py`
//!   files are parsed, so the pre-pass costs one parse per conftest.
//! - [`Resolver`] — the layers one test sees, nearest first, with
//!   pytest's lookup rules.
//! - Mark helpers ([`collect_marks`], [`usefixtures_names`],
//!   [`ModuleConstants`], [`literal_len`]) shared by rules that read
//!   `@pytest.mark.*` decorators and `pytestmark` assignments.
//!
//! Everything is syntactic: `pytest_plugins`, star imports and fixtures
//! registered by installed plugins are not followed. A name that resolves
//! to no definition is a leaf the caller can still match by name.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use tree_sitter::Node;

use crate::ast::decorator_chain_segments;

/// The `scope=` of a fixture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixtureScope {
    /// `scope="function"` or no `scope=` (pytest's default).
    Function,
    /// `scope="class"`.
    Class,
    /// `scope="module"`.
    Module,
    /// `scope="package"`.
    Package,
    /// `scope="session"`.
    Session,
    /// Anything that is not a string literal (a callable, a variable).
    Dynamic,
}

impl FixtureScope {
    fn from_literal(text: &str) -> Self {
        match text {
            "function" => Self::Function,
            "class" => Self::Class,
            "module" => Self::Module,
            "package" => Self::Package,
            "session" => Self::Session,
            _ => Self::Dynamic,
        }
    }

    /// Can this fixture's setup run once per test case?
    ///
    /// `Function` does by definition; `Dynamic` might, and is treated the
    /// same so that only a scope we can read proves the setup is shared.
    #[must_use]
    pub fn may_run_per_test(self) -> bool {
        matches!(self, Self::Function | Self::Dynamic)
    }
}

/// How a fixture's `params=` expands the tests that use it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixtureParams {
    /// No `params=`: one instance per scope.
    None,
    /// `params=` is a list/tuple literal (or a module constant bound to
    /// one) with this many elements.
    Count(u64),
    /// `params=` is something we cannot count statically.
    Unknown,
}

/// One `@pytest.fixture`-decorated function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixtureDef {
    /// The name tests request it by — the function name, or `name=`.
    pub name: String,
    /// Its `scope=`.
    pub scope: FixtureScope,
    /// The fixtures it requests through its parameters, in order.
    pub deps: Vec<String>,
    /// `autouse=True`.
    pub autouse: bool,
    /// Its `params=`.
    pub params: FixtureParams,
    /// 1-based line of the `def`.
    pub line: usize,
}

/// The fixtures defined directly in one module or class body.
#[derive(Debug, Clone, Default)]
pub struct FixtureLayer {
    defs: Vec<FixtureDef>,
}

impl FixtureLayer {
    /// Read the fixtures defined directly in `body` — a `module` node or
    /// a class's `block`. Nested scopes are not entered.
    #[must_use]
    pub fn from_body(body: Node<'_>, source: &str, consts: &ModuleConstants) -> Self {
        let mut defs = Vec::new();
        let mut cursor = body.walk();
        for child in body.named_children(&mut cursor) {
            if child.kind() != "decorated_definition" {
                continue;
            }
            let Some(func) = child.child_by_field_name("definition") else {
                continue;
            };
            if func.kind() != "function_definition" {
                continue;
            }
            let mut dcursor = child.walk();
            let fixture_decorator = child.named_children(&mut dcursor).find(|d| {
                d.kind() == "decorator"
                    && decorator_chain_segments(*d, source).last() == Some(&"fixture")
            });
            if let Some(decorator) = fixture_decorator {
                defs.push(read_fixture(func, decorator, source, consts));
            }
        }
        Self { defs }
    }

    /// The definition of `name` in this layer. A name defined twice
    /// resolves to the later one, as Python rebinding does.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&FixtureDef> {
        self.defs.iter().rev().find(|d| d.name == name)
    }

    /// Every definition in this layer, in source order.
    #[must_use]
    pub fn defs(&self) -> &[FixtureDef] {
        &self.defs
    }
}

fn read_fixture(
    func: Node<'_>,
    decorator: Node<'_>,
    source: &str,
    consts: &ModuleConstants,
) -> FixtureDef {
    let func_name = func
        .child_by_field_name("name")
        .and_then(|n| n.utf8_text(source.as_bytes()).ok())
        .unwrap_or_default();
    let mut def = FixtureDef {
        name: func_name.to_string(),
        scope: FixtureScope::Function,
        deps: parameter_names(func, source, true),
        autouse: false,
        params: FixtureParams::None,
        line: func.start_position().row + 1,
    };
    for (key, value) in decorator_kwargs(decorator, source) {
        match key {
            "scope" => {
                def.scope = string_literal(value, source)
                    .map_or(FixtureScope::Dynamic, FixtureScope::from_literal);
            }
            "autouse" => def.autouse = value.kind() == "true",
            "params" => {
                def.params = literal_len(value, source, consts)
                    .map_or(FixtureParams::Unknown, FixtureParams::Count);
            }
            "name" => {
                if let Some(alias) = string_literal(value, source) {
                    def.name = alias.to_string();
                }
            }
            _ => {}
        }
    }
    def
}

/// `(keyword, value)` pairs of a decorator in call form; empty for the
/// bare form.
fn decorator_kwargs<'a, 't>(decorator: Node<'t>, source: &'a str) -> Vec<(&'a str, Node<'t>)> {
    let mut cursor = decorator.walk();
    let Some(inner) = decorator.named_children(&mut cursor).next() else {
        return Vec::new();
    };
    if inner.kind() != "call" {
        return Vec::new();
    }
    call_kwargs(inner, source)
}

/// `(keyword, value)` pairs of a `call` node's argument list.
#[must_use]
pub fn call_kwargs<'a, 't>(call: Node<'t>, source: &'a str) -> Vec<(&'a str, Node<'t>)> {
    let Some(args) = call.child_by_field_name("arguments") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut cursor = args.walk();
    for arg in args.named_children(&mut cursor) {
        if arg.kind() != "keyword_argument" {
            continue;
        }
        let (Some(name), Some(value)) =
            (arg.child_by_field_name("name"), arg.child_by_field_name("value"))
        else {
            continue;
        };
        if let Ok(key) = name.utf8_text(source.as_bytes()) {
            out.push((key, value));
        }
    }
    out
}

/// Positional arguments of a `call` node, in order.
#[must_use]
pub fn call_positional_args(call: Node<'_>) -> Vec<Node<'_>> {
    let Some(args) = call.child_by_field_name("arguments") else {
        return Vec::new();
    };
    let mut cursor = args.walk();
    args.named_children(&mut cursor)
        .filter(|a| !matches!(a.kind(), "keyword_argument" | "comment"))
        .collect()
}

/// The names pytest fills from fixtures.
///
/// Every parameter without a default, minus a leading `self`/`cls` when
/// `skip_receiver` is set and the function sits in a class. `*args` /
/// `**kwargs` are not fixtures.
#[must_use]
pub fn parameter_names(func: Node<'_>, source: &str, skip_receiver: bool) -> Vec<String> {
    let Some(params) = func.child_by_field_name("parameters") else {
        return Vec::new();
    };
    let in_class = crate::ast::enclosing_class(func).is_some();
    let mut out = Vec::new();
    let mut cursor = params.walk();
    for (i, param) in params.named_children(&mut cursor).enumerate() {
        let name_node = match param.kind() {
            "identifier" => Some(param),
            "typed_parameter" => {
                let mut c = param.walk();
                let first = param.named_children(&mut c).next();
                first.filter(|n| n.kind() == "identifier")
            }
            _ => None,
        };
        let Some(name) = name_node.and_then(|n| n.utf8_text(source.as_bytes()).ok()) else {
            continue;
        };
        if skip_receiver && in_class && i == 0 && (name == "self" || name == "cls") {
            continue;
        }
        out.push(name.to_string());
    }
    out
}

/// The text of a plain string literal, without quotes. `None` for
/// f-strings, implicit concatenation and non-strings.
#[must_use]
pub fn string_literal<'a>(node: Node<'_>, source: &'a str) -> Option<&'a str> {
    if node.kind() != "string" {
        return None;
    }
    let mut cursor = node.walk();
    let mut content = None;
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "interpolation" => return None,
            "string_content" => content = child.utf8_text(source.as_bytes()).ok(),
            _ => {}
        }
    }
    Some(content.unwrap_or(""))
}

/// Module-level names bound exactly once to a list or tuple literal,
/// with that literal's length.
///
/// A name assigned more than once, or to anything else, is recorded as
/// unknown so a later rebinding cannot make a count wrong.
#[derive(Debug, Clone, Default)]
pub struct ModuleConstants {
    lens: HashMap<String, Option<u64>>,
}

impl ModuleConstants {
    /// Read the top-level assignments of `module`.
    #[must_use]
    pub fn from_module(module: Node<'_>, source: &str) -> Self {
        let mut lens: HashMap<String, Option<u64>> = HashMap::new();
        let empty = Self::default();
        let mut cursor = module.walk();
        for stmt in module.named_children(&mut cursor) {
            if stmt.kind() != "expression_statement" {
                continue;
            }
            let mut c = stmt.walk();
            for expr in stmt.named_children(&mut c) {
                if expr.kind() != "assignment" {
                    continue;
                }
                let (Some(left), Some(right)) =
                    (expr.child_by_field_name("left"), expr.child_by_field_name("right"))
                else {
                    continue;
                };
                if left.kind() != "identifier" {
                    continue;
                }
                let Ok(name) = left.utf8_text(source.as_bytes()) else {
                    continue;
                };
                // Only literals count; a name defined from another name
                // is not chased (it could be rebound before use).
                let len = sequence_literal_len(right, source, &empty);
                lens.entry(name.to_string()).and_modify(|v| *v = None).or_insert(len);
            }
        }
        Self { lens }
    }

    fn get(&self, name: &str) -> Option<u64> {
        self.lens.get(name).copied().flatten()
    }
}

/// The number of elements of `node` when it is a list or tuple literal,
/// or a name in `consts` bound to one. `None` for anything else —
/// comprehensions, calls, imported names, starred elements.
#[must_use]
pub fn literal_len(node: Node<'_>, source: &str, consts: &ModuleConstants) -> Option<u64> {
    if node.kind() == "identifier" {
        let name = node.utf8_text(source.as_bytes()).ok()?;
        return consts.get(name);
    }
    sequence_literal_len(node, source, consts)
}

fn sequence_literal_len(node: Node<'_>, source: &str, consts: &ModuleConstants) -> Option<u64> {
    match node.kind() {
        "list" | "tuple" | "expression_list" => {
            let mut cursor = node.walk();
            let mut n: u64 = 0;
            for child in node.named_children(&mut cursor) {
                match child.kind() {
                    "comment" => {}
                    "list_splat" | "dictionary_splat" => return None,
                    _ => n += 1,
                }
            }
            Some(n)
        }
        "parenthesized_expression" => {
            let mut cursor = node.walk();
            let inner = node.named_children(&mut cursor).find(|c| c.kind() != "comment")?;
            literal_len(inner, source, consts)
        }
        _ => None,
    }
}

/// The mark expressions that apply to `def_node` (a function or class
/// definition): its own decorators, in source order. Each returned node
/// is the decorator's expression (a `call` or an attribute chain).
#[must_use]
pub fn decorator_marks(def_node: Node<'_>) -> Vec<Node<'_>> {
    let Some(parent) = def_node.parent() else {
        return Vec::new();
    };
    if parent.kind() != "decorated_definition" {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cursor = parent.walk();
    for child in parent.named_children(&mut cursor) {
        if child.kind() == "decorator" {
            if let Some(expr) = child.named_child(0) {
                out.push(expr);
            }
        }
    }
    out
}

/// The mark expressions of a `pytestmark = ...` assignment directly in
/// `body` (a module or a class block): the value itself, or each element
/// when it is a list/tuple.
#[must_use]
pub fn pytestmark_marks<'t>(body: Node<'t>, source: &str) -> Vec<Node<'t>> {
    let mut out = Vec::new();
    let mut cursor = body.walk();
    for stmt in body.named_children(&mut cursor) {
        if stmt.kind() != "expression_statement" {
            continue;
        }
        let mut c = stmt.walk();
        for expr in stmt.named_children(&mut c) {
            if expr.kind() != "assignment" {
                continue;
            }
            let is_pytestmark =
                expr.child_by_field_name("left").and_then(|l| l.utf8_text(source.as_bytes()).ok())
                    == Some("pytestmark");
            let Some(right) = expr.child_by_field_name("right") else {
                continue;
            };
            if !is_pytestmark {
                continue;
            }
            if matches!(right.kind(), "list" | "tuple") {
                let mut rc = right.walk();
                out.extend(right.named_children(&mut rc).filter(|n| n.kind() != "comment"));
            } else {
                out.push(right);
            }
        }
    }
    out
}

/// Every mark that applies to `test_fn`: its decorators, then those of
/// each enclosing class (innermost first) and that class's `pytestmark`,
/// then the module's `pytestmark`.
#[must_use]
pub fn collect_marks<'t>(test_fn: Node<'t>, module: Node<'t>, source: &str) -> Vec<Node<'t>> {
    let mut out = decorator_marks(test_fn);
    for class in enclosing_classes(test_fn) {
        out.extend(decorator_marks(class));
        if let Some(body) = class.child_by_field_name("body") {
            out.extend(pytestmark_marks(body, source));
        }
    }
    out.extend(pytestmark_marks(module, source));
    out
}

/// Enclosing `class_definition` nodes of `node`, innermost first.
#[must_use]
pub fn enclosing_classes(node: Node<'_>) -> Vec<Node<'_>> {
    let mut out = Vec::new();
    let mut ancestor = node.parent();
    while let Some(parent) = ancestor {
        if parent.kind() == "class_definition" {
            out.push(parent);
        }
        ancestor = parent.parent();
    }
    out
}

/// Is `mark` a `pytest.mark.<name>` (or `mark.<name>`) expression, bare
/// or called? Returns the call node when called.
#[must_use]
pub fn mark_named<'t>(mark: Node<'t>, source: &str, name: &str) -> Option<Node<'t>> {
    let target = if mark.kind() == "call" { mark.child_by_field_name("function")? } else { mark };
    let mut segments = Vec::new();
    collect_segments(target, source, &mut segments)?;
    let n = segments.len();
    let matches = n >= 2 && segments[n - 1] == name && segments[n - 2] == "mark";
    matches.then_some(mark)
}

fn collect_segments<'a>(node: Node<'_>, source: &'a str, out: &mut Vec<&'a str>) -> Option<()> {
    match node.kind() {
        "identifier" => {
            out.push(node.utf8_text(source.as_bytes()).ok()?);
            Some(())
        }
        "attribute" => {
            collect_segments(node.child_by_field_name("object")?, source, out)?;
            out.push(node.child_by_field_name("attribute")?.utf8_text(source.as_bytes()).ok()?);
            Some(())
        }
        _ => None,
    }
}

/// Fixture names requested by `@pytest.mark.usefixtures("a", "b")`
/// marks among `marks`. Non-literal arguments are skipped.
#[must_use]
pub fn usefixtures_names(marks: &[Node<'_>], source: &str) -> Vec<String> {
    let mut out = Vec::new();
    for mark in marks {
        let Some(call) = mark_named(*mark, source, "usefixtures") else {
            continue;
        };
        if call.kind() != "call" {
            continue;
        }
        for arg in call_positional_args(call) {
            if let Some(name) = string_literal(arg, source) {
                out.push(name.to_string());
            }
        }
    }
    out
}

/// The `conftest.py` fixture layers of one lint run, keyed by directory.
#[derive(Debug, Default)]
pub struct FixtureIndex {
    conftests: HashMap<PathBuf, FixtureLayer>,
}

impl FixtureIndex {
    /// Find and read every `conftest.py` that applies to `files`.
    ///
    /// For each file, the walk goes from its directory up through its
    /// ancestors and stops after `root` (the config file's directory),
    /// after a directory holding `.git`, or at the filesystem root,
    /// whichever comes first. Conftests are read from disk whether or
    /// not discovery selected them, so linting a single file still sees
    /// the fixtures pytest would give it. Files are parsed in parallel.
    #[must_use]
    pub fn build(files: &[PathBuf], root: Option<&Path>) -> Self {
        let mut visited: HashSet<PathBuf> = HashSet::new();
        let mut conftest_dirs: Vec<PathBuf> = Vec::new();
        for file in files {
            let Ok(abs) = crate::config::absolutize(file) else {
                continue;
            };
            let mut dir = abs.parent();
            while let Some(d) = dir {
                if !visited.insert(d.to_path_buf()) {
                    // Seen from another file: its ancestors are too.
                    break;
                }
                if d.join("conftest.py").is_file() {
                    conftest_dirs.push(d.to_path_buf());
                }
                if root == Some(d) || d.join(".git").exists() {
                    break;
                }
                dir = d.parent();
            }
        }
        let conftests = conftest_dirs
            .into_par_iter()
            .filter_map(|dir| {
                let source = std::fs::read_to_string(dir.join("conftest.py")).ok()?;
                let tree = crate::parse::parse(&source).ok()?;
                let root = tree.root_node();
                let consts = ModuleConstants::from_module(root, &source);
                let layer = FixtureLayer::from_body(root, &source, &consts);
                Some((dir, layer))
            })
            .collect();
        Self { conftests }
    }

    /// Build an index from layers already in hand — for tests and for
    /// callers that parse conftests themselves.
    #[must_use]
    pub fn from_layers(conftests: HashMap<PathBuf, FixtureLayer>) -> Self {
        Self { conftests }
    }

    /// The conftest layers that apply to `file`, nearest directory first.
    #[must_use]
    pub fn layers_for(&self, file: &Path) -> Vec<&FixtureLayer> {
        let Ok(abs) = crate::config::absolutize(file) else {
            return Vec::new();
        };
        abs.ancestors().skip(1).filter_map(|d| self.conftests.get(d)).collect()
    }
}

/// A fixture definition located in a [`Resolver`]'s layer stack.
#[derive(Debug, Clone, Copy)]
pub struct Located<'a> {
    /// Index of the layer it was found in (0 = nearest).
    pub layer: usize,
    /// The definition.
    pub def: &'a FixtureDef,
}

/// The fixture layers one test sees, nearest first: enclosing classes,
/// the test module, then conftests from the test's directory upward.
#[derive(Debug, Default)]
pub struct Resolver<'a> {
    layers: Vec<&'a FixtureLayer>,
}

impl<'a> Resolver<'a> {
    /// A resolver over `layers`, nearest first.
    #[must_use]
    pub fn new(layers: Vec<&'a FixtureLayer>) -> Self {
        Self { layers }
    }

    /// The nearest definition of `name`.
    #[must_use]
    pub fn lookup(&self, name: &str) -> Option<Located<'a>> {
        self.lookup_from(name, 0)
    }

    /// Resolve `name` as a dependency of `requester`.
    ///
    /// pytest resolves dependencies from the test's point of view, so a
    /// conftest fixture that requests `db` gets the test module's `db`
    /// when the module overrides it. The exception is a fixture that
    /// requests its own name (`def db(db)`): that reaches the next
    /// definition further out.
    #[must_use]
    pub fn lookup_dep(&self, name: &str, requester: Located<'a>) -> Option<Located<'a>> {
        if requester.def.name == name {
            self.lookup_from(name, requester.layer + 1)
        } else {
            self.lookup(name)
        }
    }

    fn lookup_from(&self, name: &str, start: usize) -> Option<Located<'a>> {
        self.layers
            .iter()
            .enumerate()
            .skip(start)
            .find_map(|(layer, l)| l.get(name).map(|def| Located { layer, def }))
    }

    /// Names of every `autouse=True` fixture visible from this stack.
    #[must_use]
    pub fn autouse_names(&self) -> Vec<&'a str> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for layer in &self.layers {
            for def in layer.defs() {
                if def.autouse && seen.insert(def.name.as_str()) {
                    out.push(def.name.as_str());
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::parse;
    use tempfile::TempDir;

    fn layer(src: &str) -> FixtureLayer {
        let tree = parse(src).unwrap();
        let root = tree.root_node();
        let consts = ModuleConstants::from_module(root, src);
        FixtureLayer::from_body(root, src, &consts)
    }

    #[test]
    fn reads_scope_deps_autouse_params_and_name() {
        let l = layer(
            "\
import pytest

SIZES = [1, 2, 3]

@pytest.fixture(scope=\"session\")
def postgres_server():
    yield 1

@pytest.fixture
def session(database_url, request):
    return 1

@pytest.fixture(autouse=True, params=SIZES)
def sized():
    return 1

@pytest.fixture(name=\"client\", params=make())
def _client_fixture():
    return 1

def not_a_fixture(x):
    return x
",
        );
        let pg = l.get("postgres_server").unwrap();
        assert_eq!(pg.scope, FixtureScope::Session);
        assert!(pg.deps.is_empty());
        let session = l.get("session").unwrap();
        assert_eq!(session.scope, FixtureScope::Function);
        assert_eq!(session.deps, vec!["database_url".to_string(), "request".to_string()]);
        let sized = l.get("sized").unwrap();
        assert!(sized.autouse);
        assert_eq!(sized.params, FixtureParams::Count(3));
        let client = l.get("client").unwrap();
        assert_eq!(client.params, FixtureParams::Unknown);
        assert!(l.get("_client_fixture").is_none());
        assert!(l.get("not_a_fixture").is_none());
        assert_eq!(l.defs().len(), 4);
    }

    #[test]
    fn dynamic_scope_is_treated_as_possibly_per_test() {
        let l = layer("@pytest.fixture(scope=pick_scope)\ndef f():\n    pass\n");
        let f = l.get("f").unwrap();
        assert_eq!(f.scope, FixtureScope::Dynamic);
        assert!(f.scope.may_run_per_test());
        assert!(!FixtureScope::Session.may_run_per_test());
    }

    #[test]
    fn module_constants_track_literals_and_forget_rebound_names() {
        let src = "A = [1, 2]\nB = (1, 2, 3)\nC = [x for x in y]\nD = [1]\nD = [1, 2]\nE = 1, 2\n";
        let tree = parse(src).unwrap();
        let c = ModuleConstants::from_module(tree.root_node(), src);
        assert_eq!(c.get("A"), Some(2));
        assert_eq!(c.get("B"), Some(3));
        assert_eq!(c.get("C"), None);
        assert_eq!(c.get("D"), None, "rebound name is unknown");
        assert_eq!(c.get("E"), Some(2));
        assert_eq!(c.get("missing"), None);
    }

    #[test]
    fn resolver_prefers_nearer_layers_and_self_named_deps_reach_outward() {
        let near = layer("@pytest.fixture\ndef db(db):\n    return db\n");
        let far = layer(
            "@pytest.fixture(scope=\"session\")\ndef db(engine):\n    pass\n\
             @pytest.fixture(autouse=True)\ndef auto():\n    pass\n",
        );
        let r = Resolver::new(vec![&near, &far]);
        let db = r.lookup("db").unwrap();
        assert_eq!(db.layer, 0);
        let outer = r.lookup_dep("db", db).unwrap();
        assert_eq!(outer.layer, 1);
        assert_eq!(outer.def.deps, vec!["engine".to_string()]);
        assert!(r.lookup_dep("db", outer).is_none());
        assert_eq!(r.autouse_names(), vec!["auto"]);
    }

    #[test]
    fn index_reads_conftests_from_file_dir_up_to_root() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join(".git")).unwrap();
        let deep = root.join("tests").join("db");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(root.join("conftest.py"), "@pytest.fixture\ndef top():\n    pass\n")
            .unwrap();
        std::fs::write(
            root.join("tests").join("conftest.py"),
            "@pytest.fixture\ndef mid():\n    pass\n",
        )
        .unwrap();
        let test_file = deep.join("test_x.py");
        std::fs::write(&test_file, "def test_x():\n    pass\n").unwrap();

        let index = FixtureIndex::build(std::slice::from_ref(&test_file), None);
        let layers = index.layers_for(&test_file);
        let names: Vec<&str> =
            layers.iter().flat_map(|l| l.defs().iter().map(|d| d.name.as_str())).collect();
        assert_eq!(names, vec!["mid", "top"], "nearest conftest first");
    }

    #[test]
    fn marks_include_class_decorators_and_pytestmark() {
        let src = "\
import pytest

pytestmark = [pytest.mark.usefixtures(\"from_module\")]

@pytest.mark.usefixtures(\"from_class\")
class TestX:
    pytestmark = pytest.mark.usefixtures(\"from_class_body\")

    @pytest.mark.usefixtures(\"from_test\", name_var)
    def test_x(self):
        pass
";
        let tree = parse(src).unwrap();
        let root = tree.root_node();
        let mut test_fn = None;
        let _ = crate::ast::walk_descendants::<()>(root, |n| {
            if n.kind() == "function_definition" {
                test_fn = Some(n);
            }
            std::ops::ControlFlow::Continue(())
        });
        let marks = collect_marks(test_fn.unwrap(), root, src);
        assert_eq!(
            usefixtures_names(&marks, src),
            vec!["from_test", "from_class", "from_class_body", "from_module"]
        );
    }

    #[test]
    fn parameter_names_skip_receiver_defaults_and_splats() {
        let src =
            "class TestX:\n    def test_x(self, a, b: int, c=1, *args, **kw):\n        pass\n";
        let tree = parse(src).unwrap();
        let mut func = None;
        let _ = crate::ast::walk_descendants::<()>(tree.root_node(), |n| {
            if n.kind() == "function_definition" {
                func = Some(n);
            }
            std::ops::ControlFlow::Continue(())
        });
        assert_eq!(parameter_names(func.unwrap(), src, true), vec!["a", "b"]);
    }
}
