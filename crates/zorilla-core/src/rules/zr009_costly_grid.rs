//! `ZR009 costly-grid` — a parametrize grid that sets up a costly fixture
//! for every case. Off by default.
//!
//! # Rule
//!
//! The user names the fixtures that are expensive to build
//! (`[tool.zorilla.rules.ZR009] costly_fixtures = ["seeded_db"]`).
//! For every test the rule:
//!
//! 1. counts its cases: the product of every `@pytest.mark.parametrize`
//!    on the test, its enclosing classes and `pytestmark`, times the
//!    `params=` length of every fixture it pulls in (see
//!    [`crate::pytest_fixtures::literal_len`] for what counts). A module
//!    that defines its own `pytest_generate_tests` makes its tests'
//!    counts unknown;
//! 2. follows the fixtures the test requests (parameters,
//!    `usefixtures`, visible `autouse` fixtures, `getfixturevalue`)
//!    through the test module and the `conftest.py` files above it
//!    ([`crate::pytest_fixtures`]) to a costly fixture whose **own** setup
//!    can run per case: it is function-scoped, its scope cannot be read,
//!    or it or a dependency is parametrized. Function-scoped wrappers in
//!    between do not make a shared costly fixture per case;
//! 3. fires when such a fixture is reached and the count exceeds
//!    `max_costly_cases` (default 8). When the count is unknown it emits
//!    a [`Severity::Note`] instead, which `stats` / `overview` show and
//!    `check` does not gate on.
//!
//! A second check fires regardless of the count: a test parameter that
//! reaches such a fixture but that the test only passes into a
//! constructor call inside `with pytest.raises(...)`.
//!
//! **Reported location**: the `def` line for the grid check; the
//! parameter in the signature for the `pytest.raises` check.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::ops::ControlFlow;

use tree_sitter::Node;

use crate::ast::{
    call_final_name, call_kwargs, call_positional_args, enclosing_classes, iter_test_functions,
    string_literal, walk_descendants,
};
use crate::pytest_fixtures::{
    collect_marks, fixture_parameters, literal_len, mark_named, usefixtures_names, FixtureLayer,
    FixtureParams, FixtureScope, Located, ModuleConstants, Resolver,
};
use crate::report::{Finding, Severity};
use crate::rules::{Context, Rule, RuleConfig};

/// The registered ZR009 rule instance.
pub static ZR009_COSTLY_GRID: CostlyGridRule = CostlyGridRule;

/// Zero-sized rule struct implementing [`Rule`] for ZR009.
pub struct CostlyGridRule;

impl Rule for CostlyGridRule {
    fn code(&self) -> &'static str {
        "ZR009"
    }

    fn name(&self) -> &'static str {
        "costly-grid"
    }

    fn default_enabled(&self) -> bool {
        false
    }

    fn note_label(&self) -> Option<&'static str> {
        Some("unknown grid size")
    }

    fn needs_fixture_index(&self, config: &RuleConfig) -> bool {
        !config.zr009.costly_fixtures.is_empty()
    }

    fn doc(&self) -> &'static str {
        include_str!("../../../../docs/src/rules/ZR009.md")
    }

    fn check(&self, ctx: &Context<'_>, out: &mut Vec<Finding>) {
        let cfg = &ctx.config.zr009;
        if cfg.costly_fixtures.is_empty() {
            return;
        }
        let root = ctx.tree.root_node();
        let consts = ModuleConstants::from_module(root, ctx.source);
        let module_layer = FixtureLayer::from_body(root, ctx.source, &consts);
        let conftest_layers = ctx.fixtures.map(|i| i.layers_for(ctx.file)).unwrap_or_default();
        let generates_tests = defines_function(root, ctx.source, "pytest_generate_tests");

        // Each class body is read once, however many tests it holds.
        let mut class_layers: HashMap<usize, FixtureLayer> = HashMap::new();
        let tests: Vec<Node<'_>> = iter_test_functions(ctx.tree, ctx.source).collect();
        for test_fn in &tests {
            for class in enclosing_classes(*test_fn) {
                class_layers.entry(class.id()).or_insert_with(|| {
                    class.child_by_field_name("body").map_or_else(FixtureLayer::default, |body| {
                        FixtureLayer::from_body(body, ctx.source, &consts)
                    })
                });
            }
        }

        for test_fn in tests {
            let mut layers: Vec<&FixtureLayer> = enclosing_classes(test_fn)
                .iter()
                .filter_map(|c| class_layers.get(&c.id()))
                .collect();
            layers.push(&module_layer);
            layers.extend(conftest_layers.iter().copied());
            let resolver = Resolver::new(layers);

            let test = TestShape::read(test_fn, root, ctx.source, &consts, &resolver);
            let graph = Graph {
                resolver: &resolver,
                overridden: &test.direct_values,
                parametrized: &test.parametrized,
            };

            let cases = if generates_tests { None } else { test.grid_cases(&graph) };
            // An unknown count is never a finding, but a test that reaches
            // a per-case costly fixture through it gets a note, which
            // `stats` and `overview` show and `check` does not gate on.
            let report = match cases {
                Some(n) if n > cfg.max_costly_cases => Some((Severity::Warning, Some(n))),
                None => Some((Severity::Note, None)),
                Some(_) => None,
            };
            if let Some((severity, cases)) = report {
                if let Some(hit) = graph.costly_path(&test.requests, &cfg.costly_fixtures) {
                    let start = test_fn.start_position();
                    out.push(Finding {
                        code: self.code(),
                        message: cases
                            .map_or_else(|| unknown_grid_message(&hit), |n| grid_message(n, &hit)),
                        file: ctx.file.to_path_buf(),
                        line: start.row + 1,
                        column: start.column + 1,
                        severity,
                    });
                }
            }

            for (name, node) in &test.fixture_params {
                let Some(hit) = graph.costly_path(std::slice::from_ref(name), &cfg.costly_fixtures)
                else {
                    continue;
                };
                let Some(body) = test_fn.child_by_field_name("body") else {
                    continue;
                };
                if only_passed_into_raises(body, name, ctx.source) {
                    let start = node.start_position();
                    out.push(Finding {
                        code: self.code(),
                        message: raises_message(name, &hit.path),
                        file: ctx.file.to_path_buf(),
                        line: start.row + 1,
                        column: start.column + 1,
                        severity: Severity::Warning,
                    });
                }
            }
        }
    }
}

/// What one test asks pytest for.
struct TestShape<'t> {
    /// Rows of each `parametrize` mark; `None` when not countable.
    dimensions: Vec<Option<u64>>,
    /// Names given values directly by `parametrize` (not `indirect`):
    /// pytest uses the value, not a fixture, wherever the name is asked
    /// for in this test's closure.
    direct_values: HashSet<String>,
    /// Every name a `parametrize` mark names, direct or `indirect`. pytest
    /// ignores a fixture's own `params=` when a mark parametrizes it.
    parametrized: HashSet<String>,
    /// Fixture names requested: parameters, `usefixtures`, autouse.
    requests: Vec<String>,
    /// Parameters that request a fixture, with their signature node.
    fixture_params: Vec<(String, Node<'t>)>,
}

impl<'t> TestShape<'t> {
    fn read(
        test_fn: Node<'t>,
        module: Node<'t>,
        source: &str,
        consts: &ModuleConstants,
        resolver: &Resolver<'_>,
    ) -> Self {
        let marks = collect_marks(test_fn, module, source);
        let mut dimensions = Vec::new();
        let mut direct_values = HashSet::new();
        let mut parametrized = HashSet::new();
        for mark in &marks {
            if let Some(call) = mark_named(*mark, source, "parametrize") {
                let dim = read_parametrize(call, source, consts);
                dimensions.push(dim.rows);
                direct_values.extend(dim.direct_names);
                parametrized.extend(dim.names);
            }
        }

        let fixture_params: Vec<(String, Node<'t>)> = fixture_parameters(test_fn, source, true)
            .into_iter()
            .filter(|(name, _)| !direct_values.contains(name))
            .collect();

        let mut requests: Vec<String> = fixture_params.iter().map(|(n, _)| n.clone()).collect();
        requests.extend(usefixtures_names(&marks, source));
        requests.extend(resolver.autouse_names().into_iter().map(str::to_string));
        requests.retain(|n| !direct_values.contains(n));

        Self { dimensions, direct_values, parametrized, requests, fixture_params }
    }

    /// Product of every grid dimension and every fixture `params=` in the
    /// closure; `None` when any factor is unknown.
    fn grid_cases(&self, graph: &Graph<'_, '_>) -> Option<u64> {
        let mut cases: u64 = 1;
        for rows in &self.dimensions {
            cases = cases.saturating_mul((*rows)?);
        }
        for located in graph.closure(&self.requests) {
            // A dispatching fixture's `params=` already counts one case
            // per alternative. If an alternative fans out further, the
            // total is a sum, not a product: leave it unknown.
            let alternatives: Vec<String> = located.def.dispatch.clone();
            if !alternatives.is_empty()
                && graph.closure(&alternatives).iter().any(|l| l.def.params != FixtureParams::None)
            {
                return None;
            }
            if self.parametrized.contains(&located.def.name) {
                continue;
            }
            match located.def.params {
                FixtureParams::None => {}
                FixtureParams::Count(n) => cases = cases.saturating_mul(n),
                FixtureParams::Unknown => return None,
            }
        }
        Some(cases)
    }
}

/// One `@pytest.mark.parametrize(...)`.
struct Dimension {
    rows: Option<u64>,
    /// Every argname.
    names: Vec<String>,
    /// Argnames not routed through a fixture by `indirect`.
    direct_names: Vec<String>,
}

fn read_parametrize(mark: Node<'_>, source: &str, consts: &ModuleConstants) -> Dimension {
    if mark.kind() != "call" {
        return Dimension { rows: None, names: Vec::new(), direct_names: Vec::new() };
    }
    let positional = call_positional_args(mark);
    let kwargs = call_kwargs(mark, source);
    let kwarg = |key: &str| kwargs.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);

    let names = positional
        .first()
        .copied()
        .or_else(|| kwarg("argnames"))
        .map(|n| argnames(n, source))
        .unwrap_or_default();
    // Each element of argvalues is one row, whether it is a scalar for a
    // single name or a tuple for `"a,b"`.
    let rows = positional
        .get(1)
        .copied()
        .or_else(|| kwarg("argvalues"))
        .and_then(|v| literal_len(v, source, consts));

    let indirect: HashSet<String> = match kwarg("indirect") {
        Some(v) if v.kind() == "true" => names.iter().cloned().collect(),
        Some(v) if matches!(v.kind(), "list" | "tuple") => {
            let mut cursor = v.walk();
            v.named_children(&mut cursor)
                .filter_map(|n| string_literal(n, source))
                .map(str::to_string)
                .collect()
        }
        _ => HashSet::new(),
    };
    let direct_names = names.iter().filter(|n| !indirect.contains(*n)).cloned().collect();
    Dimension { rows, names, direct_names }
}

/// `"a, b"` or `["a", "b"]` / `("a", "b")` → names.
fn argnames(node: Node<'_>, source: &str) -> Vec<String> {
    if let Some(text) = string_literal(node, source) {
        return text
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
    }
    if matches!(node.kind(), "list" | "tuple") {
        let mut cursor = node.walk();
        return node
            .named_children(&mut cursor)
            .filter_map(|n| string_literal(n, source))
            .map(str::to_string)
            .collect();
    }
    Vec::new()
}

/// A top-level `def <name>` in `module`?
fn defines_function(module: Node<'_>, source: &str, name: &str) -> bool {
    let mut cursor = module.walk();
    let found = module.named_children(&mut cursor).any(|child| {
        let func = if child.kind() == "decorated_definition" {
            child.child_by_field_name("definition")
        } else {
            Some(child)
        };
        func.filter(|f| f.kind() == "function_definition")
            .and_then(|f| f.child_by_field_name("name"))
            .and_then(|n| n.utf8_text(source.as_bytes()).ok())
            == Some(name)
    });
    found
}

/// One step of a fixture chain: the name and, when the module or a
/// conftest defines it, where.
#[derive(Clone, Copy)]
struct Step<'a, 'n> {
    name: &'n str,
    def: Option<Located<'a>>,
}

/// A chain from the test to a costly fixture whose setup can repeat per
/// case.
struct CostlyHit {
    /// Names from the first request to the costly fixture inclusive.
    path: Vec<String>,
    /// The costly fixture is plainly function-scoped (no `params=`, not
    /// parametrized by the test), so a wider scope is a possible fix.
    widen: bool,
}

/// The fixture graph as one test sees it.
struct Graph<'a, 'o> {
    resolver: &'a Resolver<'a>,
    /// Names the test gives values directly: not fixtures in its chain.
    overridden: &'o HashSet<String>,
    /// Every name a `parametrize` mark of the test names.
    parametrized: &'o HashSet<String>,
}

impl<'a> Graph<'a, '_> {
    fn resolve<'n>(&self, name: &'n str, requester: Option<Located<'a>>) -> Step<'a, 'n> {
        let def = match requester {
            Some(r) => self.resolver.lookup_dep(name, r),
            None => self.resolver.lookup(name),
        };
        Step { name, def }
    }

    /// Everything `step` may request: its fixed dependencies and its
    /// `getfixturevalue(request.param)` alternatives.
    fn deps(&self, step: Step<'a, '_>) -> Vec<Step<'a, 'a>> {
        let Some(located) = step.def else {
            return Vec::new();
        };
        let mut out = self.fixed_deps(step);
        out.extend(
            located
                .def
                .dispatch
                .iter()
                .filter(|d| !self.overridden.contains(d.as_str()))
                .map(|d| self.resolve(d.as_str(), Some(located))),
        );
        out
    }

    /// The dependencies `step` requests in every case.
    fn fixed_deps(&self, step: Step<'a, '_>) -> Vec<Step<'a, 'a>> {
        let Some(located) = step.def else {
            return Vec::new();
        };
        located
            .def
            .deps
            .iter()
            .filter(|d| !self.overridden.contains(d.as_str()))
            .map(|d| self.resolve(d.as_str(), Some(located)))
            .collect()
    }

    /// Every defined fixture reachable from `requests` through fixed
    /// dependencies, each once. `getfixturevalue(request.param)`
    /// alternatives are left out: each case gets only one of them, so
    /// their `params=` do not multiply (see [`TestShape::grid_cases`]).
    fn closure(&self, requests: &[String]) -> Vec<Located<'a>> {
        let mut seen: HashSet<(usize, &str)> = HashSet::new();
        let mut out = Vec::new();
        let mut queue: VecDeque<Step<'a, '_>> =
            requests.iter().map(|r| self.resolve(r, None)).collect();
        while let Some(step) = queue.pop_front() {
            let Some(located) = step.def else {
                continue;
            };
            if !seen.insert((located.layer, located.def.name.as_str())) {
                continue;
            }
            out.push(located);
            queue.extend(self.fixed_deps(step));
        }
        out
    }

    /// Is this fixture parametrized for the test — its own `params=`, or
    /// named by one of the test's `parametrize` marks (`indirect`)?
    fn is_parametrized(&self, step: Step<'a, '_>) -> bool {
        self.parametrized.contains(step.name)
            || step.def.is_some_and(|l| l.def.params != FixtureParams::None)
    }

    /// Can the costly fixture `step`'s own setup run once per case?
    ///
    /// `Some(widen)` when it can: it is function-scoped, its scope cannot
    /// be read (or its definition is not visible), or it — or a fixture it
    /// depends on — is parametrized, so pytest builds one instance per
    /// parameter whatever its scope. `None` when its setup is shared.
    /// Function-scoped wrappers between the test and it do not count:
    /// they re-run only their own body.
    fn costly_per_case(&self, step: Step<'a, '_>) -> Option<bool> {
        let Some(located) = step.def else {
            return Some(false);
        };
        let parametrized = self.is_parametrized(step)
            || self.closure_of(step).into_iter().any(|dep| self.is_parametrized(dep));
        match located.def.scope {
            FixtureScope::Function => Some(!parametrized),
            FixtureScope::Dynamic => Some(false),
            _ => parametrized.then_some(false),
        }
    }

    /// The fixtures `step` depends on, transitively (not itself).
    fn closure_of(&self, step: Step<'a, '_>) -> Vec<Step<'a, 'a>> {
        let mut seen: HashSet<(&str, Option<usize>)> = HashSet::new();
        let mut out = Vec::new();
        let mut queue: VecDeque<Step<'a, 'a>> = self.deps(step).into();
        while let Some(dep) = queue.pop_front() {
            if !seen.insert((dep.name, dep.def.map(|l| l.layer))) {
                continue;
            }
            out.push(dep);
            queue.extend(self.deps(dep));
        }
        out
    }

    /// The shortest chain from `requests` to a costly fixture whose own
    /// setup can run per case ([`Self::costly_per_case`]).
    fn costly_path(&self, requests: &[String], costly: &HashSet<String>) -> Option<CostlyHit> {
        let mut parents: HashMap<PathKey<'_>, Option<PathKey<'_>>> = HashMap::new();
        let mut queue: VecDeque<Step<'a, '_>> = VecDeque::new();
        for r in requests {
            let step = self.resolve(r, None);
            if parents.insert(key_of(step), None).is_none() {
                queue.push_back(step);
            }
        }
        while let Some(step) = queue.pop_front() {
            if costly.contains(step.name) {
                if let Some(widen) = self.costly_per_case(step) {
                    return Some(CostlyHit { path: unwind(&parents, key_of(step)), widen });
                }
                continue;
            }
            for dep in self.deps(step) {
                if let Entry::Vacant(e) = parents.entry(key_of(dep)) {
                    e.insert(Some(key_of(step)));
                    queue.push_back(dep);
                }
            }
        }
        None
    }
}

type PathKey<'k> = (&'k str, Option<usize>);

fn key_of<'k>(step: Step<'_, 'k>) -> PathKey<'k> {
    (step.name, step.def.map(|l| l.layer))
}

fn unwind<'k>(
    parents: &HashMap<PathKey<'k>, Option<PathKey<'k>>>,
    mut key: PathKey<'k>,
) -> Vec<String> {
    let mut path = vec![key.0.to_string()];
    while let Some(Some(parent)) = parents.get(&key) {
        path.push(parent.0.to_string());
        key = *parent;
    }
    path.reverse();
    path
}

/// `"… reach costly fixture X via a → b"` or `"… set up costly fixture X"`.
fn chain_phrase(path: &[String]) -> String {
    let (costly, via) = path.split_last().map_or(("?", &[][..]), |(c, v)| (c.as_str(), v));
    if via.is_empty() {
        format!("each set up costly fixture {costly}")
    } else {
        format!("reach costly fixture {costly} via {}", via.join(" → "))
    }
}

/// `"64 cases reach costly fixture seeded_db via …; <advice>"`.
fn grid_message(cases: u64, hit: &CostlyHit) -> String {
    let mut msg = format!("{cases} cases {}", chain_phrase(&hit.path));
    msg.push_str(
        "; test the rule as a plain function and keep one wiring case on the costly fixture",
    );
    if hit.widen {
        if let Some(costly) = hit.path.last() {
            let _ = write!(msg, ", or give {costly} a wider scope");
        }
    }
    msg
}

/// The note for a test that reaches a per-case costly fixture through a
/// grid whose size cannot be read.
fn unknown_grid_message(hit: &CostlyHit) -> String {
    format!(
        "unknown grid size: the test's cases {} but zorilla cannot count them statically",
        chain_phrase(&hit.path)
    )
}

fn raises_message(param: &str, path: &[String]) -> String {
    let costly = path.last().map_or("?", String::as_str);
    let mut msg = if path.len() <= 1 {
        format!("costly fixture {costly}")
    } else {
        format!("fixture {param} reaches costly fixture {costly}")
    };
    if path.len() > 2 {
        let _ = write!(msg, " via {}", path[1..path.len() - 1].join(" → "));
    }
    msg.push_str(if path.len() <= 1 { " is" } else { " but is" });
    msg.push_str(
        " only passed into a constructor expected to raise; pass a stub and drop the fixture",
    );
    msg
}

/// Is every use of `name` in `body` an argument to a constructor call
/// ([`is_constructor_call`]) inside the body of a `with pytest.raises(...)`
/// block, with at least one use?
fn only_passed_into_raises(body: Node<'_>, name: &str, source: &str) -> bool {
    let mut uses = 0usize;
    let all_ok = walk_descendants(body, |node| {
        if node.kind() != "identifier" || node.utf8_text(source.as_bytes()).ok() != Some(name) {
            return ControlFlow::Continue(());
        }
        let Some(parent) = node.parent() else {
            return ControlFlow::Continue(());
        };
        // `x.name` and `f(name=...)` are other names, not this one.
        let is_attr_name =
            parent.kind() == "attribute" && parent.child_by_field_name("attribute") == Some(node);
        let is_kwarg_name =
            parent.kind() == "keyword_argument" && parent.child_by_field_name("name") == Some(node);
        if is_attr_name || is_kwarg_name {
            return ControlFlow::Continue(());
        }
        uses += 1;
        let arg_list =
            if parent.kind() == "keyword_argument" { parent.parent() } else { Some(parent) };
        let into_constructor = arg_list
            .filter(|a| a.kind() == "argument_list")
            .and_then(|a| a.parent())
            .is_some_and(|call| is_constructor_call(call, source));
        if into_constructor && inside_raises_block(node, body, source) {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        }
    })
    .is_continue();
    all_ok && uses > 0
}

/// Does `call` build an object: `Repo(...)`, `models.Repo(...)`,
/// `Repo.from_session(...)`, `cls(...)` or `cls.build(...)`?
///
/// The raises check only trusts this shape. A constructor that rejects
/// its arguments raises before it touches the fixture; a function or
/// method handed a connection may raise *through* it (a query timeout),
/// and then the fixture is the point of the test.
fn is_constructor_call(call: Node<'_>, source: &str) -> bool {
    let Some(func) = call.child_by_field_name("function") else {
        return false;
    };
    let class_like = |n: Node<'_>| {
        n.utf8_text(source.as_bytes())
            .is_ok_and(|t| t == "cls" || t.starts_with(|c: char| c.is_ascii_uppercase()))
    };
    match func.kind() {
        "identifier" => class_like(func),
        "attribute" => {
            func.child_by_field_name("attribute").is_some_and(class_like)
                || func
                    .child_by_field_name("object")
                    .filter(|o| o.kind() == "identifier")
                    .is_some_and(class_like)
        }
        _ => false,
    }
}

/// Is `node` in the body (not the header) of a `with` whose item is a
/// call to `...raises(...)`, below `stop`?
fn inside_raises_block(node: Node<'_>, stop: Node<'_>, source: &str) -> bool {
    let mut child = node;
    let mut ancestor = node.parent();
    while let Some(a) = ancestor {
        if a.id() == stop.id() {
            return false;
        }
        if a.kind() == "with_statement" && a.child_by_field_name("body") == Some(child) {
            let mut found = false;
            let _ = walk_descendants::<()>(a, |n| {
                if n.kind() == "with_item" {
                    if let Some(v) = n.child_by_field_name("value") {
                        let call =
                            if v.kind() == "as_pattern" { v.named_child(0) } else { Some(v) };
                        if call.is_some_and(|c| {
                            c.kind() == "call" && call_final_name(c, source) == Some("raises")
                        }) {
                            found = true;
                        }
                    }
                }
                if n.kind() == "block" {
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(())
            });
            if found {
                return true;
            }
        }
        child = a;
        ancestor = a.parent();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::parse::parse;
    use crate::suppress::Suppressions;
    use std::path::Path;

    fn run(src: &str, costly: &[&str]) -> Vec<Finding> {
        let mut config = Config::default().rule_config();
        config.zr009.costly_fixtures = costly.iter().map(|s| (*s).to_string()).collect();
        let tree = parse(src).unwrap();
        let suppressions = Suppressions::empty();
        let ctx = Context {
            file: Path::new("test_example.py"),
            source: src,
            tree: &tree,
            config: &config,
            suppressions: &suppressions,
            fixtures: None,
        };
        let mut out = Vec::new();
        ZR009_COSTLY_GRID.check(&ctx, &mut out);
        out
    }

    const CHAIN: &str = "\
import pytest

@pytest.fixture(scope=\"session\")
def postgres_server():
    yield object()

@pytest.fixture(scope=\"session\")
def database_url(postgres_server):
    return \"url\"

@pytest.fixture
def session(database_url):
    return object()

@pytest.fixture
def seeded_db(session):
    return session
";

    fn grid(costly_fixture_request: &str, extra: &str) -> String {
        format!(
            "{CHAIN}{extra}
KINDS = [\"a\", \"b\", \"c\", \"d\"]

@pytest.mark.parametrize(\"kind\", KINDS)
@pytest.mark.parametrize(\"held\", [1, 2, 3, 4])
@pytest.mark.parametrize(\"wanted\", (1, 2, 3, 4))
def test_grid({costly_fixture_request}, kind, held, wanted):
    pass
"
        )
    }

    fn findings(out: &[Finding]) -> Vec<&Finding> {
        out.iter().filter(|f| f.severity != Severity::Note).collect()
    }

    fn notes(out: &[Finding]) -> Vec<&Finding> {
        out.iter().filter(|f| f.severity == Severity::Note).collect()
    }

    #[test]
    fn flags_a_grid_over_a_function_scoped_costly_fixture_and_suggests_a_wider_scope() {
        let out = run(&grid("seeded_db", ""), &["seeded_db"]);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(
            out[0].message,
            "64 cases each set up costly fixture seeded_db; test the rule as a plain function \
             and keep one wiring case on the costly fixture, or give seeded_db a wider scope"
        );
        assert_eq!(out[0].severity, Severity::Warning);
        assert_eq!(out[0].line, 24, "points at the def line");
    }

    #[test]
    fn names_the_chain_down_to_a_deeper_costly_fixture() {
        let out = run(&grid("seeded_db", ""), &["session"]);
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(
            out[0].message.starts_with("64 cases reach costly fixture session via seeded_db;"),
            "{}",
            out[0].message
        );
    }

    #[test]
    fn session_scoped_costly_fixture_behind_function_scoped_wrappers_is_not_flagged() {
        // The wrappers re-run per case, but postgres_server is set up once
        // per session: the grid does not repeat the costly setup.
        assert!(run(&grid("seeded_db", ""), &["postgres_server"]).is_empty());
        assert!(run(&grid("database_url", ""), &["postgres_server"]).is_empty());
    }

    #[test]
    fn shared_costly_fixture_counts_when_parametrized_or_fed_by_params() {
        // Own params: one instance per param, whatever the scope.
        let own = grid(
            "pg",
            "
@pytest.fixture(scope=\"session\", params=[\"14\", \"16\"])
def pg(request):
    return request.param
",
        );
        let out = run(&own, &["pg"]);
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(out[0].message.starts_with("128 cases each set up costly fixture pg;"));
        assert!(!out[0].message.contains("wider scope"), "{}", out[0].message);

        // A dependency with params re-creates it per param too.
        let dep = grid(
            "pg",
            "
@pytest.fixture(scope=\"session\", params=[\"14\", \"16\"])
def version(request):
    return request.param

@pytest.fixture(scope=\"session\")
def pg(version):
    return version
",
        );
        assert_eq!(run(&dep, &["pg"]).len(), 1);
    }

    #[test]
    fn silent_without_costly_fixtures_configured() {
        assert!(run(&grid("seeded_db", ""), &[]).is_empty());
    }

    #[test]
    fn at_threshold_is_not_flagged() {
        let src = format!(
            "{CHAIN}
@pytest.mark.parametrize(\"a\", [1, 2])
@pytest.mark.parametrize(\"b\", [1, 2, 3, 4])
def test_grid(seeded_db, a, b):
    pass
"
        );
        assert!(run(&src, &["seeded_db"]).is_empty());
    }

    #[test]
    fn multi_name_argnames_count_rows_and_are_not_fixtures() {
        let src = format!(
            "{CHAIN}
@pytest.mark.parametrize(\"session, b\", [(1, 2), (3, 4), (5, 6)])
@pytest.mark.parametrize(\"c\", [1, 2, 3])
def test_grid(seeded_db, session, b, c):
    pass
"
        );
        // `session` is given a value directly, so seeded_db's dependency
        // on the session fixture is cut.
        assert!(run(&src, &["session"]).is_empty());
        let reached = run(&src, &["seeded_db"]);
        assert_eq!(reached.len(), 1);
        assert!(reached[0].message.starts_with("9 cases each set up costly fixture seeded_db;"));
    }

    #[test]
    fn indirect_parametrize_is_a_grid_dimension_and_keeps_the_fixture() {
        let src = format!(
            "{CHAIN}
@pytest.mark.parametrize(\"seeded_db\", [1, 2, 3], indirect=True)
@pytest.mark.parametrize(\"c\", [1, 2, 3])
def test_grid(seeded_db, c):
    pass
"
        );
        let out = run(&src, &["seeded_db"]);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.starts_with("9 cases"));
    }

    #[test]
    fn indirect_parametrize_replaces_the_fixtures_own_params() {
        // pytest ignores `params=` on a fixture a mark parametrizes, so
        // this is 3 x 3 = 9 cases, not 3 x 2 x 3.
        let src = format!(
            "{CHAIN}
@pytest.fixture(params=[\"x\", \"y\"])
def flavoured_db(seeded_db, request):
    return request.param

@pytest.mark.parametrize(\"flavoured_db\", [1, 2, 3], indirect=[\"flavoured_db\"])
@pytest.mark.parametrize(\"c\", [1, 2, 3])
def test_grid(flavoured_db, c):
    pass
"
        );
        let out = run(&src, &["session"]);
        assert_eq!(out.len(), 1);
        assert!(
            out[0]
                .message
                .starts_with("9 cases reach costly fixture session via flavoured_db → seeded_db;"),
            "{}",
            out[0].message
        );
    }

    #[test]
    fn unresolvable_argvalues_give_a_note_not_a_finding() {
        for values in ["IMPORTED", "[x for x in A if x]", "make_cases()", "[*A, 1]"] {
            let src = format!(
                "{CHAIN}
from cases import IMPORTED

@pytest.mark.parametrize(\"a\", {values})
@pytest.mark.parametrize(\"b\", [1, 2, 3, 4, 5, 6, 7, 8, 9])
def test_grid(seeded_db, a, b):
    pass
"
            );
            let out = run(&src, &["seeded_db"]);
            assert!(findings(&out).is_empty(), "{values} must not count");
            let notes = notes(&out);
            assert_eq!(notes.len(), 1, "{values}: {out:?}");
            assert_eq!(
                notes[0].message,
                "unknown grid size: the test's cases each set up costly fixture seeded_db \
                 but zorilla cannot count them statically"
            );
        }
    }

    #[test]
    fn no_note_without_a_per_case_costly_fixture() {
        let src = format!(
            "{CHAIN}
@pytest.mark.parametrize(\"a\", make_cases())
def test_grid(database_url, a):
    pass
"
        );
        assert!(run(&src, &["seeded_db", "postgres_server"]).is_empty());
    }

    #[test]
    fn countable_shapes_beyond_literals_are_counted() {
        for (values, cases) in [
            ("list(KINDS)", 36),
            ("sorted(KINDS)", 36),
            ("[k.upper() for k in KINDS]", 36),
            ("[(k, n) for k in KINDS for n in (1, 2)]", 72),
            ("BY_NAME.values()", 27),
            ("list(BY_NAME.items())", 27),
        ] {
            let src = format!(
                "{CHAIN}
KINDS = (\"a\", \"b\", \"c\", \"d\")
BY_NAME = {{\"x\": 1, \"y\": 2, \"z\": 3}}

@pytest.mark.parametrize(\"a\", {values})
@pytest.mark.parametrize(\"b\", [1, 2, 3, 4, 5, 6, 7, 8, 9])
def test_grid(seeded_db, a, b):
    pass
"
            );
            let out = run(&src, &["seeded_db"]);
            assert_eq!(out.len(), 1, "{values}: {out:?}");
            assert!(
                out[0].message.starts_with(&format!("{cases} cases ")),
                "{values}: {}",
                out[0].message
            );
        }
    }

    #[test]
    fn module_pytest_generate_tests_makes_count_unknown() {
        let src = format!(
            "{CHAIN}
def pytest_generate_tests(metafunc):
    pass

@pytest.mark.parametrize(\"a\", [1, 2, 3])
@pytest.mark.parametrize(\"b\", [1, 2, 3])
def test_grid(seeded_db, a, b):
    pass
"
        );
        let out = run(&src, &["seeded_db"]);
        assert!(findings(&out).is_empty());
        assert_eq!(notes(&out).len(), 1);
    }

    #[test]
    fn class_level_parametrize_and_fixture_params_multiply() {
        let src = format!(
            "{CHAIN}
@pytest.fixture(params=[\"x\", \"y\"])
def flavour(request):
    return request.param

@pytest.mark.parametrize(\"a\", [1, 2, 3])
class TestGrid:
    @pytest.mark.parametrize(\"b\", [1, 2])
    def test_grid(self, seeded_db, flavour, a, b):
        pass
"
        );
        let out = run(&src, &["seeded_db"]);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.starts_with("12 cases"), "{}", out[0].message);
    }

    #[test]
    fn usefixtures_and_autouse_reach_costly_fixtures() {
        let src = format!(
            "{CHAIN}
@pytest.mark.usefixtures(\"seeded_db\")
@pytest.mark.parametrize(\"a\", [1, 2, 3])
@pytest.mark.parametrize(\"b\", [1, 2, 3])
def test_grid(a, b):
    pass
"
        );
        let out = run(&src, &["session"]);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.contains("reach costly fixture session via seeded_db;"));

        let auto = format!(
            "{CHAIN}
@pytest.fixture(autouse=True)
def clean(seeded_db):
    yield

@pytest.mark.parametrize(\"a\", [1, 2, 3])
@pytest.mark.parametrize(\"b\", [1, 2, 3])
def test_grid(a, b):
    pass
"
        );
        let out = run(&auto, &["seeded_db"]);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.contains("seeded_db via clean;"), "{}", out[0].message);
    }

    #[test]
    fn getfixturevalue_dispatch_over_string_params_is_followed() {
        let src = "\
import pytest

@pytest.fixture
def redis_backend():
    yield 1

@pytest.fixture
def memory_backend():
    yield 1

@pytest.fixture(params=[\"memory_backend\", pytest.param(\"redis_backend\", marks=pytest.mark.slow)])
def backend(request):
    return request.getfixturevalue(request.param)

@pytest.mark.parametrize(\"a\", [1, 2, 3, 4, 5])
def test_channels(backend, a):
    pass
";
        let out = run(src, &["redis_backend"]);
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(
            out[0].message.starts_with("10 cases reach costly fixture redis_backend via backend;"),
            "{}",
            out[0].message
        );

        let literal = "\
import pytest

@pytest.fixture
def pg():
    yield 1

@pytest.fixture
def store(request):
    return request.getfixturevalue(\"pg\")

@pytest.mark.parametrize(\"a\", list(range(9)))
@pytest.mark.parametrize(\"b\", [1, 2, 3, 4, 5, 6, 7, 8, 9])
def test_store(store, a, b):
    pass
";
        // `list(range(9))` is uncountable, so this is a note via store.
        let out = run(literal, &["pg"]);
        assert_eq!(notes(&out).len(), 1, "{out:?}");
        assert!(out[0].message.contains("reach costly fixture pg via store"));
    }

    #[test]
    fn parametrized_dispatch_alternatives_make_the_count_unknown() {
        // memory gives 1 case, redis 2: the total is 3, a sum the rule
        // does not compute, so it notes the grid instead of counting 4.
        let src = "\
import pytest

@pytest.fixture
def memory_backend():
    yield 1

@pytest.fixture(params=[\"6\", \"7\"])
def redis_backend(request):
    yield 1

@pytest.fixture(params=[\"memory_backend\", \"redis_backend\"])
def backend(request):
    return request.getfixturevalue(request.param)

@pytest.mark.parametrize(\"a\", [1, 2, 3, 4, 5])
def test_channels(backend, a):
    pass
";
        let out = run(src, &["redis_backend"]);
        assert!(findings(&out).is_empty(), "{out:?}");
        assert_eq!(notes(&out).len(), 1);
    }

    #[test]
    fn undefined_costly_fixture_requested_directly_is_flagged() {
        let src = "\
@pytest.mark.parametrize(\"a\", [1, 2, 3])
@pytest.mark.parametrize(\"b\", [1, 2, 3])
def test_page(page, a, b):
    pass
";
        let out = run(src, &["page"]);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.starts_with("9 cases each set up costly fixture page;"));
        assert!(!out[0].message.contains("wider scope"), "scope unknown: no scope advice");
    }

    #[test]
    fn raises_only_fixture_passed_into_a_constructor_is_flagged_at_the_parameter() {
        let src = format!(
            "{CHAIN}
@pytest.mark.parametrize(\"bad\", [1, 2])
async def test_rejects(seeded_db, bad):
    with pytest.raises(ValueError):
        Repo(seeded_db, limit=bad)
"
        );
        let out = run(&src, &["session"]);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(
            out[0].message,
            "fixture seeded_db reaches costly fixture session but is only passed into a \
             constructor expected to raise; pass a stub and drop the fixture"
        );
        assert_eq!((out[0].line, out[0].column), (20, 24));
    }

    #[test]
    fn raises_check_accepts_class_methods_and_cls() {
        for call in ["models.Repo(seeded_db)", "Repo.from_session(seeded_db)", "cls(seeded_db)"] {
            let src = format!(
                "{CHAIN}\ndef test_rejects(seeded_db):\n    with pytest.raises(ValueError):\n        {call}\n"
            );
            assert_eq!(run(&src, &["seeded_db"]).len(), 1, "{call}");
        }
    }

    #[test]
    fn raises_check_names_a_directly_requested_costly_fixture_once() {
        let src =
            "def test_rejects(page):\n    with pytest.raises(ValueError):\n        Repo(page)\n";
        let out = run(src, &["page"]);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.starts_with(
            "costly fixture page is only passed into a constructor expected to raise;"
        ));
    }

    #[test]
    fn raises_check_handles_as_targets_nested_withs_and_typed_parameters() {
        let src = format!(
            "{CHAIN}
def test_rejects(seeded_db: Session):
    with pytest.raises(ValueError) as excinfo:
        with open(\"x\"):
            Repo(seeded_db)
"
        );
        let out = run(&src, &["seeded_db"]);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!((out[0].line, out[0].column), (19, 18));
    }

    #[test]
    fn raises_check_ignores_fixtures_used_elsewhere_or_passed_to_functions() {
        for body in [
            "    with pytest.raises(ValueError):\n        Repo(seeded_db)\n    seeded_db.rollback()\n",
            "    with pytest.raises(ValueError):\n        await seeded_db\n",
            "    Repo(seeded_db)\n",
            "    with pytest.raises(ValueError):\n        x = seeded_db\n",
            "    pass\n",
            // The engine may raise through the connection (a timeout):
            // the fixture is what the test exercises.
            "    with pytest.raises(SqlTimeoutError):\n        execute_bounded(seeded_db, sql)\n",
            "    with pytest.raises(Error):\n        repo.save(seeded_db)\n",
        ] {
            let src = format!("{CHAIN}\nasync def test_rejects(seeded_db):\n{body}");
            assert!(run(&src, &["seeded_db"]).is_empty(), "body:\n{body}");
        }
    }
}
