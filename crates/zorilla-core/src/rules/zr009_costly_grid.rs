//! `ZR009 costly-grid` — a parametrize grid that sets up a costly fixture
//! for every case. Off by default.
//!
//! # Rule
//!
//! The user names the fixtures that are expensive to build
//! (`[tool.zorilla.rules.ZR009] costly_fixtures = ["postgres_server"]`).
//! For every test the rule:
//!
//! 1. counts its cases: the product of every `@pytest.mark.parametrize`
//!    on the test, its enclosing classes and `pytestmark`, times the
//!    `params=` length of every fixture it pulls in. An argument list
//!    counts when it is a list/tuple literal or a module-level name bound
//!    once to one; anything else makes the count unknown, and an unknown
//!    count is never flagged. A module that defines its own
//!    `pytest_generate_tests` makes its tests' counts unknown;
//! 2. follows the fixtures the test requests (parameters,
//!    `usefixtures`, visible `autouse` fixtures) through the test module
//!    and the `conftest.py` files above it
//!    ([`crate::pytest_fixtures`]) to a costly fixture, along a chain
//!    whose setup can repeat per case — some link (or the costly fixture
//!    itself) is function-scoped or has a scope we cannot read;
//! 3. fires when such a chain exists and the count exceeds
//!    `max_costly_cases` (default 8).
//!
//! A second check fires regardless of the count: a test parameter that
//! reaches a costly fixture along such a chain, but that the test only
//! ever passes as an argument to a call inside `with pytest.raises(...)`.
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
    FixtureParams, Located, ModuleConstants, Resolver,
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
            let graph = Graph { resolver: &resolver, overridden: &test.direct_values };

            let cases = if generates_tests { None } else { test.grid_cases(&graph) };
            if let Some(cases) = cases.filter(|c| *c > cfg.max_costly_cases) {
                if let Some(path) = graph.costly_path(&test.requests, &cfg.costly_fixtures) {
                    let start = test_fn.start_position();
                    out.push(Finding {
                        code: self.code(),
                        message: grid_message(cases, &path),
                        file: ctx.file.to_path_buf(),
                        line: start.row + 1,
                        column: start.column + 1,
                        severity: Severity::Warning,
                    });
                }
            }

            for (name, node) in &test.fixture_params {
                let Some(path) =
                    graph.costly_path(std::slice::from_ref(name), &cfg.costly_fixtures)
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
                        message: raises_message(name, &path),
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

impl Step<'_, '_> {
    fn may_run_per_test(&self) -> bool {
        // A fixture we cannot see (a plugin's, an imported one) has no
        // readable scope, so it cannot prove its setup is shared.
        self.def.map_or(true, |l| l.def.scope.may_run_per_test())
    }
}

/// The fixture graph as one test sees it.
struct Graph<'a, 'o> {
    resolver: &'a Resolver<'a>,
    overridden: &'o HashSet<String>,
}

impl<'a> Graph<'a, '_> {
    fn resolve<'n>(&self, name: &'n str, requester: Option<Located<'a>>) -> Step<'a, 'n> {
        let def = match requester {
            Some(r) => self.resolver.lookup_dep(name, r),
            None => self.resolver.lookup(name),
        };
        Step { name, def }
    }

    fn deps(&self, step: Step<'a, '_>) -> Vec<Step<'a, 'a>> {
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

    /// Every defined fixture reachable from `requests`, each once.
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
            queue.extend(self.deps(step));
        }
        out
    }

    /// The shortest chain from `requests` to a costly fixture along which
    /// setup can repeat per case, as names from the first request to the
    /// costly fixture inclusive.
    fn costly_path(&self, requests: &[String], costly: &HashSet<String>) -> Option<Vec<String>> {
        let mut parents: HashMap<PathKey<'_>, Option<PathKey<'_>>> = HashMap::new();
        let mut queue: VecDeque<(Step<'a, '_>, bool)> = VecDeque::new();
        for r in requests {
            let step = self.resolve(r, None);
            let per_case = step.may_run_per_test();
            let key = (step.name, step.def.map(|l| l.layer), per_case);
            if parents.insert(key, None).is_none() {
                queue.push_back((step, per_case));
            }
        }
        while let Some((step, per_case)) = queue.pop_front() {
            let key = (step.name, step.def.map(|l| l.layer), per_case);
            if costly.contains(step.name) {
                if per_case {
                    return Some(unwind(&parents, key));
                }
                continue;
            }
            for dep in self.deps(step) {
                let dep_per_case = per_case || dep.may_run_per_test();
                let dep_key = (dep.name, dep.def.map(|l| l.layer), dep_per_case);
                if let Entry::Vacant(e) = parents.entry(dep_key) {
                    e.insert(Some(key));
                    queue.push_back((dep, dep_per_case));
                }
            }
        }
        None
    }
}

type PathKey<'k> = (&'k str, Option<usize>, bool);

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

/// `"64 cases reach costly fixture postgres_server via seeded_db → session"`,
/// or `"64 cases each set up costly fixture page"` when the test (or an
/// autouse fixture) requests it with nothing in between.
fn grid_message(cases: u64, path: &[String]) -> String {
    let (costly, via) = path.split_last().map_or(("?", &[][..]), |(c, v)| (c.as_str(), v));
    let mut msg = if via.is_empty() {
        format!("{cases} cases each set up costly fixture {costly}")
    } else {
        format!("{cases} cases reach costly fixture {costly} via {}", via.join(" → "))
    };
    msg.push_str(
        "; test the rule as a plain function and keep one wiring case on the costly fixture",
    );
    msg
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
    msg.push_str(" only passed into a call expected to raise; pass a stub and drop the fixture");
    msg
}

/// Is every use of `name` in `body` an argument to a call inside the
/// body of a `with pytest.raises(...)` block, with at least one use?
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
        let as_argument = arg_list.is_some_and(|a| a.kind() == "argument_list");
        if as_argument && inside_raises_block(node, body, source) {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        }
    })
    .is_continue();
    all_ok && uses > 0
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

    #[test]
    fn flags_a_grid_over_a_same_module_chain_with_count_and_chain() {
        let src = format!(
            "{CHAIN}
KINDS = [\"a\", \"b\", \"c\", \"d\"]

@pytest.mark.parametrize(\"kind\", KINDS)
@pytest.mark.parametrize(\"held\", [1, 2, 3, 4])
@pytest.mark.parametrize(\"wanted\", (1, 2, 3, 4))
def test_grid(seeded_db, kind, held, wanted):
    assert seeded_db
"
        );
        let out = run(&src, &["postgres_server"]);
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(
            out[0].message.starts_with(
                "64 cases reach costly fixture postgres_server via seeded_db → session → database_url"
            ),
            "{}",
            out[0].message
        );
        assert_eq!(out[0].line, 24, "points at the def line");
    }

    #[test]
    fn silent_without_costly_fixtures_configured() {
        let src = format!(
            "{CHAIN}
@pytest.mark.parametrize(\"a\", list(range(100)))
@pytest.mark.parametrize(\"b\", [1, 2, 3, 4, 5, 6, 7, 8, 9])
def test_grid(seeded_db, a, b):
    pass
"
        );
        assert!(run(&src, &[]).is_empty());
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
        assert!(run(&src, &["postgres_server"]).is_empty());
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
        // on the session fixture is cut: postgres is never reached.
        assert!(run(&src, &["postgres_server"]).is_empty());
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
        let out = run(&src, &["postgres_server"]);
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
        let out = run(&src, &["postgres_server"]);
        assert_eq!(out.len(), 1);
        assert!(
            out[0].message.starts_with(
                "9 cases reach costly fixture postgres_server \
                 via flavoured_db → seeded_db → session → database_url;"
            ),
            "{}",
            out[0].message
        );
    }

    #[test]
    fn unresolvable_argvalues_make_the_count_unknown() {
        for values in ["IMPORTED", "[x for x in range(20)]", "make_cases()", "[*A, 1]"] {
            let src = format!(
                "{CHAIN}
from cases import IMPORTED

@pytest.mark.parametrize(\"a\", {values})
@pytest.mark.parametrize(\"b\", [1, 2, 3, 4, 5, 6, 7, 8, 9])
def test_grid(seeded_db, a, b):
    pass
"
            );
            assert!(run(&src, &["postgres_server"]).is_empty(), "{values} must not count");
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
        assert!(run(&src, &["postgres_server"]).is_empty());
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
        let out = run(&src, &["postgres_server"]);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.starts_with("12 cases"), "{}", out[0].message);
    }

    #[test]
    fn session_only_chain_is_not_flagged() {
        let src = format!(
            "{CHAIN}
@pytest.mark.parametrize(\"a\", [1, 2, 3])
@pytest.mark.parametrize(\"b\", [1, 2, 3])
def test_grid(database_url, a, b):
    pass
"
        );
        assert!(run(&src, &["postgres_server"]).is_empty());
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
        let out = run(&src, &["postgres_server"]);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.contains("via seeded_db → session → database_url"));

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
        let out = run(&auto, &["postgres_server"]);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.contains("via clean → seeded_db"), "{}", out[0].message);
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
    }

    #[test]
    fn raises_only_fixture_is_flagged_at_the_parameter() {
        let src = format!(
            "{CHAIN}
@pytest.mark.parametrize(\"bad\", [1, 2])
async def test_rejects(session, bad):
    with pytest.raises(ValueError):
        Repo(session, limit=bad)
"
        );
        let out = run(&src, &["postgres_server"]);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(
            out[0].message,
            "fixture session reaches costly fixture postgres_server via database_url but is \
             only passed into a call expected to raise; pass a stub and drop the fixture"
        );
        assert_eq!(out[0].line, 20);
        assert_eq!(out[0].column, 24);
    }

    #[test]
    fn raises_check_names_a_directly_requested_costly_fixture_once() {
        let src =
            "def test_rejects(page):\n    with pytest.raises(ValueError):\n        Repo(page)\n";
        let out = run(src, &["page"]);
        assert_eq!(out.len(), 1);
        assert!(out[0]
            .message
            .starts_with("costly fixture page is only passed into a call expected to raise;"));
    }

    #[test]
    fn raises_check_handles_as_targets_nested_withs_and_typed_parameters() {
        let src = format!(
            "{CHAIN}
def test_rejects(session: Session):
    with pytest.raises(ValueError) as excinfo:
        with open(\"x\"):
            Repo(session)
"
        );
        let out = run(&src, &["postgres_server"]);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!((out[0].line, out[0].column), (19, 18));
    }

    #[test]
    fn raises_check_ignores_fixtures_used_elsewhere() {
        for body in [
            "    with pytest.raises(ValueError):\n        Repo(session)\n    session.rollback()\n",
            "    with pytest.raises(ValueError):\n        await session\n",
            "    Repo(session)\n",
            "    with pytest.raises(ValueError):\n        x = session\n",
            "    pass\n",
        ] {
            let src = format!("{CHAIN}\nasync def test_rejects(session):\n{body}");
            assert!(run(&src, &["postgres_server"]).is_empty(), "body:\n{body}");
        }
    }
}
