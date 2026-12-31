//! `ZR003 no-assertion` — flag tests whose body asserts nothing.
//!
//! # Rule
//!
//! A test that never asserts never fails — it only exercises code for
//! side effects. Pytest treats the absence of an exception as success,
//! so a test with no check is green forever. This rule fires once per
//! test function whose body contains **none** of:
//!
//! - an `assert_statement` (bare or with message);
//! - a call whose function's final identifier is a known assertion
//!   helper (see `DEFAULT_ZR003_HELPERS` in [`crate::config`]) or an
//!   entry in the user's `[tool.zorilla.rules.ZR003] extra_helpers`;
//! - a call whose function's final identifier starts with `assert_` or
//!   `_assert_` (snake-case helper convention — `assert_called_with`,
//!   `_assert_invariant`). The trailing underscore is required, so
//!   `assertion(x)` does not count. This shape is recognized
//!   unconditionally; users do not need to list these in
//!   `extra_helpers`;
//! - a `with <expr>.raises(...)` / `with <expr>.warns(...)` context
//!   manager (matched by final identifier — so `pytest.raises(...)`,
//!   `self.assertRaises(...)`, and any custom `foo.raises(...)` all
//!   count). The final-identifier match is deliberately permissive: it
//!   mirrors how assertion-helper matching works and keeps user-defined
//!   exception testers from producing false positives;
//! - a `with does_not_raise():` context manager — the pytest-documented
//!   alias for `contextlib.nullcontext` that states a no-exception
//!   contract explicitly. `nullcontext` propagates exceptions, so the
//!   test still fails when the operation raises. A bare
//!   `with nullcontext():` states nothing and does not count: intent is
//!   never guessed from a name or a comment;
//! - a call to a helper defined in the same file whose own body would
//!   satisfy one of the checks above (see [`FileHelpers`]). One level
//!   deep only, and never across files: production functions also use
//!   `assert` for internal checks, so an imported name counts only when
//!   it is listed in `extra_helpers`.
//!
//! The walk descends into nested inline helpers — if the test calls a
//! nested `def` that contains an assert, the test counts as asserting.
//! This matches ZR001 / ZR002 / ZR007.
//!
//! **Reported location**: the test function's `def` start position (the
//! start of `function_definition`). The intent is "this whole test is
//! assertion-free"; pointing anywhere inside is misleading.
//!
//! ## Runtime-skip awareness
//!
//! A test whose first real body statement (after any leading docstring
//! or comments) is `self.skipTest(...)`, `self.skip(...)`, or
//! `pytest.skip(...)` is unconditionally skipped at runtime. Such tests
//! are treated the same as `@pytest.mark.skip`-decorated tests and do
//! not fire ZR003, even though they contain no assertion.
//!
//! ## Examples
//!
//! Positive — no assertion at all:
//!
//! ```python
//! def test_does_nothing():       # ZR003 fires here
//!     setup()
//!     act()
//! ```
//!
//! Negative — plain assert:
//!
//! ```python
//! def test_ok():
//!     assert value() == 1
//! ```
//!
//! Negative — `pytest.raises` context manager counts as an assertion:
//!
//! ```python
//! import pytest
//!
//! def test_raises():
//!     with pytest.raises(ValueError):
//!         boom()
//! ```

use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;
use std::rc::Rc;

use tree_sitter::Node;

use crate::ast::{self, has_any_assert, iter_test_functions};
use crate::pytest_fixtures::parameter_names;
use crate::report::{Finding, Severity};
use crate::rules::{Context, Rule};

/// Canonical finding message for ZR003.
pub const MESSAGE: &str = "test has no assertion";

/// The registered ZR003 rule instance.
pub static ZR003_NO_ASSERTION: NoAssertionRule = NoAssertionRule;

/// Zero-sized rule struct implementing [`Rule`] for ZR003.
pub struct NoAssertionRule;

impl Rule for NoAssertionRule {
    fn code(&self) -> &'static str {
        "ZR003"
    }

    fn name(&self) -> &'static str {
        "no-assertion"
    }

    fn doc(&self) -> &'static str {
        include_str!("../../../../docs/src/rules/ZR003.md")
    }

    fn check(&self, ctx: &Context<'_>, out: &mut Vec<Finding>) {
        let helpers = &ctx.config.zr003.helpers;
        // Built on the first test without a direct assertion; most files
        // never need it.
        let file_helpers = OnceCell::new();
        for test_fn in iter_test_functions(ctx.tree, ctx.source) {
            let Some(body) = test_fn.child_by_field_name("body") else {
                continue;
            };
            // Skip tests marked `@pytest.mark.skip` / `@pytest.mark.xfail`
            // (function-level or class-level). Pytest never runs the body,
            // so it not asserting is by design — esl's 50 `@pytest.mark.skip`
            // placeholder stubs ZR007 already exempts re-emerge here without
            // this gate. Mirrors ZR007's pattern; `skipif` is conditional
            // and intentionally not matched.
            if ast::test_has_skip_or_xfail_decorator(test_fn, ctx.source) {
                continue;
            }
            // Skip tests whose first real body statement is a runtime skip
            // call — `self.skipTest(...)`, `self.skip(...)`, or
            // `pytest.skip(...)`. Such tests never run their body, so the
            // absence of assertions is by design.
            if ast::test_has_runtime_skip_call(test_fn, ctx.source) {
                continue;
            }
            let asserts = has_any_assert(body, ctx.source, helpers)
                || file_helpers
                    .get_or_init(|| FileHelpers::new(ctx.tree.root_node(), ctx.source, helpers))
                    .any_asserting_call(test_fn, body);
            if !asserts {
                let start = test_fn.start_position();
                out.push(Finding {
                    code: self.code(),
                    message: MESSAGE.to_string(),
                    file: ctx.file.to_path_buf(),
                    line: start.row + 1,
                    column: start.column + 1,
                    severity: Severity::Warning,
                });
            }
        }
    }
}

/// Functions and classes by name.
type Definitions<'a> = HashMap<&'a str, Node<'a>>;

/// The functions and classes a file defines at module level, for deciding
/// whether a test asserts through a helper in its own file.
struct FileHelpers<'a> {
    source: &'a str,
    /// Names that count as assertion helpers wherever they are defined.
    known: &'a HashSet<String>,
    module: Definitions<'a>,
    /// Members of each class looked at so far, by class node id. Every
    /// `self.x()` in every method asks, so rebuilding is quadratic.
    members: RefCell<HashMap<usize, Rc<Definitions<'a>>>>,
}

impl<'a> FileHelpers<'a> {
    fn new(module: Node<'a>, source: &'a str, known: &'a HashSet<String>) -> Self {
        Self {
            source,
            known,
            module: scope_definitions(module, source),
            members: RefCell::default(),
        }
    }

    /// Does `body`, the body of `test_fn`, call a same-file helper that
    /// itself asserts?
    fn any_asserting_call(&self, test_fn: Node<'a>, body: Node<'a>) -> bool {
        let class = ast::enclosing_class(test_fn);
        let local = self.local_names(test_fn, body);
        ast::walk_descendants(body, |node| {
            let asserts = node.kind() == "call"
                && self
                    .resolve(node, class, &local)
                    .and_then(|helper| helper.child_by_field_name("body"))
                    .is_some_and(|b| has_any_assert(b, self.source, self.known));
            if asserts {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .is_break()
    }

    /// Names the test binds itself, which hide module-level definitions:
    /// parameters (a fixture's *return value*, not the fixture function),
    /// assignment, loop and `as` targets, and nested definitions. The
    /// asserts of a nested `def` were already found in the test body.
    fn local_names(&self, test_fn: Node<'a>, body: Node<'a>) -> HashSet<String> {
        let mut out: HashSet<String> =
            parameter_names(test_fn, self.source, false).into_iter().collect();
        out.extend(scope_definitions(body, self.source).into_keys().map(str::to_string));
        let _ = ast::walk_descendants::<()>(body, |node| {
            let target = match node.kind() {
                "assignment" | "for_statement" => node.child_by_field_name("left"),
                "as_pattern_target" => node.named_child(0),
                _ => None,
            };
            if let Some(target) = target {
                let mut cursor = target.walk();
                let names = std::iter::once(target).chain(
                    target
                        .named_children(&mut cursor)
                        .filter(|_| matches!(target.kind(), "pattern_list" | "tuple_pattern")),
                );
                out.extend(
                    names
                        .filter(|n| n.kind() == "identifier")
                        .filter_map(|n| n.utf8_text(self.source.as_bytes()).ok())
                        .map(str::to_string),
                );
            }
            ControlFlow::Continue(())
        });
        out
    }

    /// The same-file function that `call` targets: `helper(...)`,
    /// `self.helper(...)` / `cls.helper(...)`, or `ClassName.helper(...)`.
    fn resolve(
        &self,
        call: Node<'a>,
        class: Option<Node<'a>>,
        local: &HashSet<String>,
    ) -> Option<Node<'a>> {
        let target = ast::chain_segments(call.child_by_field_name("function")?, self.source)?;
        let definition = match target[..] {
            [name] if !local.contains(name) => self.module.get(name).copied(),
            ["self" | "cls", method] => self.method(class?, method),
            [owner, method] if !local.contains(owner) => {
                self.method(self.module.get(owner).copied()?, method)
            }
            _ => None,
        }?;
        (definition.kind() == "function_definition").then_some(definition)
    }

    fn members_of(&self, class: Node<'a>) -> Rc<Definitions<'a>> {
        let mut members = self.members.borrow_mut();
        let entry = members.entry(class.id()).or_insert_with(|| {
            let body = class.child_by_field_name("body");
            Rc::new(body.map(|b| scope_definitions(b, self.source)).unwrap_or_default())
        });
        Rc::clone(entry)
    }

    /// `name` as defined by `class` or, failing that, by its nearest base
    /// class in this file.
    fn method(&self, class: Node<'a>, name: &str) -> Option<Node<'a>> {
        let mut seen = HashSet::new();
        let mut pending = vec![class];
        while let Some(class) = pending.pop() {
            if class.kind() != "class_definition" || !seen.insert(class.id()) {
                continue;
            }
            if let Some(found) = self.members_of(class).get(name) {
                return Some(*found);
            }
            if let Some(bases) = class.child_by_field_name("superclasses") {
                let mut cursor = bases.walk();
                let first = pending.len();
                pending.extend(bases.named_children(&mut cursor).filter_map(|base| {
                    // `Base[int]` names `Base`.
                    let base = base.child_by_field_name("value").unwrap_or(base);
                    self.module.get(base.utf8_text(self.source.as_bytes()).ok()?).copied()
                }));
                // Popped from the end, so the leftmost base goes last.
                pending[first..].reverse();
            }
        }
        None
    }
}

/// The functions and classes defined directly in `scope` (a module or a
/// block), by name. Looks through decorators and compound statements such
/// as `if`, but not into nested function or class bodies. When a name is
/// defined twice the later definition wins; imports are not considered.
fn scope_definitions<'a>(scope: Node<'a>, source: &'a str) -> Definitions<'a> {
    let mut out = HashMap::new();
    collect_definitions(scope, source, &mut out);
    out
}

fn collect_definitions<'a>(node: Node<'a>, source: &'a str, out: &mut Definitions<'a>) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "function_definition" | "class_definition" => {
                let name = child.child_by_field_name("name");
                if let Some(name) = name.and_then(|n| n.utf8_text(source.as_bytes()).ok()) {
                    out.insert(name, child);
                }
            }
            "decorated_definition"
            | "block"
            | "if_statement"
            | "elif_clause"
            | "else_clause"
            | "try_statement"
            | "except_clause"
            | "finally_clause"
            | "with_statement"
            | "for_statement"
            | "while_statement"
            | "match_statement"
            | "case_clause" => {
                collect_definitions(child, source, out);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::parse::parse;
    use crate::rules::RuleConfig;
    use crate::suppress::Suppressions;
    use std::path::Path;

    fn run(src: &str) -> Vec<Finding> {
        run_with(src, &Config::default().rule_config())
    }

    fn run_with(src: &str, config: &RuleConfig) -> Vec<Finding> {
        let tree = parse(src).unwrap();
        let suppressions = Suppressions::empty();
        let ctx = Context {
            file: Path::new("example.py"),
            source: src,
            tree: &tree,
            config,
            suppressions: &suppressions,
            fixtures: None,
        };
        let mut out = Vec::new();
        ZR003_NO_ASSERTION.check(&ctx, &mut out);
        out
    }

    #[test]
    fn fires_on_test_with_no_assertion() {
        let src = "\
def test_nothing():
    do_something()
    do_more()
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].code, "ZR003");
        assert_eq!(out[0].message, MESSAGE);
        assert_eq!(out[0].line, 1);
        assert_eq!(out[0].column, 1);
    }

    #[test]
    fn does_not_fire_on_bare_assert() {
        let src = "\
def test_ok():
    assert value() == 1
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_message_assert() {
        let src = "\
def test_ok():
    assert value() == 1, \"should be 1\"
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_pytest_raises_context_manager() {
        let src = "\
import pytest

def test_raises():
    with pytest.raises(ValueError):
        boom()
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_pytest_warns_context_manager() {
        let src = "\
import pytest

def test_warns():
    with pytest.warns(DeprecationWarning):
        legacy()
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_custom_raises_context_manager() {
        // Documented behavior: the `raises`/`warns` match is by final
        // identifier, not by `pytest.` prefix. A user-defined
        // `foo.raises(...)` context manager still suppresses ZR003.
        let src = "\
def test_custom():
    with foo.raises(ValueError):
        boom()
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_builtin_assertion_helper_call() {
        let src = "\
class TestX:
    def test_uses_helper(self):
        self.assertEqual(1, 1)
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_assert_inside_nested_helper() {
        // Nested inline helper with an assert — the enclosing test
        // still counts as asserting, per ZR001/ZR002 convention.
        let src = "\
def test_with_helper():
    def inner():
        assert True
    inner()
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn fires_on_method_of_test_class() {
        let src = "\
class TestNothing:
    def test_method(self):
        do_work(self)
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].line, 2);
    }

    #[test]
    fn does_not_fire_on_non_test_function() {
        let src = "\
def _helper():
    do_work()

def test_ok():
    assert True
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_assert_helper_with_underscore_prefix() {
        // Python projects routinely delegate complex setup-and-check
        // logic to helpers named `assert_<thing>` (e.g.
        // `assert_css_class_present`). The test calls such a helper —
        // ZR003 must recognise the snake-case prefix as an assertion
        // and stay silent.
        let src = "\
def test_uses_assert_helper():
    assert_css_class_present(html, \"foo\")
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_private_underscore_assert_helper() {
        // Same convention as `assert_…`, but the helper is module-
        // private (`_assert_invariant`). The leading underscore is
        // common for internal helpers; both shapes must be accepted.
        let src = "\
def test_uses_private_assert_helper():
    _assert_invariant(state)
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn still_fires_on_call_named_assertion_without_underscore() {
        // Regression guard against being too lax: `assertion(x)` shares
        // a prefix with `assert_*` but lacks the trailing underscore.
        // It must NOT count as an assertion helper — otherwise we'd
        // start matching arbitrary identifiers like `assertively()`
        // and turn ZR003 into a no-op for anything starting with
        // `assert`.
        let src = "\
def test_calls_assertion():
    assertion(x)
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].code, "ZR003");
        assert_eq!(out[0].message, MESSAGE);
        assert_eq!(out[0].line, 1);
        assert_eq!(out[0].column, 1);
    }

    #[test]
    fn extra_helpers_suppress_finding() {
        // With `expect` registered as an extra helper, the test looks
        // asserting and should not fire.
        let src = "\
def test_custom():
    expect(value()).to_be(1)
";
        let mut cfg = Config::default().rule_config();
        cfg.zr003.helpers.insert("to_be".to_string());
        assert!(run_with(src, &cfg).is_empty());
    }

    #[test]
    fn does_not_fire_on_pytest_mark_skip() {
        // Skipped tests don't execute, so "no assertion" doesn't matter —
        // esl's 50 `@pytest.mark.skip` placeholder stubs ZR007 already
        // suppresses re-emerge here without this gate. Mirrors ZR007.
        let src = "\
@pytest.mark.skip
def test_x():
    pass
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_pytest_mark_skip_with_reason() {
        let src = "\
@pytest.mark.skip(reason=\"todo\")
def test_x():
    do_something()
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_pytest_mark_xfail() {
        let src = "\
@pytest.mark.xfail
def test_x():
    do_something()
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_method_of_class_decorated_with_pytest_mark_skip() {
        // Class-level `@pytest.mark.skip` suppresses every method body
        // — esl's 50 placeholder-stub pattern. Mirrors ZR007.
        let src = "\
@pytest.mark.skip
class TestX:
    def test_y(self):
        do_something()
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn fires_on_pytest_mark_skipif() {
        // `skipif` is conditional — the body runs on the non-skipped
        // path and must still assert. Matches ZR007's decision.
        let src = "\
@pytest.mark.skipif(True, reason=\"x\")
def test_x():
    do_something()
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].code, "ZR003");
    }

    #[test]
    fn multiple_test_functions_each_get_their_own_finding() {
        let src = "\
def test_a():
    do()

def test_b():
    assert True

def test_c():
    log()
";
        let out = run(src);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].line, 1);
        assert_eq!(out[1].line, 7);
    }

    #[test]
    fn does_not_fire_on_runtime_skip_call_as_first_statement() {
        // A test that immediately calls `self.skipTest(...)` is
        // unconditionally skipped — not asserting is by design.
        // This is the cteni unittest pattern (~28 FP findings).
        let src = "\
class TestThing:
    def test_skipped_no_assert(self):
        self.skipTest(\"not ready\")
        do_something()
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn fires_when_runtime_skip_is_not_first_statement() {
        // A skip call after real code does not suppress ZR003 —
        // the test may be reached on non-skipped paths.
        let src = "\
def test_no_assert_skip_not_first():
    do_something()
    pytest.skip(\"reason\")
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].code, "ZR003");
    }

    #[test]
    fn does_not_fire_on_does_not_raise_context_manager() {
        // Issue #25: the pytest-documented idiom for a deliberate
        // no-exception contract. `nullcontext` lets an exception
        // propagate, so the test still fails when the operation raises.
        let src = "\
from contextlib import nullcontext as does_not_raise

def test_closing_an_already_closed_stream_is_safe():
    import io
    stream = io.StringIO()
    stream.close()
    with does_not_raise():
        stream.close()
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_qualified_does_not_raise_context_manager() {
        let src = "\
def test_safe():
    with helpers.does_not_raise():
        op()
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn fires_on_bare_nullcontext_context_manager() {
        // `with nullcontext():` states no contract; only the aliased name
        // is an explicit declaration. Intent is not guessed.
        let src = "\
from contextlib import nullcontext

def test_safe():
    with nullcontext():
        op()
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].code, "ZR003");
        assert_eq!(out[0].line, 3);
    }

    #[test]
    fn fires_on_no_exception_test_without_the_idiom() {
        // The issue's reproduction, unchanged: still a finding, because
        // nothing in the test says "not raising is the contract".
        let src = "\
def test_closing_an_already_closed_stream_is_safe():
    import io
    stream = io.StringIO()
    stream.close()
    stream.close()
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].line, 1);
    }

    /// Lines of the ZR003 findings in `src`.
    fn lines(src: &str) -> Vec<usize> {
        run(src).iter().map(|f| f.line).collect()
    }

    #[test]
    fn same_file_helper_with_an_assert_counts() {
        // Issue #79: the helper may be defined before or after the test.
        let src = "\
def _check_total(result, expected):
    assert result == expected

def test_before():
    _check_total(1 + 1, 2)

def test_after():
    check_raises(int)

def check_raises(op):
    with pytest.raises(TypeError):
        op()
";
        assert_eq!(lines(src), Vec::<usize>::new());
    }

    #[test]
    fn async_decorated_and_conditionally_defined_helpers_count() {
        let src = "\
@retry(3)
async def check_a(x):
    assert x

if FAST:
    def check_b(x):
        assert x

async def test_a():
    await check_a(1)

def test_b():
    check_b(1)
";
        assert_eq!(lines(src), Vec::<usize>::new());
    }

    #[test]
    fn same_file_helper_without_an_assert_still_fires() {
        let src = "\
def _run(x):
    do(x)

def test_run():
    _run(1)
";
        assert_eq!(lines(src), vec![4]);
    }

    #[test]
    fn same_file_helpers_are_followed_one_level_only() {
        let src = "\
def _inner(x):
    assert x

def _outer(x):
    _inner(x)

def test_two_levels():
    _outer(1)
";
        assert_eq!(lines(src), vec![7]);
    }

    #[test]
    fn imported_or_merely_referenced_helpers_still_fire() {
        let src = "\
from tests.helpers import check_expression

def _check(x):
    assert x

def test_imported():
    check_expression(1 + 1, 2)

def test_reference_only():
    register(_check)

def test_other_receiver():
    client._check(1)
";
        assert_eq!(lines(src), vec![6, 9, 12]);
    }

    #[test]
    fn helpers_nested_in_another_scope_are_not_reachable() {
        let src = "\
def factory():
    def check(x):
        assert x

class Other:
    def verify(self, x):
        assert x

class TestX:
    def test_bare_names(self):
        check(1)
        verify(1)

    def test_other_class(self):
        self.verify(1)
";
        assert_eq!(lines(src), vec![10, 14]);
    }

    #[test]
    fn a_later_definition_replaces_an_earlier_one() {
        let src = "\
def check(x):
    assert x

def check(x):
    do(x)

def test_x():
    check(1)
";
        assert_eq!(lines(src), vec![7]);
    }

    #[test]
    fn a_helper_defined_inside_the_test_shadows_the_module_one() {
        let src = "\
def check(x):
    assert x

def test_x():
    def check(x):
        do(x)
    check(1)
";
        assert_eq!(lines(src), vec![4]);
    }

    #[test]
    fn helper_methods_of_the_tests_own_class_count() {
        let src = "\
class TestX:
    def _check(self, x):
        assert x

    @staticmethod
    def check_static(x):
        assert x

    def _run(self):
        do()

    def test_self(self):
        self._check(1)

    def test_by_class_name(self):
        TestX.check_static(1)

    def test_no_assert(self):
        self._run()
";
        assert_eq!(lines(src), vec![18]);
    }

    #[test]
    fn helper_methods_inherited_from_a_same_file_base_count() {
        // `Loop` inherits from itself through `Base`: lookup must end.
        let src = "\
class Base(Loop):
    def _check(self, x):
        assert x

class Loop(Base):
    pass

class TestInherits(Loop):
    def test_ok(self):
        self._check(1)

    def test_missing(self):
        self._nope(1)

class TestOverrides(Base):
    def _check(self, x):
        do(x)

    def test_overridden(self):
        self._check(1)
";
        assert_eq!(lines(src), vec![12, 19]);
    }

    #[test]
    fn parameters_and_local_names_shadow_module_helpers() {
        // None of these calls reaches `load` itself: a fixture parameter is
        // the fixture's return value, the rest are rebound in the test.
        let src = "\
@pytest.fixture
def load():
    db = connect()
    assert db.ready
    return db.add

def test_parameter(load):
    load(1)

def test_assignment():
    load = make()
    load(1)

def test_unpacking():
    load, other = make()
    load(1)

def test_loop():
    for load in loaders:
        load(1)

def test_as_target():
    with make() as load:
        load(1)
";
        assert_eq!(lines(src), vec![7, 10, 14, 18, 22]);
    }

    #[test]
    fn a_local_class_shadows_the_module_one() {
        let src = "\
class Checker:
    def check(x):
        assert x

def test_module_class():
    Checker.check(1)

def test_local_class():
    class Checker:
        def check(x):
            do(x)
    Checker.check(1)
";
        assert_eq!(lines(src), vec![8]);
    }

    #[test]
    fn cls_calls_and_extra_helpers_inside_a_helper_count() {
        let src = "\
class TestX:
    @classmethod
    def _check(cls, x):
        verify(x)

    @classmethod
    def test_x(cls):
        cls._check(1)
";
        assert_eq!(lines(src), vec![7]);
        let mut cfg = Config::default().rule_config();
        cfg.zr003.helpers.insert("verify".to_string());
        assert!(run_with(src, &cfg).is_empty());
    }

    #[test]
    fn the_leftmost_same_file_base_wins() {
        let src = "\
class A:
    def _check(self, x):
        assert x

class B:
    def _check(self, x):
        do(x)

class TestAB(A, B):
    def test_ab(self):
        self._check(1)

class TestBA(B, A):
    def test_ba(self):
        self._check(1)

class TestGeneric(A[int]):
    def test_generic(self):
        self._check(1)
";
        assert_eq!(lines(src), vec![14]);
    }
}
