//! Configuration loading for zorilla.
//!
//! Two surfaces live here:
//!
//! 1. [`Config`] — discovery globs and raw per-rule tables as read from
//!    either `[tool.zorilla]` in `pyproject.toml` or a standalone
//!    `zorilla.toml`. This is what the CLI constructs and threads into
//!    [`crate::lint`].
//! 2. [`RuleConfig`] — a typed per-rule projection of the above, computed
//!    by [`Config::rule_config`] and handed to every rule via
//!    [`crate::rules::Context::config`]. Rules read only from
//!    [`RuleConfig`]; the raw TOML tables never reach them.
//!
//! Rule-specific config shapes defined so far: [`Zr003Config`] (assertion
//! helpers), [`Zr004Config`] (`max_asserts`), [`Zr005Config`]
//! (`allowed_prefixes`, `extra_pure_callees`, `extra_client_receivers`), [`Zr006Config`] (`max_patches`), and
//! [`Zr008Config`] (`max_patches` for context-manager patches) and
//! [`Zr009Config`] (`costly_fixtures`, `max_costly_cases`). Future
//! phases add more.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// Default include globs — pytest's idiomatic layouts.
pub const DEFAULT_INCLUDE: &[&str] =
    &["tests/**/*.py", "**/test_*.py", "**/*_test.py", "**/conftest.py"];

/// Default exclude globs.
pub const DEFAULT_EXCLUDE: &[&str] = &["**/fixtures/**"];

/// Default `ZR004.max_asserts` — anything strictly greater fires the rule.
pub const DEFAULT_ZR004_MAX_ASSERTS: usize = 4;

/// Default `ZR006.max_patches` — anything strictly greater fires the rule.
pub const DEFAULT_ZR006_MAX_PATCHES: usize = 3;

/// Default `ZR008.max_patches` — anything strictly greater fires the rule.
pub const DEFAULT_ZR008_MAX_PATCHES: usize = 3;

/// Default `ZR009.max_costly_cases` — a grid of strictly more cases over a
/// costly fixture fires the rule.
pub const DEFAULT_ZR009_MAX_COSTLY_CASES: u64 = 8;

/// Built-in assertion-helper names for ZR003.
///
/// Match is by the **final identifier** of the call target — so
/// `self.assertEqual(...)` and a bare `assertEqual(...)` both match
/// `assertEqual`. Users extend this list via
/// `[tool.zorilla.rules.ZR003] extra_helpers = [...]`.
pub const DEFAULT_ZR003_HELPERS: &[&str] = &[
    "assertEqual",
    "assertNotEqual",
    "assertTrue",
    "assertFalse",
    "assertIs",
    "assertIsNot",
    "assertIsNone",
    "assertIsNotNone",
    "assertIn",
    "assertNotIn",
    "assertIsInstance",
    "assertNotIsInstance",
    "assertRaises",
    "assertRaisesRegex",
    "assertWarns",
    "assertWarnsRegex",
    "assertAlmostEqual",
    "assertNotAlmostEqual",
    "assertGreater",
    "assertGreaterEqual",
    "assertLess",
    "assertLessEqual",
    "assertRegex",
    "assertNotRegex",
    "assertCountEqual",
    "assertListEqual",
    "assertTupleEqual",
    "assertDictEqual",
    "assertSetEqual",
    "assertMultiLineEqual",
    "assertSequenceEqual",
    "fail",
];

/// Built-in parse-only call targets for ZR005.
///
/// A string literal passed **directly** to one of these is parser input,
/// not a resource the test opens: `urlparse("https://…")` and
/// `PurePosixPath("/…")` cannot perform I/O on their argument by
/// construction. Match is by the **final identifier** of the call target,
/// so `urllib.parse.urlparse(...)` and a bare `urlparse(...)` both match.
///
/// `Path` is deliberately absent: `Path("/etc/x")` is usually followed by
/// `.read_text()`, which is exactly the mystery guest the rule exists for.
/// Suites that use absolute paths as parser input opt in via
/// `[tool.zorilla.rules.ZR005] extra_pure_callees = ["Path"]`.
pub const DEFAULT_ZR005_PURE_CALLEES: &[&str] = &[
    "urlparse",
    "urlsplit",
    "urljoin",
    "urldefrag",
    "PurePath",
    "PurePosixPath",
    "PureWindowsPath",
];

/// Make `path` absolute against the current directory, dropping `.`
/// components (`Path::new("/a/b/.").parent()` is `/a`, not `/a/b`).
///
/// A stand-in for `std::path::absolute`, which is newer than the MSRV.
pub(crate) fn absolutize(path: &Path) -> std::io::Result<PathBuf> {
    let joined =
        if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir()?.join(path) };
    Ok(joined.components().collect())
}

/// Built-in receiver names for the ZR005 `TestClient` route carve-out.
///
/// A call shaped like `<receiver>.<verb>("/path")` (or
/// `self.<receiver>.<verb>(...)`) on one of these names, with `<verb>` an
/// HTTP method, treats its first positional literal as a route, not a
/// mystery guest. Any name ending in `_client` also counts. Users extend
/// the list via `[tool.zorilla.rules.ZR005] extra_client_receivers = [...]`.
/// Deliberately omitted: browser-automation receivers like `e2e`, `page`,
/// `browser`.
pub const DEFAULT_ZR005_CLIENT_RECEIVERS: &[&str] =
    &["client", "http", "test_client", "app", "api", "async_client", "ac", "authenticated_client"];

/// Effective configuration after merging file + defaults.
#[derive(Debug, Clone)]
pub struct Config {
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    /// Raw per-rule tables as parsed from TOML.
    ///
    /// Exposed so [`Self::rule_config`] can project them into the typed
    /// per-rule structs used by the engine. Kept crate-visible-only — the
    /// public API is `rule_config()`.
    rules: RawRules,
    /// The file this config was read from, as an absolute path; `None`
    /// for [`Config::default`] (no config file found).
    source: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            include: DEFAULT_INCLUDE.iter().map(|s| (*s).to_string()).collect(),
            exclude: DEFAULT_EXCLUDE.iter().map(|s| (*s).to_string()).collect(),
            rules: RawRules::default(),
            source: None,
        }
    }
}

/// Typed per-rule configuration, derived from [`Config`].
///
/// The engine builds one of these per `lint()` call and threads it into
/// every [`crate::rules::Context`]. Rules read fields off it directly;
/// they never see raw TOML.
#[derive(Debug, Clone, Default)]
pub struct RuleConfig {
    /// Rule codes explicitly disabled via `[tool.zorilla.rules.ZR00X]
    /// enabled = false`.
    pub disabled: HashSet<&'static str>,
    /// Rule codes explicitly enabled via `[tool.zorilla.rules.ZR00X]
    /// enabled = true`. Only matters for rules that are off by default
    /// ([`crate::rules::Rule::default_enabled`] is `false`).
    pub enabled: HashSet<&'static str>,
    /// Knobs for ZR003.
    pub zr003: Zr003Config,
    /// Knobs for ZR004.
    pub zr004: Zr004Config,
    /// Knobs for ZR005.
    pub zr005: Zr005Config,
    /// Knobs for ZR006.
    pub zr006: Zr006Config,
    /// Knobs for ZR008.
    pub zr008: Zr008Config,
    /// Knobs for ZR009.
    pub zr009: Zr009Config,
}

impl RuleConfig {
    /// Does `rule` run under this configuration?
    ///
    /// An explicit `enabled = false` wins, then an explicit
    /// `enabled = true`, then the rule's own default. The engine and the
    /// fixture harness both go through here, so an off-by-default rule is
    /// switched on in exactly one way.
    #[must_use]
    pub fn is_enabled(&self, rule: &dyn crate::rules::Rule) -> bool {
        let code = rule.code();
        if self.disabled.contains(code) {
            return false;
        }
        self.enabled.contains(code) || rule.default_enabled()
    }
}

/// Typed knobs for `ZR003 no-assertion`.
#[derive(Debug, Clone)]
pub struct Zr003Config {
    /// Merged set of built-in + user-supplied assertion helper names.
    ///
    /// Matching is by the final identifier of a call target (see
    /// [`crate::ast::call_final_name`]).
    pub helpers: HashSet<String>,
}

impl Default for Zr003Config {
    fn default() -> Self {
        Self { helpers: DEFAULT_ZR003_HELPERS.iter().map(|s| (*s).to_string()).collect() }
    }
}

/// Typed knobs for `ZR004 assertion-roulette`.
#[derive(Debug, Clone)]
pub struct Zr004Config {
    /// Maximum number of bare `assert` statements allowed per test. The
    /// rule fires when `bare_count > max_asserts`.
    pub max_asserts: usize,
}

impl Default for Zr004Config {
    fn default() -> Self {
        Self { max_asserts: DEFAULT_ZR004_MAX_ASSERTS }
    }
}

/// Typed knobs for `ZR005 mystery-guest`.
#[derive(Debug, Clone)]
pub struct Zr005Config {
    /// String-literal prefixes that are *not* flagged as mystery guests.
    ///
    /// If a literal would otherwise fire (absolute path / URL / home path)
    /// but starts with any of these prefixes, the finding is suppressed.
    /// Matching is plain `str::starts_with`, case-sensitive, no globbing.
    /// Empty-string entries are stripped at load time (an empty prefix
    /// would silence every literal — almost always a config typo).
    pub allowed_prefixes: Vec<String>,
    /// Merged set of built-in + user-supplied parse-only call targets.
    ///
    /// A literal that is a direct positional argument of a call whose
    /// final identifier is in this set is parser input, not a resource.
    /// See [`DEFAULT_ZR005_PURE_CALLEES`].
    pub pure_callees: HashSet<String>,
    /// Merged set of built-in + user-supplied test-client receiver names.
    /// See [`DEFAULT_ZR005_CLIENT_RECEIVERS`].
    pub client_receivers: HashSet<String>,
}

impl Default for Zr005Config {
    fn default() -> Self {
        Self {
            allowed_prefixes: Vec::new(),
            pure_callees: DEFAULT_ZR005_PURE_CALLEES.iter().map(|s| (*s).to_string()).collect(),
            client_receivers: DEFAULT_ZR005_CLIENT_RECEIVERS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        }
    }
}

/// Typed knobs for `ZR006 patch-stack`.
#[derive(Debug, Clone)]
pub struct Zr006Config {
    /// Maximum number of stacked `@patch` decorators allowed per test.
    /// The rule fires when `patch_count > max_patches`.
    pub max_patches: usize,
}

impl Default for Zr006Config {
    fn default() -> Self {
        Self { max_patches: DEFAULT_ZR006_MAX_PATCHES }
    }
}

/// Typed knobs for `ZR008 context-patch-stack`.
#[derive(Debug, Clone)]
pub struct Zr008Config {
    /// Maximum number of `patch(...)` context-manager items allowed per
    /// test. The rule fires when `patch_count > max_patches`.
    pub max_patches: usize,
}

impl Default for Zr008Config {
    fn default() -> Self {
        Self { max_patches: DEFAULT_ZR008_MAX_PATCHES }
    }
}

/// Typed knobs for `ZR009 costly-grid`.
#[derive(Debug, Clone)]
pub struct Zr009Config {
    /// Fixture names that are expensive to set up (a database server, a
    /// browser). Empty means the rule has nothing to look for and stays
    /// silent even when enabled.
    pub costly_fixtures: HashSet<String>,
    /// Largest parametrize grid allowed over a costly fixture. The grid
    /// check fires when `cases > max_costly_cases`.
    pub max_costly_cases: u64,
}

impl Default for Zr009Config {
    fn default() -> Self {
        Self { costly_fixtures: HashSet::new(), max_costly_cases: DEFAULT_ZR009_MAX_COSTLY_CASES }
    }
}

/// Raw `[tool.zorilla]` section as it appears in TOML.
#[derive(Debug, Default, Deserialize, Clone)]
struct RawConfig {
    #[serde(default)]
    include: Option<Vec<String>>,
    #[serde(default)]
    exclude: Option<Vec<String>>,
    #[serde(default)]
    rules: RawRules,
}

/// `[tool.zorilla.rules]` container — one field per known ZR code.
#[derive(Debug, Default, Deserialize, Clone)]
struct RawRules {
    #[serde(default, rename = "ZR001")]
    zr001: RawRuleCommon,
    #[serde(default, rename = "ZR002")]
    zr002: RawRuleCommon,
    #[serde(default, rename = "ZR003")]
    zr003: RawZr003,
    #[serde(default, rename = "ZR004")]
    zr004: RawZr004,
    #[serde(default, rename = "ZR005")]
    zr005: RawZr005,
    #[serde(default, rename = "ZR006")]
    zr006: RawZr006,
    #[serde(default, rename = "ZR007")]
    zr007: RawRuleCommon,
    #[serde(default, rename = "ZR008")]
    zr008: RawZr008,
    #[serde(default, rename = "ZR009")]
    zr009: RawZr009,
}

#[derive(Debug, Default, Deserialize, Clone)]
struct RawRuleCommon {
    #[serde(default)]
    enabled: Option<bool>,
}

#[derive(Debug, Default, Deserialize, Clone)]
struct RawZr003 {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    extra_helpers: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize, Clone)]
struct RawZr004 {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    max_asserts: Option<usize>,
}

#[derive(Debug, Default, Deserialize, Clone)]
struct RawZr005 {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    allowed_prefixes: Option<Vec<String>>,
    #[serde(default)]
    extra_pure_callees: Option<Vec<String>>,
    #[serde(default)]
    extra_client_receivers: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize, Clone)]
struct RawZr006 {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    max_patches: Option<usize>,
}

#[derive(Debug, Default, Deserialize, Clone)]
struct RawZr008 {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    max_patches: Option<usize>,
}

#[derive(Debug, Default, Deserialize, Clone)]
struct RawZr009 {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    costly_fixtures: Option<Vec<String>>,
    #[serde(default)]
    max_costly_cases: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
struct PyprojectTool {
    #[serde(default)]
    zorilla: Option<RawConfig>,
}

#[derive(Debug, Default, Deserialize)]
struct Pyproject {
    #[serde(default)]
    tool: Option<PyprojectTool>,
}

/// Error surfaced when config loading fails.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// IO error reading a candidate config file.
    #[error("reading {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// TOML parse failure.
    #[error("parsing {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
}

impl Config {
    /// Load configuration by searching upward from `start` for either
    /// `pyproject.toml` (with `[tool.zorilla]`) or `zorilla.toml`. If
    /// nothing is found, returns [`Config::default`].
    ///
    /// A `pyproject.toml` without a `[tool.zorilla]` table is skipped and
    /// the walk continues, so a uv-workspace member's own `pyproject.toml`
    /// does not hide the workspace root's config. The walk stops at the
    /// repository root (the directory holding `.git`): a config above it
    /// belongs to some other project. Outside a checkout it runs to the
    /// filesystem root.
    ///
    /// `start` is made absolute first: a relative `.` has no parent to
    /// walk to.
    pub fn discover(start: &Path) -> Result<Self, ConfigError> {
        let start = absolutize(start)
            .map_err(|source| ConfigError::Io { path: start.to_path_buf(), source })?;
        let mut current = Some(start.as_path());
        while let Some(dir) = current {
            let zorilla_toml = dir.join("zorilla.toml");
            if zorilla_toml.is_file() {
                return Self::load_standalone(&zorilla_toml);
            }

            let pyproject = dir.join("pyproject.toml");
            if pyproject.is_file() {
                if let Some(cfg) = Self::try_load_pyproject(&pyproject)? {
                    return Ok(cfg);
                }
            }

            if dir.join(".git").exists() {
                break;
            }
            current = dir.parent();
        }
        Ok(Self::default())
    }

    /// Load `zorilla.toml` directly.
    pub fn load_standalone(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path)
            .map_err(|source| ConfigError::Io { path: path.to_path_buf(), source })?;
        let raw: RawConfig = toml::from_str(&text)
            .map_err(|source| ConfigError::Parse { path: path.to_path_buf(), source })?;
        Ok(Self::from_raw(raw, path))
    }

    fn try_load_pyproject(path: &Path) -> Result<Option<Self>, ConfigError> {
        let text = std::fs::read_to_string(path)
            .map_err(|source| ConfigError::Io { path: path.to_path_buf(), source })?;
        let parsed: Pyproject = toml::from_str(&text)
            .map_err(|source| ConfigError::Parse { path: path.to_path_buf(), source })?;
        let raw = parsed.tool.and_then(|t| t.zorilla);
        Ok(raw.map(|raw| Self::from_raw(raw, path)))
    }

    fn from_raw(raw: RawConfig, path: &Path) -> Self {
        let defaults = Self::default();
        Self {
            include: raw.include.unwrap_or(defaults.include),
            exclude: raw.exclude.unwrap_or(defaults.exclude),
            rules: raw.rules,
            source: Some(absolutize(path).unwrap_or_else(|_| path.to_path_buf())),
        }
    }

    /// The config file this configuration was read from (absolute), or
    /// `None` when no config file was found and defaults apply.
    #[must_use]
    pub fn source(&self) -> Option<&Path> {
        self.source.as_deref()
    }

    /// The directory holding the config file — the anchor that
    /// `include` / `exclude` globs are also matched against. `None` for
    /// defaults.
    #[must_use]
    pub fn root(&self) -> Option<&Path> {
        self.source().and_then(Path::parent)
    }

    /// Project the raw rule tables into the typed [`RuleConfig`] the
    /// engine + rules consume.
    #[must_use]
    pub fn rule_config(&self) -> RuleConfig {
        let toggles: &[(&'static str, Option<bool>)] = &[
            ("ZR001", self.rules.zr001.enabled),
            ("ZR002", self.rules.zr002.enabled),
            ("ZR003", self.rules.zr003.enabled),
            ("ZR004", self.rules.zr004.enabled),
            ("ZR005", self.rules.zr005.enabled),
            ("ZR006", self.rules.zr006.enabled),
            ("ZR007", self.rules.zr007.enabled),
            ("ZR008", self.rules.zr008.enabled),
            ("ZR009", self.rules.zr009.enabled),
        ];
        let mut disabled = HashSet::new();
        let mut enabled = HashSet::new();
        for &(code, toggle) in toggles {
            match toggle {
                Some(false) => {
                    disabled.insert(code);
                }
                Some(true) => {
                    enabled.insert(code);
                }
                None => {}
            }
        }

        let mut helpers = Zr003Config::default().helpers;
        if let Some(extra) = &self.rules.zr003.extra_helpers {
            for h in extra {
                helpers.insert(h.clone());
            }
        }

        let max_asserts = self.rules.zr004.max_asserts.unwrap_or(DEFAULT_ZR004_MAX_ASSERTS);

        // Drop empty entries: `""` would be a `starts_with("")` wildcard
        // that silences every literal — almost certainly a config typo.
        let allowed_prefixes: Vec<String> = self
            .rules
            .zr005
            .allowed_prefixes
            .clone()
            .unwrap_or_default()
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect();

        // Empty entries are inert here (no call target has an empty final
        // identifier), so unlike `allowed_prefixes` nothing is stripped.
        let mut pure_callees = Zr005Config::default().pure_callees;
        if let Some(extra) = &self.rules.zr005.extra_pure_callees {
            pure_callees.extend(extra.iter().cloned());
        }

        let mut client_receivers = Zr005Config::default().client_receivers;
        if let Some(extra) = &self.rules.zr005.extra_client_receivers {
            client_receivers.extend(extra.iter().cloned());
        }

        let max_patches = self.rules.zr006.max_patches.unwrap_or(DEFAULT_ZR006_MAX_PATCHES);

        let zr008_max_patches = self.rules.zr008.max_patches.unwrap_or(DEFAULT_ZR008_MAX_PATCHES);

        RuleConfig {
            disabled,
            enabled,
            zr003: Zr003Config { helpers },
            zr004: Zr004Config { max_asserts },
            zr005: Zr005Config { allowed_prefixes, pure_callees, client_receivers },
            zr006: Zr006Config { max_patches },
            zr008: Zr008Config { max_patches: zr008_max_patches },
            zr009: Zr009Config {
                costly_fixtures: self
                    .rules
                    .zr009
                    .costly_fixtures
                    .iter()
                    .flatten()
                    .filter(|n| !n.is_empty())
                    .cloned()
                    .collect(),
                max_costly_cases: self
                    .rules
                    .zr009
                    .max_costly_cases
                    .unwrap_or(DEFAULT_ZR009_MAX_COSTLY_CASES),
            },
        }
    }
}

/// The set of keys the [`Config`] deserializer actually accepts.
///
/// Derived from serde rather than listed by hand: a struct's `Deserialize` impl
/// hands its field list to the `Deserializer`, so a deserializer that captures
/// that list and stops is asking serde the same question the TOML parser asks.
/// A hand-written list would be a second source of truth, which is exactly what
/// the guide-key test in [`crate::guide`] exists to catch.
#[cfg(test)]
pub(crate) mod keys {
    use std::collections::BTreeSet;
    use std::fmt;

    use serde::de::{self, Deserializer, Visitor};
    use serde::forward_to_deserialize_any;

    use super::{
        RawConfig, RawRuleCommon, RawRules, RawZr003, RawZr004, RawZr005, RawZr006, RawZr008,
        RawZr009,
    };

    /// Carries the captured field list out through serde's error channel, which
    /// is the only way out of a `Deserializer` that refuses to produce a value.
    #[derive(Debug)]
    pub struct Captured(Vec<&'static str>);

    impl fmt::Display for Captured {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "captured fields: {:?}", self.0)
        }
    }

    impl std::error::Error for Captured {}

    impl de::Error for Captured {
        fn custom<T: fmt::Display>(_msg: T) -> Self {
            Self(Vec::new())
        }
    }

    /// A `Deserializer` that answers "what fields does this struct have?" and
    /// nothing else.
    struct FieldCapture;

    impl<'de> Deserializer<'de> for FieldCapture {
        type Error = Captured;

        fn deserialize_struct<V: Visitor<'de>>(
            self,
            _name: &'static str,
            fields: &'static [&'static str],
            _visitor: V,
        ) -> Result<V::Value, Captured> {
            Err(Captured(fields.to_vec()))
        }

        fn deserialize_any<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value, Captured> {
            Err(Captured(Vec::new()))
        }

        forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map enum identifier ignored_any
        }
    }

    /// The field names `T`'s derived `Deserialize` will accept, after serde
    /// renames — so `RawRules` reports `ZR001`, not `zr001`.
    fn field_names<T: serde::de::DeserializeOwned>() -> Vec<&'static str> {
        match T::deserialize(FieldCapture) {
            Err(Captured(fields)) => fields,
            Ok(_) => Vec::new(),
        }
    }

    /// Keys accepted directly under `[tool.zorilla]` / at the root of
    /// `zorilla.toml` — `include`, `exclude` and the `rules` table itself.
    pub fn top_level_keys() -> Vec<&'static str> {
        field_names::<RawConfig>()
    }

    /// Every rule code the `[rules]` table deserializes, e.g. `ZR001`.
    pub fn rule_codes() -> Vec<&'static str> {
        field_names::<RawRules>()
    }

    /// The keys accepted under `[rules.<code>]`, or `None` for an unknown code.
    ///
    /// The match is hand-written because each code deserializes into its own
    /// struct; `every_rule_code_has_a_key_list` holds it to `rule_codes()` so a
    /// new code cannot be added without landing here too.
    pub fn keys_for_code(code: &str) -> Option<Vec<&'static str>> {
        Some(match code {
            "ZR001" | "ZR002" | "ZR007" => field_names::<RawRuleCommon>(),
            "ZR003" => field_names::<RawZr003>(),
            "ZR004" => field_names::<RawZr004>(),
            "ZR005" => field_names::<RawZr005>(),
            "ZR006" => field_names::<RawZr006>(),
            "ZR008" => field_names::<RawZr008>(),
            "ZR009" => field_names::<RawZr009>(),
            _ => return None,
        })
    }

    /// Every per-rule key, qualified as `CODE.key`.
    ///
    /// Qualified only, never bare: `max_asserts` is accepted under `ZR004` and
    /// silently discarded anywhere else, so a set that also held the bare name
    /// would wave through `[tool.zorilla] max_asserts = 6` — exactly the drift
    /// the guide tests exist to catch. Top-level keys are checked against
    /// [`top_level_keys`] instead.
    pub fn qualified_rule_keys() -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for code in rule_codes() {
            let fields =
                keys_for_code(code).unwrap_or_else(|| panic!("no key list for rule code `{code}`"));
            for field in fields {
                out.insert(format!("{code}.{field}"));
            }
        }
        out
    }

    #[test]
    fn capture_reports_the_fields_toml_accepts() {
        let top = top_level_keys();
        assert!(top.contains(&"include"), "top-level keys should include `include`: {top:?}");
        assert!(top.contains(&"exclude"), "top-level keys should include `exclude`: {top:?}");
        assert!(top.contains(&"rules"), "top-level keys should include `rules`: {top:?}");
    }

    #[test]
    fn rule_codes_come_back_renamed_to_uppercase() {
        let codes = rule_codes();
        assert!(codes.contains(&"ZR001"), "serde renames should surface: {codes:?}");
        assert!(codes.contains(&"ZR008"), "serde renames should surface: {codes:?}");
        assert!(
            !codes.iter().any(|c| c.starts_with("zr")),
            "the captured names are the TOML-facing ones, not the Rust fields: {codes:?}",
        );
    }

    #[test]
    fn every_rule_code_has_a_key_list() {
        for code in rule_codes() {
            let keys = keys_for_code(code)
                .unwrap_or_else(|| panic!("`keys_for_code` has no arm for `{code}`"));
            assert!(
                keys.contains(&"enabled"),
                "every rule table accepts `enabled`; `{code}` reported {keys:?}",
            );
        }
        assert_eq!(keys_for_code("ZR999"), None, "an unknown code has no key list");
    }

    #[test]
    fn qualified_rule_keys_are_scoped_to_the_rule_that_defines_them() {
        let keys = qualified_rule_keys();
        assert!(keys.contains("ZR004.max_asserts"), "qualified knob should be accepted");
        assert!(keys.contains("ZR003.extra_helpers"), "qualified knob should be accepted");
        assert!(
            !keys.contains("ZR003.max_asserts"),
            "a knob must not be accepted under a rule that does not define it",
        );
        assert!(
            !keys.contains("max_asserts"),
            "the bare form would wave through a knob written at the top level",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn defaults_populate_include_and_exclude() {
        let cfg = Config::default();
        assert!(cfg.include.iter().any(|g| g == "tests/**/*.py"));
        assert!(cfg.exclude.iter().any(|g| g == "**/fixtures/**"));
    }

    #[test]
    fn discover_with_no_config_returns_defaults() {
        let tmp = TempDir::new().unwrap();
        let cfg = Config::discover(tmp.path()).unwrap();
        assert_eq!(cfg.include, Config::default().include);
    }

    #[test]
    fn discover_reads_pyproject_tool_zorilla() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("pyproject.toml"),
            "[tool.zorilla]\ninclude = [\"tests/unit/**/*.py\"]\n",
        )
        .unwrap();
        let cfg = Config::discover(tmp.path()).unwrap();
        assert_eq!(cfg.include, vec!["tests/unit/**/*.py".to_string()]);
        // exclude falls back to default when omitted.
        assert_eq!(cfg.exclude, Config::default().exclude);
    }

    #[test]
    fn discover_prefers_zorilla_toml_over_pyproject() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("pyproject.toml"),
            "[tool.zorilla]\ninclude = [\"from-pyproject/**/*.py\"]\n",
        )
        .unwrap();
        std::fs::write(tmp.path().join("zorilla.toml"), "include = [\"from-zorilla/**/*.py\"]\n")
            .unwrap();
        let cfg = Config::discover(tmp.path()).unwrap();
        assert_eq!(cfg.include, vec!["from-zorilla/**/*.py".to_string()]);
    }

    #[test]
    fn pyproject_without_tool_zorilla_falls_back_to_defaults() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("pyproject.toml"), "[project]\nname = \"unrelated\"\n")
            .unwrap();
        let cfg = Config::discover(tmp.path()).unwrap();
        assert_eq!(cfg.include, Config::default().include);
    }

    #[test]
    fn discover_skips_tableless_pyproject_and_keeps_walking() {
        // uv workspace: the member's pyproject.toml has no [tool.zorilla],
        // the root's does. Discovery from the member must find the root's.
        let tmp = TempDir::new().unwrap();
        let root_pyproject = tmp.path().join("pyproject.toml");
        std::fs::write(
            &root_pyproject,
            "[tool.zorilla]
include = [\"root/**/*.py\"]\n",
        )
        .unwrap();
        let member = tmp.path().join("packages").join("web");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(member.join("pyproject.toml"), "[project]\nname = \"web\"\n").unwrap();

        let cfg = Config::discover(&member).unwrap();
        assert_eq!(cfg.include, vec!["root/**/*.py".to_string()]);
        assert_eq!(cfg.source(), Some(root_pyproject.as_path()));
        assert_eq!(cfg.root(), Some(tmp.path()));
    }

    #[test]
    fn discover_stops_at_repository_root() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("zorilla.toml"), "include = [\"outer/**/*.py\"]\n").unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let sub = repo.join("tests");
        std::fs::create_dir_all(&sub).unwrap();

        let cfg = Config::discover(&sub).unwrap();
        assert_eq!(cfg.include, Config::default().include);
        assert_eq!(cfg.source(), None);
    }

    #[test]
    fn discover_reads_config_in_the_repository_root_itself() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
        let toml = tmp.path().join("zorilla.toml");
        std::fs::write(&toml, "include = [\"here/**/*.py\"]\n").unwrap();
        let sub = tmp.path().join("tests");
        std::fs::create_dir_all(&sub).unwrap();

        let cfg = Config::discover(&sub).unwrap();
        assert_eq!(cfg.include, vec!["here/**/*.py".to_string()]);
        assert_eq!(cfg.source(), Some(toml.as_path()));
    }

    #[test]
    fn rule_config_defaults_are_sane() {
        let rc = Config::default().rule_config();
        assert!(rc.disabled.is_empty());
        assert!(rc.zr003.helpers.contains("assertEqual"));
        assert!(rc.zr003.helpers.contains("fail"));
        assert_eq!(rc.zr004.max_asserts, DEFAULT_ZR004_MAX_ASSERTS);
    }

    #[test]
    fn rule_config_disables_listed_rules() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("zorilla.toml"),
            "[rules.ZR003]\nenabled = false\n\
             [rules.ZR001]\nenabled = false\n\
             [rules.ZR008]\nenabled = false\n",
        )
        .unwrap();
        let cfg = Config::discover(tmp.path()).unwrap();
        let rc = cfg.rule_config();
        assert!(rc.disabled.contains("ZR001"));
        assert!(rc.disabled.contains("ZR003"));
        assert!(rc.disabled.contains("ZR008"));
        assert!(!rc.disabled.contains("ZR002"));
    }

    #[test]
    fn rule_config_records_explicitly_enabled_rules() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("zorilla.toml"),
            "[rules.ZR002]\nenabled = true\n[rules.ZR003]\nenabled = false\n",
        )
        .unwrap();
        let rc = Config::discover(tmp.path()).unwrap().rule_config();
        assert!(rc.enabled.contains("ZR002"));
        assert!(!rc.enabled.contains("ZR003"));
        assert!(rc.disabled.contains("ZR003"));
        assert!(!rc.enabled.contains("ZR001"), "no table means no explicit toggle");
    }

    /// A rule that is off unless the config turns it on.
    struct OffByDefault;

    impl crate::rules::Rule for OffByDefault {
        fn code(&self) -> &'static str {
            "ZRTEST"
        }
        fn name(&self) -> &'static str {
            "off-by-default"
        }
        fn default_enabled(&self) -> bool {
            false
        }
        fn doc(&self) -> &'static str {
            "# ZRTEST"
        }
        fn check(&self, _: &crate::rules::Context<'_>, _: &mut Vec<crate::Finding>) {}
    }

    #[test]
    fn is_enabled_turns_on_an_off_by_default_rule_only_when_asked() {
        let mut rc = RuleConfig::default();
        assert!(!rc.is_enabled(&OffByDefault), "off by default stays off without config");
        rc.enabled.insert("ZRTEST");
        assert!(rc.is_enabled(&OffByDefault), "`enabled = true` switches it on");
        rc.disabled.insert("ZRTEST");
        assert!(!rc.is_enabled(&OffByDefault), "an explicit disable wins");
    }

    #[test]
    fn is_enabled_keeps_default_on_rules_on_and_honours_disable() {
        let rule = crate::rules::registry::find("ZR001").unwrap();
        let mut rc = RuleConfig::default();
        assert!(rc.is_enabled(rule));
        rc.disabled.insert("ZR001");
        assert!(!rc.is_enabled(rule));
    }

    #[test]
    fn rule_config_reads_zr009_knobs_and_enable() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("pyproject.toml"),
            "[tool.zorilla.rules.ZR009]\nenabled = true\n\
             costly_fixtures = [\"postgres_server\", \"browser\", \"\"]\n\
             max_costly_cases = 4\n",
        )
        .unwrap();
        let rc = Config::discover(tmp.path()).unwrap().rule_config();
        assert!(rc.enabled.contains("ZR009"));
        let mut names: Vec<_> = rc.zr009.costly_fixtures.iter().cloned().collect();
        names.sort();
        assert_eq!(names, vec!["browser".to_string(), "postgres_server".to_string()]);
        assert_eq!(rc.zr009.max_costly_cases, 4);
    }

    #[test]
    fn rule_config_zr009_defaults() {
        let rc = Config::default().rule_config();
        assert!(!rc.enabled.contains("ZR009"));
        assert!(rc.zr009.costly_fixtures.is_empty());
        assert_eq!(rc.zr009.max_costly_cases, DEFAULT_ZR009_MAX_COSTLY_CASES);
    }

    #[test]
    fn rule_config_merges_extra_helpers_into_zr003() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("zorilla.toml"),
            "[rules.ZR003]\nextra_helpers = [\"expect\", \"verify\"]\n",
        )
        .unwrap();
        let cfg = Config::discover(tmp.path()).unwrap();
        let rc = cfg.rule_config();
        assert!(rc.zr003.helpers.contains("expect"));
        assert!(rc.zr003.helpers.contains("verify"));
        // Built-ins still there.
        assert!(rc.zr003.helpers.contains("assertEqual"));
    }

    #[test]
    fn rule_config_reads_zr004_max_asserts() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("zorilla.toml"), "[rules.ZR004]\nmax_asserts = 2\n")
            .unwrap();
        let cfg = Config::discover(tmp.path()).unwrap();
        assert_eq!(cfg.rule_config().zr004.max_asserts, 2);
    }

    #[test]
    fn rule_config_toml_keys_are_case_sensitive_uppercase() {
        // Contract: PLAN.md §Configuration specifies uppercase TOML keys
        // (`[rules.ZR003]`). The serde `rename = "ZR003"` attribute makes
        // matching case-sensitive, so `[rules.zr003]` is silently
        // ignored. This test documents that behavior — change it
        // deliberately if we ever start accepting both cases.
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("zorilla.toml"), "[rules.zr003]\nenabled = false\n")
            .unwrap();
        let cfg = Config::discover(tmp.path()).unwrap();
        let rc = cfg.rule_config();
        assert!(
            !rc.disabled.contains("ZR003"),
            "lowercase key `zr003` must not disable ZR003; only `ZR003` does"
        );

        // Sanity: the uppercase form works.
        std::fs::write(tmp.path().join("zorilla.toml"), "[rules.ZR003]\nenabled = false\n")
            .unwrap();
        let cfg = Config::discover(tmp.path()).unwrap();
        assert!(cfg.rule_config().disabled.contains("ZR003"));
    }

    #[test]
    fn rule_config_reads_zr005_allowed_prefixes() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("zorilla.toml"),
            "[rules.ZR005]\nallowed_prefixes = [\"http://localhost\", \"/tmp/\"]\n",
        )
        .unwrap();
        let cfg = Config::discover(tmp.path()).unwrap();
        let rc = cfg.rule_config();
        assert_eq!(
            rc.zr005.allowed_prefixes,
            vec!["http://localhost".to_string(), "/tmp/".to_string()]
        );
    }

    #[test]
    fn rule_config_defaults_zr005_allowed_prefixes_empty() {
        let rc = Config::default().rule_config();
        assert!(rc.zr005.allowed_prefixes.is_empty());
    }

    #[test]
    fn rule_config_strips_empty_zr005_allowed_prefixes() {
        // An empty-string entry would make `starts_with("")` true for
        // every literal, silently disabling ZR005. Drop it at load time.
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("zorilla.toml"),
            "[rules.ZR005]\nallowed_prefixes = [\"\", \"/tmp/\", \"\"]\n",
        )
        .unwrap();
        let cfg = Config::discover(tmp.path()).unwrap();
        assert_eq!(cfg.rule_config().zr005.allowed_prefixes, vec!["/tmp/".to_string()]);
    }

    #[test]
    fn rule_config_reads_zr006_max_patches() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("zorilla.toml"), "[rules.ZR006]\nmax_patches = 5\n")
            .unwrap();
        let cfg = Config::discover(tmp.path()).unwrap();
        assert_eq!(cfg.rule_config().zr006.max_patches, 5);
    }

    #[test]
    fn rule_config_defaults_zr006_max_patches() {
        let rc = Config::default().rule_config();
        assert_eq!(rc.zr006.max_patches, DEFAULT_ZR006_MAX_PATCHES);
    }

    #[test]
    fn rule_config_reads_zr008_max_patches() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("zorilla.toml"), "[rules.ZR008]\nmax_patches = 5\n")
            .unwrap();
        let cfg = Config::discover(tmp.path()).unwrap();
        assert_eq!(cfg.rule_config().zr008.max_patches, 5);
    }

    #[test]
    fn rule_config_defaults_zr008_max_patches() {
        let rc = Config::default().rule_config();
        assert_eq!(rc.zr008.max_patches, DEFAULT_ZR008_MAX_PATCHES);
    }

    #[test]
    fn rule_config_zr008_is_enabled_by_default() {
        // No config file => no `enabled = false` for ZR008 => not in
        // `disabled`. Mirrors how the engine treats every default-on rule.
        let rc = Config::default().rule_config();
        assert!(!rc.disabled.contains("ZR008"));
    }

    #[test]
    fn rule_config_reads_pyproject_rules_table() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("pyproject.toml"),
            "[tool.zorilla.rules.ZR004]\nmax_asserts = 7\n",
        )
        .unwrap();
        let cfg = Config::discover(tmp.path()).unwrap();
        assert_eq!(cfg.rule_config().zr004.max_asserts, 7);
    }

    #[test]
    fn rule_config_defaults_zr005_pure_callees_to_parse_only_names() {
        let rc = Config::default().rule_config();
        for name in ["urlparse", "urlsplit", "PurePath", "PurePosixPath", "PureWindowsPath"] {
            assert!(rc.zr005.pure_callees.contains(name), "built-in pure callee {name} missing");
        }
        assert!(
            !rc.zr005.pure_callees.contains("Path"),
            "`Path` opens files after construction and must stay opt-in"
        );
    }

    #[test]
    fn rule_config_merges_extra_client_receivers_into_zr005() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("zorilla.toml"),
            "[rules.ZR005]\nextra_client_receivers = [\"viewer\", \"anon\"]\n",
        )
        .unwrap();
        let rc = Config::discover(tmp.path()).unwrap().rule_config();
        assert!(rc.zr005.client_receivers.contains("viewer"));
        assert!(rc.zr005.client_receivers.contains("anon"));
        // Built-ins survive the merge.
        assert!(rc.zr005.client_receivers.contains("client"));
    }

    #[test]
    fn rule_config_defaults_zr005_client_receivers_to_builtins() {
        let rc = Config::default().rule_config();
        for name in DEFAULT_ZR005_CLIENT_RECEIVERS {
            assert!(rc.zr005.client_receivers.contains(*name), "built-in receiver {name} missing");
        }
        assert!(!rc.zr005.client_receivers.contains("viewer"));
    }

    #[test]
    fn rule_config_merges_extra_pure_callees_into_zr005() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("zorilla.toml"),
            "[rules.ZR005]\nextra_pure_callees = [\"Path\", \"parse_locator\"]\n",
        )
        .unwrap();
        let cfg = Config::discover(tmp.path()).unwrap();
        let rc = cfg.rule_config();
        assert!(rc.zr005.pure_callees.contains("Path"));
        assert!(rc.zr005.pure_callees.contains("parse_locator"));
        // Built-ins still there.
        assert!(rc.zr005.pure_callees.contains("urlparse"));
    }
}
