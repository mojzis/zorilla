//! `ZR005 mystery-guest` — flag string literals that reach outside the test.
//!
//! # Rule
//!
//! "Mystery guest" is the test-smell name for resources a test depends on
//! whose identity isn't apparent from the test itself: an absolute path
//! on disk, a hard-coded URL, a file under the user's home. These
//! literals make tests environment-dependent and hostile to CI — the fix
//! is a fixture, a temporary directory, or a parametrized constant.
//!
//! This rule fires **once per offending string literal** inside a test
//! function body. A literal is offending when, after stripping surrounding
//! quotes, its content starts with one of:
//!
//! - `/` — absolute Unix path (excludes relative paths like `./foo`);
//! - a Windows drive letter followed by `:\` — `C:\Users\…`;
//! - `~/` or `~\` — home-anchored path;
//! - `http://` or `https://` — bare HTTP(S) URL.
//!
//! F-strings / interpolated strings are skipped in v0.1 — only plain
//! `string` nodes fire. Strings used as an `assert x, "msg"` message are
//! explicitly skipped to avoid flagging failure explanations.
//!
//! Two shapes of literal are test data rather than resources and never
//! fire, whatever surrounds them:
//!
//! - a URL whose host ends in a reserved, non-resolvable top-level domain
//!   — `.invalid`, `.test` or `.example` (RFC 2606 / RFC 6761). Nothing
//!   can be fetched from `https://example.invalid/x`, so the literal is
//!   synthetic by definition. `example.com` is *not* in this set: it
//!   resolves, so fetching it is a real network dependency;
//! - the **direct positional argument of a parse-only call** — a call
//!   whose final identifier is in [`crate::config::DEFAULT_ZR005_PURE_CALLEES`]
//!   (`urlparse`, `PurePosixPath`, …) or in the project's
//!   `[tool.zorilla.rules.ZR005] extra_pure_callees`. Such a callee
//!   cannot open or fetch its argument. `Path` is not a built-in entry
//!   because `Path("/etc/x").read_text()` is the canonical mystery
//!   guest; a suite that uses absolute paths as parser input adds it
//!   locally and accepts that trade.
//!
//! Users can silence specific literals via
//! `[tool.zorilla.rules.ZR005] allowed_prefixes = [...]`: any literal
//! whose content starts with a listed prefix is not flagged.
//!
//! **Reported location**: the `string` node's `start_position()`. Pointing
//! at the literal itself is the most useful signal — the reader sees
//! exactly which argument is the mystery guest.
//!
//! ## Carve-outs
//!
//! Beyond the allow-list, several structural carve-outs silence specific
//! patterns that recur in real test suites:
//!
//! - **Assert message** (`assert cond, "msg"`) — the failure explanation
//!   string is not a request target.
//! - **`TestClient` route** (`client.get("/path")`) — the first positional
//!   argument to an HTTP-verb method on a known test-client receiver is a
//!   fixture-like route reference, not a mystery guest. A receiver is a
//!   built-in or `extra_client_receivers` name, any `*_client` name, or a
//!   parameter of the test annotated with a test-client type
//!   (`viewer: TestClient`).
//! - **Attribute-assignment RHS** (`obj.attr = "..."`, or one call deep
//!   `obj.attr = helper("...")`) — setup data attached to an object
//!   (often a mock), not a resource the test opens.
//! - **Membership assert** (`assert "/x" in resp.text`,
//!   `assert "/x" in resp.headers["h"]`) — the literal is a substring
//!   needle searched in a runtime value, not a request target. An inline
//!   collection RHS (`assert "/x" in ["/a", "/b"]`) still fires.
//! - **Equality assert** (`assert url == "/x"`,
//!   `assert links == ["/a", "https://b"]`) — the literal is the expected
//!   value of a runtime result, i.e. test data, not a resource the test
//!   opens. Both operand orders and `!=` qualify; an inline collection of
//!   literals as the *other* operand does not, and neither does a literal
//!   compared against another literal.
//! - **Pytest fixture body** — strings inside a `@pytest.fixture` function
//!   are fixture data.
//! - **URL kwarg value** (1c) — when the literal is the *value* of a
//!   keyword argument whose *name* is in [`URL_KWARG_NAMES`] (e.g.
//!   `build_repo(url="https://github.com/o/r")`), it is treated as a
//!   reference identity, not a mystery guest.
//! - **Dict pair value with URL key** (1d) — when the literal is the
//!   *value* of a dict entry whose *key* is a string literal in
//!   [`URL_KWARG_NAMES`] (e.g. `{"url": "https://github.com/o/r"}`), it
//!   is treated similarly. A non-string key does NOT trigger this carve-out.
//!
//! ## Examples
//!
//! Positive — an absolute path inside a test:
//!
//! ```python
//! def test_reads_config():
//!     data = open("/etc/myapp/config.yml").read()   # ZR005 fires here
//!     assert data
//! ```
//!
//! Positive — a hard-coded URL:
//!
//! ```python
//! def test_fetches():
//!     resp = requests.get("https://api.example.com/v1")  # ZR005 fires here
//!     assert resp.ok
//! ```
//!
//! Negative — a relative path:
//!
//! ```python
//! def test_reads_fixture():
//!     data = open("fixtures/sample.json").read()
//!     assert data
//! ```
//!
//! Negative — the literal is the assert message:
//!
//! ```python
//! def test_path_exists():
//!     assert exists(p), "/etc/hosts should always be present"
//! ```
//!
//! Negative — URL passed as a named `url=` kwarg (carve-out 1c):
//!
//! ```python
//! def test_build():
//!     repo = build_repo(url="https://github.com/owner/repo")  # not flagged
//!     assert repo
//! ```
//!
//! Negative — URL as value of a `"url"` key in a dict (carve-out 1d):
//!
//! ```python
//! def test_cfg():
//!     cfg = {"url": "https://github.com/owner/repo"}  # not flagged
//!     assert cfg
//! ```

use std::collections::HashSet;
use std::ops::ControlFlow;

use tree_sitter::Node;

use crate::ast::{
    call_final_name, climb_past_parens, decorator_chain_segments, iter_test_functions,
    walk_descendants,
};
use crate::report::{Finding, Severity};
use crate::rules::{Context, Rule};

/// Maximum number of characters from the offending literal we paste into a
/// finding message. A pathological test pasting a multi-kilobyte URL or
/// path otherwise produces a multi-kilobyte finding that clobbers the
/// terminal and any future JSON consumer.
const MESSAGE_LITERAL_MAX: usize = 80;

/// Type names (final identifier of a parameter annotation) that mark a
/// test-function parameter as an HTTP test client, whatever the parameter
/// is called: `viewer: TestClient`, `api: httpx.AsyncClient`,
/// `web: FlaskClient`, `raw: httpx.Client`. Such a parameter counts as a
/// receiver for the `TestClient` route carve-out alongside the names in
/// [`crate::config::DEFAULT_ZR005_CLIENT_RECEIVERS`] and
/// `extra_client_receivers`.
const CLIENT_TYPE_NAMES: &[&str] = &["TestClient", "AsyncClient", "FlaskClient", "Client"];

/// HTTP verb method names accepted by the `TestClient` heuristic.
const HTTP_METHODS: &[&str] =
    &["get", "post", "put", "delete", "patch", "options", "head", "request"];

/// Keyword-argument / dict-key names that indicate the literal is a
/// reference identity (URL or path) declared as fixture configuration
/// rather than a mystery-guest external resource accessed by the test.
///
/// Used by two carve-outs:
///
/// - **1c** (`is_in_url_kwarg`): the string is the *value* of a `keyword_argument`
///   whose `name` field is in this list — e.g. `build_repo(url="https://…")`.
/// - **1d** (`is_in_url_dict_pair`): the string is the *value* of a `pair`
///   (dict entry) whose *key* is a string literal in this list —
///   e.g. `{"url": "https://…"}`.
///
/// The set is intentionally small and hardcoded (Part 2 of entry #39 adds
/// a config key for extensibility — that is out of scope here).
const URL_KWARG_NAMES: &[&str] = &["url", "endpoint", "href", "link", "path", "id", "name"];

/// Top-level domains that can never resolve: reserved by RFC 2606 §2 and
/// RFC 6761 for testing, documentation and invalid names. A URL whose host
/// ends in one of these is synthetic by definition. `example.com` /
/// `.net` / `.org` are reserved too but *do* resolve, so they are not
/// listed: a test that fetches them has a real network dependency, and
/// neither is `.localhost`, which RFC 6761 defines to resolve to loopback.
const RESERVED_TLDS: &[&str] = &[".invalid", ".test", ".example"];

/// The registered ZR005 rule instance.
pub static ZR005_MYSTERY_GUEST: MysteryGuestRule = MysteryGuestRule;

/// Zero-sized rule struct implementing [`Rule`] for ZR005.
pub struct MysteryGuestRule;

impl Rule for MysteryGuestRule {
    fn code(&self) -> &'static str {
        "ZR005"
    }

    fn name(&self) -> &'static str {
        "mystery-guest"
    }

    fn doc(&self) -> &'static str {
        include_str!("../../../../docs/src/rules/ZR005.md")
    }

    fn check(&self, ctx: &Context<'_>, out: &mut Vec<Finding>) {
        let allowed = &ctx.config.zr005.allowed_prefixes;
        let pure_callees = &ctx.config.zr005.pure_callees;
        for test_fn in iter_test_functions(ctx.tree, ctx.source) {
            let Some(body) = test_fn.child_by_field_name("body") else {
                continue;
            };
            let receivers = Receivers {
                names: &ctx.config.zr005.client_receivers,
                annotated: client_typed_params(test_fn, ctx.source),
            };
            let _ = walk_descendants::<()>(body, |node| {
                if node.kind() == "string"
                    && !is_assert_message(node)
                    && !is_in_test_client_call(node, ctx.source, &receivers)
                    && !is_in_attribute_assignment_rhs(node)
                    && !is_in_membership_assert(node)
                    && !is_in_equality_assert(node)
                    && !is_in_pytest_fixture_function(node, ctx.source)
                    && !is_in_url_kwarg(node, ctx.source)
                    && !is_in_url_dict_pair(node, ctx.source)
                    && !is_pure_callee_argument(node, ctx.source, pure_callees)
                {
                    if let Some(literal) = string_content(node, ctx.source) {
                        if is_mystery_guest(literal)
                            && !allowed
                                .iter()
                                .any(|p| !p.is_empty() && literal.starts_with(p.as_str()))
                        {
                            let start = node.start_position();
                            let display = truncate_for_message(literal, MESSAGE_LITERAL_MAX);
                            out.push(Finding {
                                code: self.code(),
                                message: format!(
                                    "test contains hardcoded external resource: {display:?}"
                                ),
                                file: ctx.file.to_path_buf(),
                                line: start.row + 1,
                                column: start.column + 1,
                                severity: Severity::Warning,
                            });
                        }
                    }
                }
                ControlFlow::Continue(())
            });
        }
    }
}

/// Is `string_node` the **first positional argument** of a call shaped
/// like `<receiver>.<method>(...)` where `<receiver>` is a known HTTP
/// test-client identifier (optionally `self.<receiver>`) and `<method>`
/// is an HTTP verb?
///
/// Used to skip route literals like `client.get("/api/v1/users")` —
/// these are fixture-like references to the system under test, not
/// mystery-guest external resources. See [`Receivers`] and the
/// `HTTP_METHODS` constant at the top of the module.
fn is_in_test_client_call(string_node: Node<'_>, source: &str, receivers: &Receivers<'_>) -> bool {
    // The literal's immediate parent must be the call's `argument_list`.
    // Climb at most one step (string → argument_list); strings that are
    // nested inside a dict / tuple / call argument first don't count as
    // the call's first positional.
    let Some(arg_list) = string_node.parent() else {
        return false;
    };
    if arg_list.kind() != "argument_list" {
        return false;
    }

    // The string must be the first positional argument — i.e. the first
    // named child of `argument_list` that is NOT a `keyword_argument`.
    let mut cursor = arg_list.walk();
    let first_positional =
        arg_list.named_children(&mut cursor).find(|c| c.kind() != "keyword_argument");
    if first_positional.map(|c| c.id()) != Some(string_node.id()) {
        return false;
    }

    // `argument_list`'s parent is the `call`. Inspect its `function`
    // field: must be an `attribute` whose attribute matches HTTP_METHODS
    // and whose object resolves to a known receiver name.
    let Some(call) = arg_list.parent() else {
        return false;
    };
    if call.kind() != "call" {
        return false;
    }
    let Some(func) = call.child_by_field_name("function") else {
        return false;
    };
    if func.kind() != "attribute" {
        return false;
    }
    let Some(attr) = func.child_by_field_name("attribute") else {
        return false;
    };
    let Ok(method) = attr.utf8_text(source.as_bytes()) else {
        return false;
    };
    if !HTTP_METHODS.contains(&method) {
        return false;
    }

    let Some(object) = func.child_by_field_name("object") else {
        return false;
    };
    matches_receiver(object, source, receivers)
}

/// What counts as a test-client receiver inside one test function.
struct Receivers<'a> {
    /// Built-in + `extra_client_receivers` names; match anywhere, also as
    /// `self.<name>`.
    names: &'a HashSet<String>,
    /// This test's own parameters annotated with a type in
    /// [`CLIENT_TYPE_NAMES`]; match only as a bare identifier.
    annotated: Vec<&'a str>,
}

impl Receivers<'_> {
    /// A configured name, or any identifier ending in `_client` (the
    /// underscore is required: `clientmgr` does not match, `admin_client`
    /// and `kube_client` do).
    fn is_receiver_name(&self, name: &str) -> bool {
        self.names.contains(name) || name.ends_with("_client")
    }
}

/// Does `object` name a TestClient-style receiver? Accepts either a bare
/// identifier or an `attribute` of the form `self.<receiver>`. A bare
/// identifier also matches a parameter of the enclosing test annotated
/// with a test-client type, and a call constructing one in place
/// (`TestClient(app)`).
fn matches_receiver(object: Node<'_>, source: &str, receivers: &Receivers<'_>) -> bool {
    match object.kind() {
        "identifier" => {
            let Ok(name) = object.utf8_text(source.as_bytes()) else {
                return false;
            };
            receivers.is_receiver_name(name) || receivers.annotated.contains(&name)
        }
        "attribute" => {
            // `self.<receiver>` — the `object` field is the identifier
            // `self`, the `attribute` field is the receiver name.
            let Some(inner_obj) = object.child_by_field_name("object") else {
                return false;
            };
            if inner_obj.kind() != "identifier" {
                return false;
            }
            let Ok(inner_name) = inner_obj.utf8_text(source.as_bytes()) else {
                return false;
            };
            if inner_name != "self" {
                return false;
            }
            let Some(attr) = object.child_by_field_name("attribute") else {
                return false;
            };
            let Ok(name) = attr.utf8_text(source.as_bytes()) else {
                return false;
            };
            receivers.is_receiver_name(name)
        }
        // `TestClient(app)` — a client constructed in place.
        "call" => {
            object.child_by_field_name("function").is_some_and(|func| is_client_type(func, source))
        }
        _ => false,
    }
}

/// Names of `test_fn`'s parameters whose annotation's final identifier is
/// in [`CLIENT_TYPE_NAMES`] — `viewer: TestClient`,
/// `api: httpx.AsyncClient = ...`. Wrapped annotations
/// (`Optional[TestClient]`, `TestClient | None`) and string annotations
/// are not looked into.
fn client_typed_params<'a>(test_fn: Node<'_>, source: &'a str) -> Vec<&'a str> {
    let Some(params) = test_fn.child_by_field_name("parameters") else {
        return Vec::new();
    };
    let mut cursor = params.walk();
    params
        .named_children(&mut cursor)
        .filter_map(|param| {
            let name = match param.kind() {
                // `name: T` — the identifier carries no field name.
                "typed_parameter" => param.named_child(0)?,
                // `name: T = default`.
                "typed_default_parameter" => param.child_by_field_name("name")?,
                _ => return None,
            };
            if name.kind() != "identifier" {
                return None;
            }
            let annotation = param.child_by_field_name("type")?.named_child(0)?;
            is_client_type(annotation, source)
                .then(|| name.utf8_text(source.as_bytes()).ok())
                .flatten()
        })
        .collect()
}

/// Is `node` (`TestClient` or `httpx.AsyncClient`) a name whose final
/// identifier is in [`CLIENT_TYPE_NAMES`]?
fn is_client_type(node: Node<'_>, source: &str) -> bool {
    let type_name = match node.kind() {
        "identifier" => Some(node),
        "attribute" => node.child_by_field_name("attribute"),
        _ => None,
    };
    type_name
        .and_then(|n| n.utf8_text(source.as_bytes()).ok())
        .is_some_and(|name| CLIENT_TYPE_NAMES.contains(&name))
}

/// Extract the *content* of a tree-sitter `string` node — the text inside
/// the surrounding quotes. Prefers the `string_content` named child when
/// the grammar exposes one; falls back to stripping leading/trailing
/// quote characters from the full node text.
///
/// Returns `None` if the node is an f-string or otherwise carries
/// interpolation children we refuse to interpret in v0.1.
fn string_content<'a>(node: Node<'_>, source: &'a str) -> Option<&'a str> {
    // A `string` node: `None` for f-strings, else its `string_content`.
    if node.kind() == "string" {
        return crate::ast::string_literal(node, source);
    }

    // Fallback: strip one layer of quote characters off the raw text. This
    // is OK because we only care about the leading characters for prefix
    // detection; trailing quotes don't affect `starts_with`.
    let raw = node.utf8_text(source.as_bytes()).ok()?;
    Some(strip_quotes(raw))
}

/// Strip the leading/trailing quote delimiter from a raw `string` node's
/// text. Handles `"..."`, `'...'`, `"""..."""`, `'''...'''`, and string
/// prefixes (`r`, `b`, `rb`, `u`) case-insensitively. Returns the raw
/// text unchanged if it doesn't look like a quoted string.
fn strip_quotes(raw: &str) -> &str {
    // Drop optional prefix letters (r, b, u, rb, br, …).
    let mut rest = raw;
    while let Some(ch) = rest.chars().next() {
        if ch.is_ascii_alphabetic() {
            rest = &rest[ch.len_utf8()..];
        } else {
            break;
        }
    }
    for delim in ["\"\"\"", "'''", "\"", "'"] {
        if let Some(inner) = rest.strip_prefix(delim) {
            return inner.strip_suffix(delim).unwrap_or(inner);
        }
    }
    raw
}

/// Does `literal` (string content, no surrounding quotes) look like a
/// mystery-guest external resource per the rule's criteria?
fn is_mystery_guest(literal: &str) -> bool {
    // An absolute path needs a path character after the slash: `/>`
    // (markup), a bare `/` or `//` (separators), `/ ` and `/* ... */`
    // (a SQL comment, parlint's one false positive) name no file.
    if let Some(rest) = literal.strip_prefix('/') {
        return rest
            .chars()
            .next()
            .is_some_and(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '~'));
    }
    if let Some(rest) = literal.strip_prefix("http://").or_else(|| literal.strip_prefix("https://"))
    {
        return !has_reserved_tld(rest);
    }
    if literal.starts_with("~/") || literal.starts_with("~\\") {
        return true;
    }
    if is_windows_drive_path(literal) {
        return true;
    }
    false
}

/// Does the host of `after_scheme` (a URL with its `http://` / `https://`
/// already stripped) end in one of [`RESERVED_TLDS`]?
///
/// The host is the authority up to the first `/`, `?` or `#`, minus any
/// `user:pass@` prefix, any `:port` suffix and a trailing `.` (the
/// fully-qualified spelling), compared case-insensitively. The reserved
/// name has to be the *last* label: `invalid.example.com` is a real host,
/// and so is a bare `invalid`.
fn has_reserved_tld(after_scheme: &str) -> bool {
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("");
    let host = host_port.split(':').next().unwrap_or("");
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    RESERVED_TLDS.iter().any(|tld| host.ends_with(tld))
}

/// Is `string_node` a **direct positional argument** of a call whose
/// final identifier is in `pure_callees` — `urlparse("https://…")`,
/// `PurePosixPath("/…")`, or a project-listed parser?
///
/// Such a callee only parses or formats its argument and cannot open or
/// fetch it, so the literal is parser input. Only a direct argument
/// qualifies: `urlparse(fetch("https://…"))` is whatever `fetch` does, and
/// `urlparse(open("/x").read())` still opens `/x`. Keyword arguments are
/// not matched here; `url=` / `path=` already have their own carve-out.
fn is_pure_callee_argument(
    string_node: Node<'_>,
    source: &str,
    pure_callees: &HashSet<String>,
) -> bool {
    let current = climb_past_parens(string_node);
    let Some(arg_list) = current.parent() else {
        return false;
    };
    if arg_list.kind() != "argument_list" {
        return false;
    }
    let Some(call) = arg_list.parent() else {
        return false;
    };
    if call.kind() != "call" {
        return false;
    }
    call_final_name(call, source).is_some_and(|name| pure_callees.contains(name))
}

/// `^[A-Za-z]:\\` — a Windows absolute path like `C:\Users\alice`.
fn is_windows_drive_path(literal: &str) -> bool {
    let mut chars = literal.chars();
    let Some(drive) = chars.next() else {
        return false;
    };
    if !drive.is_ascii_alphabetic() {
        return false;
    }
    chars.next() == Some(':') && chars.next() == Some('\\')
}

/// Is `string_node` the **message** argument of an `assert x, "msg"`
/// statement? That is the string's immediate enclosing statement is an
/// `assert_statement` and the string is its second named child.
///
/// Walks up through any `parenthesized_expression` wrappers first so that
/// `assert exists(p), ("/etc/hosts should be there")` is treated the same
/// as the unparenthesized form.
fn is_assert_message(string_node: Node<'_>) -> bool {
    // The literal we care about is the one nested inside the message slot.
    // Climb out of any `parenthesized_expression` wrappers, tracking the
    // outermost expression so we can identify it as the assert's second
    // named child.
    let current = climb_past_parens(string_node);
    let Some(parent) = current.parent() else {
        return false;
    };
    if parent.kind() != "assert_statement" {
        return false;
    }
    // Named children of `assert_statement`: index 0 = asserted expression,
    // index 1 = message (when present).
    let mut cursor = parent.walk();
    let named: Vec<Node<'_>> = parent.named_children(&mut cursor).collect();
    named.get(1).is_some_and(|n| n.id() == current.id())
}

/// Is `string_node` assigned (directly, or one call-indirection deep) to an
/// **object attribute**? That is, the literal sits in the RHS of an
/// `assignment` whose target (`left`) is an `attribute`.
///
/// Two shapes are recognised:
///
/// 1. **Direct RHS** — `obj.attr = "/srv/data/file.txt"`. The literal is
///    the `right` field of the assignment.
/// 2. **One indirection deeper** — `obj.attr = helper("/home/user/.git")`.
///    The literal is a direct argument of a `call` that is itself the RHS.
///
/// In all of these the string is **setup data attached to an object**
/// (very often a mock), not an external resource the test opens or fetches
/// — flagging it produces noise. This generalises the earlier
/// `return_value` / `side_effect`-only carve-out (cteni's 48-hit cluster)
/// to any attribute name (esl's `obj.pdf_path = "/etc/hosts"`) and to the
/// helper-wrapped form (introspect's `mock.return_value =
/// _make_completed_process("/home/user/.git\n")`). See entry #86.
///
/// The walk allows `parenthesized_expression` wrappers around both the
/// literal and the enclosing call.
fn is_in_attribute_assignment_rhs(string_node: Node<'_>) -> bool {
    let current = climb_past_parens(string_node);

    // Shape 1: the literal is the direct RHS — `obj.attr = "/path"`.
    if is_attribute_assignment_rhs(current) {
        return true;
    }

    // Shape 2: the literal is a direct argument of a call that is the RHS —
    // `obj.attr = helper("/path")`. Climb string → argument_list → call,
    // then check whether that call is the attribute-assignment RHS.
    let Some(arg_list) = current.parent() else {
        return false;
    };
    if arg_list.kind() != "argument_list" {
        return false;
    }
    let Some(call) = arg_list.parent() else {
        return false;
    };
    if call.kind() != "call" {
        return false;
    }
    is_attribute_assignment_rhs(climb_past_parens(call))
}

/// Is `node` the direct RHS (`right` field) of an `assignment` whose target
/// (`left`) is an `attribute`? Chained attributes (`a.b.attr`) qualify —
/// the target only needs to be an `attribute` node.
fn is_attribute_assignment_rhs(node: Node<'_>) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    if parent.kind() != "assignment" {
        return false;
    }
    let Some(rhs) = parent.child_by_field_name("right") else {
        return false;
    };
    if rhs.id() != node.id() {
        return false;
    }
    parent.child_by_field_name("left").is_some_and(|target| target.kind() == "attribute")
}

/// Is `string_node` the **LHS operand** of an `in` comparison that is the
/// asserted expression of an `assert_statement`, where the RHS is a
/// *dynamic* value (not an inline collection display)?
///
/// Recognises substring / membership assertions:
///
/// ```python
/// assert "/login" in response.text
/// assert "/foo" in response.headers["location"]
/// assert "value" in resp.content
/// ```
///
/// The literal is the **needle** being searched for — a substring
/// expectation, not a resource the test opens or fetches. This generalises
/// the earlier `.headers[...]`-only carve-out (alma's 2-hit cluster) to any
/// dynamic right-hand operand (esl's `assert "/login" in response.text`).
/// See entry #86.
///
/// The RHS must NOT be an inline collection literal: when it is
/// (`assert "/x" in ["/a", "/b"]`), the URL/path constants are written
/// directly into the test and still fire — the carve-out is for searching
/// *runtime* values, not asserting membership in a hand-written list.
///
/// Scope notes:
/// - **`not in` still fires.** `comparison_uses_in_operator` only matches
///   the bare `in` token; `assert "/x" not in resp.text` asserts the
///   *absence* of a path, which is a genuine expectation worth flagging,
///   not a substring lookup.
/// - **Chained comparisons still fire.** `assert "/a" in b in c` has three
///   named operands, so the `[lhs, rhs]` destructure below fails and the
///   literal falls through to the normal path — deliberately, since the
///   chained shape is not the simple needle-in-value pattern we carve out.
fn is_in_membership_assert(string_node: Node<'_>) -> bool {
    // Climb past any `parenthesized_expression` wrappers so
    // `assert ("/x") in resp.text` matches the same as the bare form.
    let current = climb_past_parens(string_node);
    let Some(comparison) = current.parent() else {
        return false;
    };
    if comparison.kind() != "comparison_operator" {
        return false;
    }
    // tree-sitter-python models `a in b` as a `comparison_operator` with
    // three children: lhs, the `in` keyword (unnamed), rhs. The named
    // children are lhs and rhs. We need the string to be the lhs.
    let mut cursor = comparison.walk();
    let named: Vec<Node<'_>> = comparison.named_children(&mut cursor).collect();
    let [lhs, rhs] = named.as_slice() else {
        return false;
    };
    if lhs.id() != current.id() {
        return false;
    }
    // The operator between the two named children must be `in`.
    if !comparison_uses_in_operator(comparison) {
        return false;
    }
    // Inline collection displays on the RHS are NOT carved out — their
    // elements are hand-written constants, exactly the thing the rule
    // flags. Only a dynamic RHS (attribute, subscript, call, identifier)
    // qualifies as a substring/membership search.
    if matches!(
        rhs.kind(),
        "list"
            | "tuple"
            | "set"
            | "dictionary"
            | "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression"
    ) {
        return false;
    }
    // Finally, the comparison must itself be the asserted expression
    // (the first named child of an `assert_statement`).
    let Some(assert_stmt) = comparison.parent() else {
        return false;
    };
    if assert_stmt.kind() != "assert_statement" {
        return false;
    }
    let mut cursor = assert_stmt.walk();
    let mut first = assert_stmt.named_children(&mut cursor);
    first.next().map(|n| n.id()) == Some(comparison.id())
}

/// Is `string_node` an expected value in an equality assertion —
/// `assert result == "/x"`, `assert "/x" == result`, `assert result != "/x"`,
/// or an element of an inline collection compared that way,
/// `assert links == ["/a", "https://b"]`?
///
/// A program that *produces* paths and URLs has tests that state the
/// expected output as a literal, and that literal is test data: nothing
/// opens it, nothing fetches it. The aesop suite hit this on `"/biston/"`,
/// `"/static/img/x.svg"` and `"https://x"`, all sitting on one side of an
/// `assert ==`.
///
/// Boundaries, each deliberate:
///
/// - The comparison must be the asserted expression itself, so a `==`
///   buried in a call argument (`assert check(url == "/x")`) still fires.
/// - Exactly two operands: a chained `assert a == "/x" == b` falls through.
/// - The *other* operand must be dynamic. `assert "/x" == "/x"` compares two
///   literals and is not an expectation about a runtime value; an inline
///   collection on the other side (`assert "/x" == ["/x"]`) is the same.
/// - Only `==` and `!=`. Ordering operators say nothing about identity.
/// - Nesting: the literal may sit inside a list, tuple, set or dictionary
///   display (as a value or a key) that is one operand, arbitrarily deep, but
///   not inside a call or subscript on the way up — `open("/x") == y` is
///   still a mystery guest.
fn is_in_equality_assert(string_node: Node<'_>) -> bool {
    // Climb from the literal through the collection displays that contain it
    // to the node that is a direct operand of the comparison.
    let mut operand = climb_past_parens(string_node);
    loop {
        let Some(parent) = operand.parent() else {
            return false;
        };
        match parent.kind() {
            "list" | "tuple" | "set" | "dictionary" | "pair" | "parenthesized_expression" => {
                operand = parent;
            }
            "comparison_operator" => break,
            _ => return false,
        }
    }
    let Some(comparison) = operand.parent() else {
        return false;
    };
    let mut cursor = comparison.walk();
    let named: Vec<Node<'_>> = comparison.named_children(&mut cursor).collect();
    let [lhs, rhs] = named.as_slice() else {
        return false;
    };
    let other = if lhs.id() == operand.id() {
        *rhs
    } else if rhs.id() == operand.id() {
        *lhs
    } else {
        return false;
    };
    if !comparison_uses_equality_operator(comparison) {
        return false;
    }
    // The other side has to be something the test computed: a literal or an
    // inline collection there makes the assert a statement about constants.
    if matches!(
        climb_past_parens_down(other).kind(),
        "string"
            | "concatenated_string"
            | "list"
            | "tuple"
            | "set"
            | "dictionary"
            | "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression"
    ) {
        return false;
    }
    let Some(assert_stmt) = comparison.parent() else {
        return false;
    };
    if assert_stmt.kind() != "assert_statement" {
        return false;
    }
    let mut cursor = assert_stmt.walk();
    let mut first = assert_stmt.named_children(&mut cursor);
    first.next().map(|n| n.id()) == Some(comparison.id())
}

/// The expression inside any number of `parenthesized_expression` wrappers,
/// walking *down*: `("/x")` is the string, for the purpose of deciding
/// whether an operand is a literal.
fn climb_past_parens_down(node: Node<'_>) -> Node<'_> {
    let mut current = node;
    while current.kind() == "parenthesized_expression" {
        let mut cursor = current.walk();
        let Some(inner) = current.named_children(&mut cursor).next() else {
            break;
        };
        current = inner;
    }
    current
}

/// Returns `true` if the operator token of `comparison_operator` is `==` or
/// `!=`. The token is an unnamed child, like `in` in
/// [`comparison_uses_in_operator`].
fn comparison_uses_equality_operator(comparison: Node<'_>) -> bool {
    let mut cursor = comparison.walk();
    let found = comparison
        .children(&mut cursor)
        .any(|child| !child.is_named() && matches!(child.kind(), "==" | "!="));
    found
}

/// Returns `true` if any of `comparison_operator`'s **unnamed** child
/// tokens is the keyword `in`. tree-sitter-python represents the
/// operator token as an unnamed child with `kind() == "in"`.
fn comparison_uses_in_operator(comparison: Node<'_>) -> bool {
    let mut cursor = comparison.walk();
    for child in comparison.children(&mut cursor) {
        if child.is_named() {
            continue;
        }
        if child.kind() == "in" {
            return true;
        }
    }
    false
}

/// Is `string_node` inside the body of a function whose decorator chain
/// ends in `fixture` (i.e. `@pytest.fixture` or a bare `@fixture` alias)?
///
/// Recognises the pattern of a pytest fixture function that returns
/// fixture data — strings in such a body are documentation / sample data,
/// not request targets. The `projects` corpus has a handful of these
/// (top-level `@pytest.fixture` functions returning dataclasses with
/// hard-coded GitHub URLs).
///
/// Note: `iter_test_functions` only iterates `test_*`-named functions, so
/// today most fixture functions are not even visited by ZR005. This
/// carve-out is intentionally a belt-and-braces guard that also handles
/// any future widening of the iterated set, and locks in the principle
/// that "string in a fixture body is not a mystery guest".
///
/// Matches the chain length being exactly 1 (`@fixture`) or 2
/// (`@pytest.fixture`); other shapes are not common enough in practice to
/// warrant matching.
fn is_in_pytest_fixture_function(string_node: Node<'_>, source: &str) -> bool {
    let mut ancestor = string_node.parent();
    while let Some(node) = ancestor {
        if node.kind() == "function_definition" {
            return function_has_pytest_fixture_decorator(node, source);
        }
        ancestor = node.parent();
    }
    false
}

/// Does the `function_definition` `fn_node` sit inside a
/// `decorated_definition` parent whose decorator chain ends in
/// `fixture` (i.e. `@pytest.fixture` or a bare `@fixture`)?
fn function_has_pytest_fixture_decorator(fn_node: Node<'_>, source: &str) -> bool {
    let Some(parent) = fn_node.parent() else {
        return false;
    };
    if parent.kind() != "decorated_definition" {
        return false;
    }
    let mut cursor = parent.walk();
    for child in parent.named_children(&mut cursor) {
        if child.kind() != "decorator" {
            continue;
        }
        let segments = decorator_chain_segments(child, source);
        // `@fixture` (segments = ["fixture"]) or `@pytest.fixture`
        // (segments = ["pytest", "fixture"]). Deeper chains
        // (`@foo.bar.fixture`) are unusual enough to leave to a future
        // extension if needed.
        if matches!(segments.as_slice(), ["fixture"] | ["pytest", "fixture"]) {
            return true;
        }
    }
    false
}

/// Is `string_node` the **value** of a `keyword_argument` whose **name**
/// is in [`URL_KWARG_NAMES`]?
///
/// Recognises the pattern `SomeClass(url="https://…")` — the literal is
/// a reference identity passed as a named URL/path argument, not an
/// external resource the test is accessing. Walks past any surrounding
/// `parenthesized_expression` wrappers before checking the parent node.
///
/// Example shapes that are carved out (1c):
/// ```python
/// repo = build_repo(url="https://github.com/o/r")
/// obj  = MyClass(endpoint="https://api.example.com/")
/// ```
fn is_in_url_kwarg(string_node: Node<'_>, source: &str) -> bool {
    let current = climb_past_parens(string_node);
    let Some(parent) = current.parent() else {
        return false;
    };
    if parent.kind() != "keyword_argument" {
        return false;
    }
    // The string must be the `value` field, not the `name` field.
    let Some(value) = parent.child_by_field_name("value") else {
        return false;
    };
    if value.id() != current.id() {
        return false;
    }
    // The `name` field must be an identifier in URL_KWARG_NAMES.
    let Some(name_node) = parent.child_by_field_name("name") else {
        return false;
    };
    let Ok(name) = name_node.utf8_text(source.as_bytes()) else {
        return false;
    };
    URL_KWARG_NAMES.contains(&name)
}

/// Is `string_node` the **value** of a dict `pair` whose **key** is a
/// string literal in [`URL_KWARG_NAMES`]?
///
/// Recognises the pattern `{"url": "https://…"}` — the literal is the
/// URL/path value of a named config dict entry, not an external resource
/// the test is directly accessing. Walks past any surrounding
/// `parenthesized_expression` wrappers before checking the parent node.
///
/// The key MUST be a string literal — a non-string key (e.g. a variable
/// `KEY`) does NOT trigger this carve-out.
///
/// Example shapes that are carved out (1d):
/// ```python
/// cfg = {"url": "https://github.com/o/r"}
/// params = {"endpoint": "https://api.example.com/"}
/// ```
fn is_in_url_dict_pair(string_node: Node<'_>, source: &str) -> bool {
    let current = climb_past_parens(string_node);
    let Some(parent) = current.parent() else {
        return false;
    };
    if parent.kind() != "pair" {
        return false;
    }
    // The string must be the `value` field, not the `key` field.
    let Some(value) = parent.child_by_field_name("value") else {
        return false;
    };
    if value.id() != current.id() {
        return false;
    }
    // The `key` field must itself be a string literal in URL_KWARG_NAMES.
    let Some(key) = parent.child_by_field_name("key") else {
        return false;
    };
    if key.kind() != "string" {
        // Non-string key (e.g. an identifier / variable) — carve-out does not apply.
        return false;
    }
    let Some(key_content) = string_content(key, source) else {
        return false;
    };
    URL_KWARG_NAMES.contains(&key_content)
}

/// Truncate `s` to at most `max` characters, appending `...` when we cut.
/// Counts characters (not bytes) so multi-byte literals don't slice on a
/// UTF-8 boundary.
fn truncate_for_message(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push_str("...");
    out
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
        ZR005_MYSTERY_GUEST.check(&ctx, &mut out);
        out
    }

    #[test]
    fn fires_on_absolute_unix_path() {
        let src = "\
def test_reads():
    data = open(\"/etc/myapp/config\").read()
    assert data
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].code, "ZR005");
        assert_eq!(out[0].line, 2);
        assert!(out[0].message.contains("/etc/myapp/config"));
    }

    #[test]
    fn fires_on_https_url() {
        let src = "\
def test_fetches():
    r = get(\"https://api.example.com/v1\")
    assert r
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.contains("https://api.example.com/v1"));
    }

    #[test]
    fn fires_on_home_path() {
        let src = "\
def test_reads_home():
    data = open(\"~/data.txt\").read()
    assert data
";
        let out = run(src);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn fires_on_windows_drive_path() {
        // Raw string so we don't have to escape backslashes in the Python
        // literal; tree-sitter-python still parses this as a `string`.
        let src = "\
def test_windows():
    data = open(r\"C:\\Users\\alice\\data.txt\").read()
    assert data
";
        let out = run(src);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn fires_once_per_literal_in_same_test() {
        let src = "\
def test_two():
    a = open(\"/etc/a\").read()
    b = get(\"https://api.example.com\")
    assert a and b
";
        let out = run(src);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].line, 2);
        assert_eq!(out[1].line, 3);
    }

    #[test]
    fn does_not_fire_on_relative_path() {
        let src = "\
def test_relative():
    data = open(\"fixtures/sample.json\").read()
    assert data
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_assert_message_string() {
        let src = "\
def test_msg():
    assert exists(p), \"/etc/hosts should be there\"
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn allowed_prefix_silences_matching_literal() {
        let src = "\
def test_local():
    r = get(\"http://localhost:8080/v1\")
    assert r
";
        let mut cfg = Config::default().rule_config();
        cfg.zr005.allowed_prefixes = vec!["http://localhost".to_string()];
        assert!(run_with(src, &cfg).is_empty());
    }

    #[test]
    fn allowed_prefix_does_not_silence_other_literals() {
        let src = "\
def test_mixed():
    r = get(\"http://localhost/\")
    s = get(\"https://api.example.com/\")
    assert r and s
";
        let mut cfg = Config::default().rule_config();
        cfg.zr005.allowed_prefixes = vec!["http://localhost".to_string()];
        let out = run_with(src, &cfg);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.contains("https://api.example.com"));
    }

    #[test]
    fn does_not_fire_on_fstring_literal() {
        // f-strings are deliberately out of scope in v0.1.
        let src = "\
def test_fstring():
    base = \"example.com\"
    r = get(f\"https://{base}/v1\")
    assert r
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn fires_on_method_of_test_class() {
        let src = "\
class TestThing:
    def test_method(self):
        data = open(\"/etc/hosts\").read()
        assert data
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].line, 3);
    }

    #[test]
    fn does_not_fire_on_mystery_literal_outside_any_test() {
        let src = "\
def _helper():
    return open(\"/etc/hosts\").read()


def test_ok():
    data = _helper()
    assert data
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_parenthesized_assert_message() {
        // `assert cond, ("msg")` — the literal is still the failure
        // message, even though the grammar wraps it in a
        // `parenthesized_expression`.
        let src = "\
def test_msg():
    assert exists(p), (\"/etc/hosts should be there\")
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn truncates_long_literal_in_message() {
        // A pathological long literal should not produce a multi-kilobyte
        // finding message.
        let long_path = "/".to_string() + &"a".repeat(500);
        let src = format!("def test_long():\n    open(\"{long_path}\")\n    assert True\n");
        let out = run(&src);
        assert_eq!(out.len(), 1);
        // Message length stays bounded — the literal contribution is
        // capped at MESSAGE_LITERAL_MAX (+ ellipsis + format prefix).
        assert!(
            out[0].message.len() < 200,
            "ZR005 message should be bounded; got {} chars",
            out[0].message.len()
        );
        assert!(out[0].message.contains("..."), "expected truncation marker in message");
    }

    #[test]
    fn empty_allowed_prefix_does_not_silence_findings() {
        // Regression guard: an empty-string prefix would trivially match
        // every literal via `starts_with("")`. Config layer strips empty
        // entries; here we verify the rule code is safe even if such an
        // entry leaks through.
        let src = "\
def test_url():
    r = get(\"https://api.example.com\")
    assert r
";
        let mut cfg = Config::default().rule_config();
        cfg.zr005.allowed_prefixes = vec![String::new()];
        // The rule must NOT silence the finding just because the empty
        // string is technically a prefix of every literal.
        let out = run_with(src, &cfg);
        assert_eq!(out.len(), 1, "empty prefix must not silence ZR005");
    }

    #[test]
    fn fires_on_logger_call_with_url() {
        // Strings used as call arguments to non-assert functions still
        // count — v0.1 is deliberately opinionated.
        let src = "\
def test_logs():
    logger.info(\"https://api.example.com\")
    assert True
";
        let out = run(src);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn does_not_fire_on_client_get_url() {
        // `client.get("/api/v1/users")` is the canonical FastAPI /
        // Starlette TestClient pattern. The path literal is a fixture-like
        // route reference, not a mystery guest — skip it.
        let src = "\
def test_lists_users():
    resp = client.get(\"/api/v1/users\")
    assert resp.ok
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_self_test_client_post() {
        let src = "\
class TestUsers:
    def test_creates(self):
        resp = self.test_client.post(\"/users\")
        assert resp.ok
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_async_client_method_chain() {
        // `await self.async_client.post("/users", json=...)` — the URL
        // string is still the first positional argument of the `.post`
        // call, so the heuristic kicks in.
        let src = "\
class TestUsers:
    async def test_creates(self):
        resp = await self.async_client.post(\"/users\", json={\"name\": \"a\"})
        assert resp.ok
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_app_get_path() {
        // Lock in the `app` receiver: `app.get("/x")` is recognised as a
        // TestClient call and the route literal is skipped.
        let src = "\
def test_requests():
    resp = app.get(\"/x\")
    assert resp.ok
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn fires_on_app_request_second_positional() {
        // Design decision: the TestClient heuristic skips only the FIRST
        // positional string argument. `.request(...)` is unusual in that
        // its URL is the SECOND positional (the first being the HTTP
        // method name like `"GET"`). Rather than special-case `.request`
        // we keep the predicate uniform — first-positional only — and
        // accept that `app.request("GET", "/x")` will still flag `/x`.
        let src = "\
def test_requests():
    resp = app.request(\"GET\", \"/x\")
    assert resp.ok
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.contains("/x"));
    }

    #[test]
    fn fires_on_non_first_positional_url() {
        // A URL hidden inside a kwarg dict value still fires — the
        // TestClient skip only applies to the first positional argument.
        let src = "\
def test_with_headers():
    resp = client.get(\"/healthz\", headers={\"x\": \"https://leak.example.com/\"})
    assert resp.ok
";
        let out = run(src);
        // `/healthz` is skipped (first positional). The leak URL inside
        // the dict is a string nested inside a `dictionary` literal — it
        // is NOT the first positional argument of the `.get` call.
        assert_eq!(out.len(), 1);
        assert!(out[0].message.contains("https://leak.example.com/"));
    }

    #[test]
    fn fires_when_receiver_name_not_in_heuristic() {
        // `random_thing` is not a known receiver → ZR005 still fires.
        let src = "\
def test_misc():
    resp = random_thing.get(\"/x\")
    assert resp.ok
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.contains("/x"));
    }

    #[test]
    fn fires_on_unknown_method_on_client() {
        // `client.weirdmethod("/x")` — `weirdmethod` is not in
        // HTTP_METHODS, so the heuristic doesn't apply and ZR005 fires.
        let src = "\
def test_weird():
    resp = client.weirdmethod(\"/x\")
    assert resp.ok
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.contains("/x"));
    }

    #[test]
    fn does_not_fire_on_authenticated_client_get() {
        // `authenticated_client` is the canonical pytest fixture name in
        // alma / esl test suites — exercise the literal-list addition.
        let src = "\
def test_lists_users():
    resp = authenticated_client.get(\"/api/users\")
    assert resp.ok
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_suffix_match_kube_client_get() {
        // `*_client` suffix match — `kube_client` is not in the literal
        // list but should still be recognised as a TestClient receiver.
        let src = "\
def test_lists_pods():
    resp = kube_client.get(\"/api/v1/pods\")
    assert resp.ok
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_self_admin_client_post() {
        // Suffix match also applies through `self.<X>`.
        let src = "\
class TestAdmin:
    def test_creates(self):
        resp = self.admin_client.post(\"/items\", json={\"x\": 1})
        assert resp.ok
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_slash_literals_that_are_not_paths() {
        // #54: markup and separators start with `/` but name no file:
        // `/>` closes an XML tag, `/` and `//` split strings, `/ ` is
        // an operator in a formula.
        let src = "\
def test_split():
    svg = \"<rect/><path/>\"
    a, b = svg.split(\"/>\", 1)
    parts = \"a/b\".split(\"/\")
    c = \"x//y\".split(\"//\")
    expr = \"/ 2\"
    assert a and b and parts and c and expr
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn fires_on_absolute_paths_after_slash_tightening() {
        // A path character after the leading slash still marks a path.
        let src = "\
def test_reads():
    a = open(\"/etc/hosts\")
    b = open(\"/.config\")
    c = open(\"/_data\")
    d = open(\"/~user\")
    assert a and b and c and d
";
        assert_eq!(run(src).len(), 4);
    }

    #[test]
    fn does_not_fire_on_route_of_inline_test_client_constructor() {
        // #54: `TestClient(app).get(...)` — the receiver is a client
        // constructed in place, not a named variable.
        let src = "\
def test_render(app):
    resp = TestClient(app).get(\"/bubbles/render\", params={})
    other = httpx.AsyncClient(app=app).post(\"/x\")
    assert resp.ok and other
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn fires_on_route_of_non_client_constructor_call() {
        let src = "\
def test_reads():
    data = Storage(root).get(\"/etc/hosts\")
    assert data
";
        assert_eq!(run(src).len(), 1);
    }

    #[test]
    fn does_not_fire_on_sql_comment_literal() {
        // `/* ... */` is a SQL / C-style comment. parlint had one ZR005
        // hit on a SQL audit query — silence it.
        let src = "\
def test_query():
    sql = \"/* warm up cache */ SELECT 1\"
    assert sql
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_mock_return_value_assignment_rhs() {
        // cteni's 48-hit pattern: configuring `.return_value` with a
        // path string is mock setup, not a request target.
        let src = "\
def test_uses_mock():
    mock_repo.return_value = \"/srv/data/file.txt\"
    assert mock_repo.return_value
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_chained_attribute_return_value_rhs() {
        // The carve-out works for chained attributes too —
        // `a.b.return_value = "..."` — since `attribute`'s `attribute`
        // field always points at the rightmost name.
        let src = "\
def test_uses_chain():
    mock_obj.get.return_value = \"/api/v1/users\"
    assert mock_obj.get.return_value
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_mock_side_effect_assignment_rhs() {
        let src = "\
def test_uses_side_effect():
    mock_obj.side_effect = \"/var/run/socket\"
    assert mock_obj.side_effect
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_any_attribute_assignment_rhs() {
        // Entry #86 widened the mock-RHS carve-out: a literal assigned to
        // ANY object attribute (not just `return_value` / `side_effect`)
        // is setup data, not a resource the test opens. This was
        // previously asserted to FIRE (`fires_on_mock_other_attribute_
        // assignment_rhs`); the requirement changed — esl's
        // `obj.pdf_path = "/etc/hosts"` is the canonical false-positive.
        let src = "\
def test_uses_pdf_path():
    obj.pdf_path = \"/etc/hosts\"
    assert obj.pdf_path
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_helper_wrapped_attribute_rhs() {
        // Introspect's ~51-hit shape: the path is one indirection deep —
        // a direct argument of a helper call that is the attribute-RHS.
        let src = "\
def test_uses_helper_rhs():
    mock_run.return_value = _make_completed_process(\"/home/user/.git\")
    assert mock_run.return_value
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn fires_on_helper_wrapped_plain_assignment_rhs() {
        // Guard the attribute-target requirement: the same helper-wrapped
        // literal assigned to a plain identifier (not an attribute) is NOT
        // carved out — `path = helper("/etc/hosts")` still fires.
        let src = "\
def test_plain_target():
    path = _make_path(\"/etc/hosts\")
    assert path
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.contains("/etc/hosts"));
    }

    #[test]
    fn fires_on_attribute_rhs_two_indirections_deep() {
        // The indirection is exactly one call deep. A literal nested two
        // calls deep (`obj.attr = outer(inner("/path"))`) is NOT carved —
        // it is the argument of `inner`, whose result is an argument of
        // `outer`, so the literal's grandparent call is not the RHS.
        let src = "\
def test_double_wrap():
    obj.attr = outer(inner(\"/etc/hosts\"))
    assert obj.attr
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.contains("/etc/hosts"));
    }

    #[test]
    fn fires_on_plain_identifier_assignment_rhs() {
        // Sanity: assigning a path to a bare identifier (not an attribute)
        // is the canonical mystery guest and still fires.
        let src = "\
def test_plain():
    path = \"/etc/hosts\"
    assert path
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.contains("/etc/hosts"));
    }

    #[test]
    fn does_not_fire_on_header_assertion_substring_check() {
        // alma's 2-hit pattern: `assert "..." in response.headers["..."]`.
        let src = "\
def test_redirect_target():
    resp = client.get(\"/login\")
    assert \"/dashboard\" in resp.headers[\"location\"]
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_membership_assert_against_response_text() {
        // Entry #86 widened the membership carve-out beyond `.headers[...]`
        // subscripts: esl's `assert "/login" in response.text` searches a
        // runtime attribute value — the literal is a needle, not a target.
        let src = "\
def test_login_link_present():
    resp = client.get(\"/page\")
    assert \"/login\" in resp.text
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn fires_on_not_in_membership_assert() {
        // `not in` asserts the *absence* of a path — a real expectation,
        // not a substring lookup. The carve-out matches only the bare `in`
        // token, so this still fires.
        let src = "\
def test_no_login_link():
    assert \"/login\" not in resp.text
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.contains("/login"));
    }

    #[test]
    fn fires_on_chained_membership_comparison() {
        // A chained comparison (`"/a" in b in c`) has three named operands,
        // so the carve-out's `[lhs, rhs]` destructure fails and the literal
        // falls through to fire — the chained shape is not the simple
        // needle-in-runtime-value pattern.
        let src = "\
def test_chained():
    assert \"/login\" in a in resp.text
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.contains("/login"));
    }

    #[test]
    fn does_not_fire_on_membership_assert_against_call_rhs() {
        // A dynamic call RHS also qualifies — `assert "/x" in resp.json()`.
        let src = "\
def test_body_contains():
    assert \"/admin\" in resp.json()
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn fires_on_membership_check_when_rhs_is_not_headers_subscript() {
        // The membership carve-out (entry #86) excludes inline collection
        // displays on the RHS. When the RHS is a list literal, every
        // hand-written URL/path constant still fires — including the LHS
        // needle. The carve-out only suppresses searches against a dynamic
        // (non-literal-collection) right-hand operand.
        let src = "\
def test_in_list_of_urls():
    assert \"/dashboard\" in [\"https://example.com/x\", \"/dashboard\"]
";
        let out = run(src);
        // Three string literals trip the path/URL prefix: `/dashboard`
        // on the LHS, `https://…` and `/dashboard` inside the list.
        // None are silenced because the RHS subscript-on-`.headers`
        // shape is not present.
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn does_not_fire_on_string_inside_pytest_fixture_function() {
        // `@pytest.fixture` function bodies hold fixture data, not
        // request targets. Note this is forward-compat: today's
        // `iter_test_functions` filter already skips fixtures, but the
        // carve-out locks in the principle.
        //
        // Inside the fixture, we deliberately *name* the function
        // `test_data` (starts with `test_`) so it IS visited by
        // `iter_test_functions`. The carve-out must still kick in.
        let src = "\
import pytest

@pytest.fixture
def test_data():
    return \"https://api.example.com/fixture\"
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_bare_fixture_alias() {
        // `from pytest import fixture` lets users decorate with bare
        // `@fixture`. The carve-out matches that shape too.
        let src = "\
from pytest import fixture

@fixture
def test_data():
    return \"https://api.example.com/fixture\"
";
        assert!(run(src).is_empty());
    }

    // NOTE: This test was previously named `fires_on_url_in_regular_test_function_not_fixture`
    // and asserted that `build_repo(url="https://github.com/owner/repo")` FIRES.
    // That premise is intentionally inverted by carve-out 1c: when the literal is
    // the value of a keyword argument whose name is in URL_KWARG_NAMES (e.g. `url=`),
    // it is treated as a reference identity declaration, not a mystery guest.
    // The test is renamed and its assertion updated accordingly.
    #[test]
    fn does_not_fire_on_url_kwarg_value() {
        // 1c carve-out: `url=` is in URL_KWARG_NAMES, so the literal is
        // a reference identity, not a mystery guest. This is the canonical
        // GithubProject(url=...) / build_repo(url=...) pattern.
        let src = "\
def test_uses_url_inline():
    repo = build_repo(url=\"https://github.com/owner/repo\")
    assert repo
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn fires_on_url_in_non_url_kwarg() {
        // Guard: a non-listed kwarg name (`data`) does not trigger 1c.
        let src = "\
def test_uses_data_kwarg():
    result = make_thing(data=\"https://leak.example.com/\")
    assert result
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.contains("https://leak.example.com/"));
    }

    #[test]
    fn fires_on_headers_membership_check_outside_assert() {
        // Lock in the `assert_statement` guard inside
        // `is_in_response_headers_membership_check`. The carve-out is
        // scoped *exactly* to membership checks that are the asserted
        // expression of an `assert_statement`. A bare `if "/x" in
        // resp.headers["L"]:` reuses the same `comparison_operator` shape
        // but is NOT an assertion — the literal should still fire.
        //
        // Without this test, a future refactor that drops the assert-
        // statement check would silently widen the carve-out and only
        // corpus testing would catch the regression.
        let src = "\
def test_inline_membership():
    resp = client.get(\"/login\")
    if \"/dashboard\" in resp.headers[\"location\"]:
        handle()
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.contains("/dashboard"));
    }

    #[test]
    fn fires_on_client_like_name_without_underscore_client_suffix() {
        // `clientmgr` ends with `client` but NOT with `_client` — the
        // suffix matcher requires the underscore separator, so this
        // still fires.
        let src = "\
def test_mgr():
    resp = clientmgr.get(\"/x\")
    assert resp.ok
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.contains("/x"));
    }

    // ── 1c: kwarg-name aware carve-out ──────────────────────────────────────

    #[test]
    fn does_not_fire_on_url_kwarg_with_https_url() {
        // 1c positive: `url=` is in URL_KWARG_NAMES; the GitHub URL is a
        // reference identity, not a mystery guest.
        let src = "\
def test_builds_repo():
    repo = build_repo(url=\"https://github.com/o/r\")
    assert repo
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn fires_on_https_url_in_non_listed_kwarg() {
        // 1c negative: `data` is not in URL_KWARG_NAMES, so the literal fires.
        let src = "\
def test_makes_thing():
    result = make_thing(data=\"https://leak.example.com/\")
    assert result
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.contains("https://leak.example.com/"));
    }

    #[test]
    fn does_not_fire_on_endpoint_kwarg() {
        // 1c positive: `endpoint` is in URL_KWARG_NAMES.
        let src = "\
def test_endpoint():
    client = MyClient(endpoint=\"https://github.com/o/r\")
    assert client
";
        assert!(run(src).is_empty());
    }

    // ── 1d: dict-pair-value aware carve-out ─────────────────────────────────

    #[test]
    fn does_not_fire_on_url_dict_pair_value() {
        // 1d positive: `{"url": "..."}` — key is the string `"url"` which
        // is in URL_KWARG_NAMES; the value URL is not a mystery guest.
        let src = "\
def test_cfg():
    cfg = {\"url\": \"https://github.com/o/r\"}
    assert cfg
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn fires_on_https_url_in_non_listed_dict_key() {
        // 1d negative: `"data"` is not in URL_KWARG_NAMES, so the URL fires.
        let src = "\
def test_data_dict():
    d = {\"data\": \"https://leak.example.com/\"}
    assert d
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.contains("https://leak.example.com/"));
    }

    #[test]
    fn fires_on_https_url_in_dict_pair_with_non_string_key() {
        // 1d guard: the key must be a string literal. A non-string key
        // (an identifier like `KEY`) does NOT trigger the carve-out.
        let src = "\
def test_var_key():
    d = {KEY: \"https://leak.example.com/\"}
    assert d
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.contains("https://leak.example.com/"));
    }

    // --- Equality-assert carve-out ---

    #[test]
    fn does_not_fire_on_expected_path_in_equality_assert() {
        // aesop generates URLs; its tests state the expected output as a
        // literal. That is test data, not a resource the test reaches for.
        let src = "\
def test_tool_page_url():
    assert page_url(\"biston\") == \"/biston/\"
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_literal_on_the_left_of_equality_assert() {
        let src = "\
def test_logo_path():
    assert \"/static/img/x.svg\" == logo_path(\"x\")
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_url_in_inequality_assert() {
        let src = "\
def test_home_is_not_external():
    assert home_url() != \"https://x\"
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_expected_collection_in_equality_assert() {
        // The expected value can be a whole list of paths; every element is
        // still test data.
        let src = "\
def test_nav_links():
    assert nav_links() == [\"/biston/\", \"/zorilla/\", (\"https://x\", \"/y\")]
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_expected_dict_in_equality_assert() {
        let src = "\
def test_asset_map():
    assert asset_map() == {\"logo\": \"/static/img/x.svg\", \"/y\": 1}
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_parenthesised_operand_in_equality_assert() {
        let src = "\
def test_parens():
    assert (page_url(\"biston\")) == (\"/biston/\")
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn fires_on_equality_between_two_literals() {
        // Nothing runtime on either side: the assert is a statement about
        // constants, and the carve-out is for expected *results*.
        let src = "\
def test_constant():
    assert \"/etc/hosts\" == \"/etc/hosts\"
";
        assert_eq!(run(src).len(), 2);
    }

    #[test]
    fn fires_on_equality_against_an_inline_collection_of_literals() {
        let src = "\
def test_constant_list():
    assert \"/etc/hosts\" == [\"/etc/hosts\"]
";
        assert_eq!(run(src).len(), 2);
    }

    #[test]
    fn fires_on_ordering_comparison() {
        let src = "\
def test_ordering():
    assert path < \"/etc/hosts\"
";
        assert_eq!(run(src).len(), 1);
    }

    #[test]
    fn fires_on_chained_equality() {
        let src = "\
def test_chained():
    assert a == \"/etc/hosts\" == b
";
        assert_eq!(run(src).len(), 1);
    }

    #[test]
    fn fires_on_equality_that_is_not_the_asserted_expression() {
        // A comparison as a call argument is not an assertion about the
        // literal; the literal is still an argument to something.
        let src = "\
def test_nested():
    assert check(url == \"https://x\")
";
        assert_eq!(run(src).len(), 1);
    }

    #[test]
    fn fires_on_literal_reached_through_a_call_inside_the_operand() {
        // `open("/etc/hosts").read() == y` opens the path; the comparison is
        // incidental.
        let src = "\
def test_reads_then_compares():
    assert open(\"/etc/hosts\").read() == expected
";
        assert_eq!(run(src).len(), 1);
    }

    #[test]
    fn fires_on_equality_outside_an_assert() {
        let src = "\
def test_compares_outside_assert():
    same = url == \"https://x\"
    assert same
";
        assert_eq!(run(src).len(), 1);
    }

    #[test]
    fn does_not_fire_on_url_with_reserved_non_resolvable_tld() {
        // Issue #22: `.invalid`, `.test` and `.example` can never resolve
        // (RFC 2606 / RFC 6761), so such a URL is synthetic by definition.
        let src = "\
def test_urls():
    a = get(\"https://example.invalid/project\")
    b = get(\"http://api.test/v1\")
    c = get(\"https://user@host.example:8443/x?y#z\")
    assert a and b and c
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn has_reserved_tld_strips_authority_decorations() {
        for (input, expected) in [
            ("example.invalid/x", true),
            ("Example.INVALID", true),
            ("api.test?x=1", true),
            ("api.test#frag", true),
            ("u:p@host.example:8443/x", true),
            ("example.invalid./x", true),
            ("invalid.example.com/x", false),
            ("example.com", false),
            ("invalid", false),
            ("localhost:8000/x", false),
            ("", false),
        ] {
            assert_eq!(has_reserved_tld(input), expected, "{input}");
        }
    }

    #[test]
    fn fires_on_url_whose_host_only_contains_a_reserved_label() {
        // The reserved name has to be the TLD: `invalid.example.com` is
        // a real, resolvable host.
        let src = "\
def test_fetch():
    r = get(\"https://invalid.example.com/x\")
    assert r
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].line, 2);
    }

    #[test]
    fn fires_on_example_com_url() {
        // RFC 2606 reserves example.com for documentation but it resolves,
        // so fetching it is a real network dependency.
        let src = "\
def test_fetch():
    r = get(\"https://example.com/x\")
    assert r
";
        assert_eq!(run(src).len(), 1);
    }

    #[test]
    fn does_not_fire_on_argument_of_pure_parser() {
        // `urlparse` / `PurePosixPath` only parse their argument; they
        // cannot open or fetch it, so the literal is parser input.
        let src = "\
from pathlib import PurePosixPath
from urllib.parse import urlparse

def test_url_parser():
    result = urlparse(\"https://api.example.com/project\")
    assert result.path == \"/project\"

def test_pure_path():
    path = PurePosixPath(\"/fictional/input.txt\")
    assert path.name == \"input.txt\"

def test_qualified_parser():
    parts = urllib.parse.urlsplit(\"https://api.example.com/x\")
    assert parts.netloc
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn fires_on_path_constructor_by_default() {
        // `Path(...)` is not in the built-in pure set: `Path("/etc/x")`
        // is usually followed by `.read_text()`. Projects that use
        // absolute paths as parser input opt in via `extra_pure_callees`.
        let src = "\
from pathlib import Path

def test_literal_error_context():
    path = Path(\"/fictional/input.txt\")
    assert str(path) == \"/fictional/input.txt\"
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].line, 4);
        assert_eq!(out[0].column, 17);
    }

    #[test]
    fn fires_on_unlisted_receiver_without_config() {
        // `viewer` is neither built in nor `_client`-suffixed.
        let src = "\
def test_bundle_list_is_served(viewer):
    assert viewer.get(\"/bundles\").status_code == 200
";
        assert_eq!(run(src).len(), 1);
    }

    #[test]
    fn extra_client_receivers_silences_listed_receiver() {
        let src = "\
def test_bundle_list_is_served(viewer):
    assert viewer.get(\"/\").status_code == 200
    resp = anon.post(\"/login\")
";
        let mut cfg = Config::default().rule_config();
        cfg.zr005.client_receivers.insert("viewer".to_string());
        cfg.zr005.client_receivers.insert("anon".to_string());
        assert!(run_with(src, &cfg).is_empty());
    }

    #[test]
    fn extra_client_receivers_applies_to_self_attribute() {
        let src = "\
class TestBundles:
    def test_lists(self):
        resp = self.viewer.get(\"/bundles\")
        assert resp.ok
";
        let mut cfg = Config::default().rule_config();
        cfg.zr005.client_receivers.insert("viewer".to_string());
        assert!(run_with(src, &cfg).is_empty());
    }

    #[test]
    fn extra_client_receivers_keeps_non_route_literals_firing() {
        // Only the first positional argument of an HTTP verb is a route.
        let src = "\
def test_fetch(viewer):
    data = viewer.load(\"/etc/hosts\")
    assert data
";
        let mut cfg = Config::default().rule_config();
        cfg.zr005.client_receivers.insert("viewer".to_string());
        assert_eq!(run_with(src, &cfg).len(), 1);
    }

    #[test]
    fn does_not_fire_on_route_of_param_annotated_as_test_client() {
        let src = "\
def test_bundle_list_is_served(viewer: TestClient) -> None:
    assert viewer.get(\"/\").status_code == 200
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_fire_on_route_of_param_annotated_with_dotted_client_type() {
        let src = "\
async def test_lists(api_conn: httpx.AsyncClient, web: flask.testing.FlaskClient, raw: httpx.Client = None):
    await api_conn.get(\"/a\")
    web.post(\"/b\")
    raw.delete(\"/c\")
";
        assert!(run(src).is_empty());
    }

    #[test]
    fn fires_when_param_annotation_is_not_a_client_type() {
        let src = "\
def test_reads(store: Storage):
    data = store.get(\"/etc/hosts\")
    assert data
";
        assert_eq!(run(src).len(), 1);
    }

    #[test]
    fn client_annotation_does_not_leak_into_another_test() {
        let src = "\
def test_one(viewer: TestClient):
    assert viewer.get(\"/bundles\").ok


def test_two(viewer):
    assert viewer.get(\"/bundles\").ok
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].line, 6);
    }

    #[test]
    fn extra_pure_callees_silences_listed_constructor() {
        let src = "\
from pathlib import Path

def test_literal_error_context():
    path = Path(\"/fictional/input.txt\")
    assert str(path) == \"/fictional/input.txt\"
";
        let mut cfg = Config::default().rule_config();
        cfg.zr005.pure_callees.insert("Path".to_string());
        assert!(run_with(src, &cfg).is_empty());
    }

    #[test]
    fn fires_on_literal_nested_inside_pure_callee_argument() {
        // Only a direct argument is parser input; a literal reached
        // through another call is whatever that call does with it.
        let src = "\
def test_url_parser():
    result = urlparse(fetch(\"https://api.example.com/project\"))
    assert result.path
";
        let out = run(src);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].line, 2);
    }

    #[test]
    fn fires_on_method_call_on_pure_parser_result() {
        // `open("/x")` is not a parser, whatever surrounds it.
        let src = "\
def test_read():
    data = urlparse(open(\"/etc/hosts\").read())
    assert data
";
        assert_eq!(run(src).len(), 1);
    }
}
