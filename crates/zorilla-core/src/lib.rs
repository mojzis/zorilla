//! `zorilla-core` — library crate that powers the `zorilla` CLI.
//!
//! Phase 3 surface: configuration loading, file discovery, tree-sitter
//! parsing, a rule framework with the first real rule
//! (`ZR001 conditional-test-logic`), and a text emitter that renders a
//! grouped [`Report`].

pub mod ast;
pub mod changed_lines;
pub mod config;
pub mod discovery;
pub mod guide;
pub mod overview;
pub mod parse;
pub(crate) mod pytest_fixtures;
pub mod report;
pub mod rules;
pub mod stats;
pub mod suppress;

use std::path::Path;

use rayon::prelude::*;

pub use changed_lines::{ChangedLines, ManifestError};
pub use config::{Config, RuleConfig};
pub use discovery::{discover, DiscoveryError};
pub use guide::report_footer;
pub use overview::{
    compute_overview, format_overview_json, format_overview_text, FileOverview, OverviewReport,
    OverviewSummary,
};
pub use parse::ParseError;
pub use pytest_fixtures::FixtureIndex;
pub use report::{Finding, Report, Severity};
pub use rules::{Context, Rule};
pub use stats::{compute_stats, format_stats_json, format_stats_text, ScanStats};
pub use suppress::Suppressions;

/// Error surfaced to callers of [`lint`].
#[derive(Debug, thiserror::Error)]
pub enum LintError {
    /// File discovery failed (e.g. glob compilation, walker IO).
    #[error(transparent)]
    Discovery(#[from] DiscoveryError),
}

/// Run the linter against `paths` using `config`.
///
/// Pipeline:
/// 1. discover every Python file under `paths`;
/// 2. in parallel (`rayon`), read + parse each file and run every
///    enabled rule in [`rules::registry::all`];
/// 3. merge the per-file findings into a single [`Report`], sorted by
///    `(file, line, column)` so the ordering is stable across runs,
///    platforms, and rayon thread counts.
///
/// Files that fail to read or parse are silently skipped in Phase 2 —
/// PLAN.md Step 5 introduces diagnostics for these cases.
pub fn lint<P: AsRef<Path>>(paths: &[P], config: &Config) -> Result<Report, LintError> {
    lint_with_filter(paths, config, None)
}

/// Run the linter with an optional changed-lines filter applied to the
/// produced findings.
///
/// When `changed` is `Some`, every finding is checked with
/// [`ChangedLines::keeps`]; only those whose file is untracked OR whose
/// line falls inside one of the tracked ranges survive. When `changed`
/// is `None`, this is equivalent to [`lint`].
///
/// The filter runs immediately after the canonical sort so callers
/// observe a deterministic, fully-filtered finding list regardless of
/// the rendering format.
pub fn lint_with_filter<P: AsRef<Path>>(
    paths: &[P],
    config: &Config,
    changed: Option<&ChangedLines>,
) -> Result<Report, LintError> {
    let files = discover(paths, config)?;
    let files_discovered = files.len();

    let rule_config = config.rule_config();
    let registry = rules::registry::all();

    // Project-wide pre-pass: only when an enabled rule needs to follow
    // fixtures across `conftest.py` files.
    let fixture_index = registry
        .iter()
        .any(|r| rule_config.is_enabled(*r) && r.needs_fixture_index(&rule_config))
        .then(|| pytest_fixtures::FixtureIndex::build(&files, config.root()));

    let mut findings: Vec<Finding> = files
        .par_iter()
        .flat_map(|file| lint_one_file(file, registry, &rule_config, fixture_index.as_ref()))
        .collect();
    // `discover` returns files in OS-dependent directory-walk order, so
    // the rayon output — though order-preserving w.r.t. its input — is
    // not canonical. Sort here so every consumer of `Report.findings`
    // (text emitter, future JSON emitter, tests) sees the same order.
    findings.sort_by(|a, b| {
        a.file.cmp(&b.file).then(a.line.cmp(&b.line)).then(a.column.cmp(&b.column))
    });

    if let Some(cl) = changed {
        findings.retain(|f| cl.keeps(&f.file, f.line));
    }

    // Notes ride the same pipeline (suppression, sort, changed-lines
    // filter) and are split off last, so they never gate `check`.
    let (notes, findings): (Vec<Finding>, Vec<Finding>) =
        findings.into_iter().partition(|f| f.severity == Severity::Note);

    // Sort the discovered files by path so the `overview` subcommand's
    // clean-file enumeration is deterministic across platforms.
    let mut discovered_files: Vec<std::path::PathBuf> = files;
    discovered_files.sort();

    Ok(Report { findings, files_discovered, discovered_files, notes })
}

fn lint_one_file(
    file: &Path,
    registry: &[&'static dyn Rule],
    rule_config: &RuleConfig,
    fixtures: Option<&pytest_fixtures::FixtureIndex>,
) -> Vec<Finding> {
    let Ok(source) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    let Ok(tree) = parse::parse(&source) else {
        return Vec::new();
    };
    let suppressions = Suppressions::from_tree(&tree, &source);

    let ctx = Context {
        file,
        source: &source,
        tree: &tree,
        config: rule_config,
        suppressions: &suppressions,
        fixtures,
    };

    let mut out = Vec::new();
    for rule in registry {
        if !rule_config.is_enabled(*rule) {
            continue;
        }
        // File-scope `# zorilla: ignore-file[CODE]` (and the bare
        // `ignore-file` shorthand for all codes) short-circuits a rule's
        // check before any AST traversal.
        if suppressions.suppresses_code(rule.code()) {
            continue;
        }
        rule.check(&ctx, &mut out);
    }
    out.retain(|f| !suppressions.is_suppressed(f.line, f.code));
    out
}

/// Look up a rule name by its code. Used by the text emitter to render
/// `ZR001 conditional-test-logic` style lines without forcing the
/// `Report` type to hold a rule-name slice per finding.
#[must_use]
pub fn rule_name_for(code: &str) -> &'static str {
    rules::registry::find(code).map_or("unknown", Rule::name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn lint_fires_zr001_on_test_functions_with_conditionals() {
        let tmp = TempDir::new().unwrap();
        let tests = tmp.path().join("tests");
        std::fs::create_dir_all(&tests).unwrap();
        // Test function with a conditional — should produce one finding.
        std::fs::write(
            tests.join("test_a.py"),
            "def test_one():\n    if True:\n        assert True\n",
        )
        .unwrap();
        // Test function without conditionals — no finding.
        std::fs::write(tests.join("test_b.py"), "def test_two():\n    assert True\n").unwrap();

        let config = Config::default();
        let report = lint(&[tmp.path()], &config).unwrap();
        assert_eq!(report.files_discovered, 2);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].code, "ZR001");
        assert!(report.findings[0].file.ends_with("test_a.py"));
    }

    #[test]
    fn lint_populates_discovered_files_sorted_by_path() {
        // `Report.discovered_files` must list every file `lint()` walked,
        // sorted lexicographically, so the `overview` subcommand can
        // enumerate clean files in a stable order regardless of
        // OS-dependent directory-walk order.
        let tmp = TempDir::new().unwrap();
        let tests = tmp.path().join("tests");
        std::fs::create_dir_all(&tests).unwrap();
        std::fs::write(tests.join("test_b.py"), "def test_two():\n    assert True\n").unwrap();
        std::fs::write(tests.join("test_a.py"), "def test_one():\n    assert True\n").unwrap();

        let config = Config::default();
        let report = lint(&[tmp.path()], &config).unwrap();
        assert_eq!(report.files_discovered, 2);
        assert_eq!(report.discovered_files.len(), report.files_discovered);
        // Sorted by path — test_a before test_b regardless of walk order.
        let names: Vec<_> = report
            .discovered_files
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["test_a.py".to_string(), "test_b.py".to_string()]);
    }

    #[test]
    fn rule_name_for_known_code_works() {
        assert_eq!(rule_name_for("ZR001"), "conditional-test-logic");
        assert_eq!(rule_name_for("ZR002"), "sleep-in-test");
        assert_eq!(rule_name_for("ZR003"), "no-assertion");
        assert_eq!(rule_name_for("ZR004"), "assertion-roulette");
        assert_eq!(rule_name_for("ZR005"), "mystery-guest");
        assert_eq!(rule_name_for("ZR006"), "patch-stack");
        assert_eq!(rule_name_for("ZR007"), "empty-test");
        assert_eq!(rule_name_for("ZR008"), "context-patch-stack");
        assert_eq!(rule_name_for("ZR009"), "costly-grid");
        assert_eq!(rule_name_for("ZRwhatever"), "unknown");
    }

    #[test]
    fn lint_with_filter_drops_out_of_range_findings() {
        // Two test functions in the same file, each with a conditional —
        // ZR001 fires on the offending statement inside each (lines 2
        // and 5 below). A manifest covering only lines 1-3 must drop the
        // line-5 finding and keep the line-2 one.
        let tmp = TempDir::new().unwrap();
        let tests = tmp.path().join("tests");
        std::fs::create_dir_all(&tests).unwrap();
        let file = tests.join("test_a.py");
        std::fs::write(
            &file,
            "def test_one():\n    if True:\n        assert True\n\
             def test_two():\n    if True:\n        assert True\n",
        )
        .unwrap();

        let config = Config::default();

        // Baseline — no filter, both findings.
        let baseline = lint(&[tmp.path()], &config).unwrap();
        assert_eq!(baseline.findings.len(), 2);
        let baseline_lines: Vec<usize> = baseline.findings.iter().map(|f| f.line).collect();
        assert_eq!(baseline_lines, vec![2, 5]);

        // Filter — manifest covers lines 1-3 of `test_a.py`. The line-2
        // finding survives; the line-5 one is dropped. The manifest
        // entry uses the absolute path so it matches the discovery
        // walker's emitted finding path verbatim.
        let abs_manifest = format!("{}:1-3\n", file.display());
        let cl = ChangedLines::from_reader(std::io::Cursor::new(abs_manifest.as_bytes())).unwrap();
        let filtered = lint_with_filter(&[tmp.path()], &config, Some(&cl)).unwrap();
        assert_eq!(filtered.findings.len(), 1);
        assert_eq!(filtered.findings[0].line, 2);
        // `files_discovered` is the discovery count, not the post-filter
        // count — both runs walked the same file.
        assert_eq!(filtered.files_discovered, baseline.files_discovered);
    }

    #[test]
    fn lint_with_filter_none_matches_lint() {
        // `lint_with_filter(_, _, None)` must be byte-equivalent to
        // `lint(_, _)` so callers can adopt the filter API without
        // changing untouched call sites' behavior.
        let tmp = TempDir::new().unwrap();
        let tests = tmp.path().join("tests");
        std::fs::create_dir_all(&tests).unwrap();
        std::fs::write(
            tests.join("test_a.py"),
            "def test_x():\n    if True:\n        assert True\n",
        )
        .unwrap();

        let config = Config::default();
        let plain = lint(&[tmp.path()], &config).unwrap();
        let with_none = lint_with_filter(&[tmp.path()], &config, None).unwrap();
        assert_eq!(plain.findings.len(), with_none.findings.len());
        for (a, b) in plain.findings.iter().zip(with_none.findings.iter()) {
            assert_eq!(a.code, b.code);
            assert_eq!(a.file, b.file);
            assert_eq!(a.line, b.line);
            assert_eq!(a.column, b.column);
        }
    }

    #[test]
    fn findings_are_sorted_by_file_then_line() {
        // Multiple files, each with conditional-bearing test functions at
        // different lines. After `lint()` we expect findings sorted by
        // file path, then by line, then by column — regardless of how
        // discovery / rayon happened to order them internally.
        let tmp = TempDir::new().unwrap();
        let tests = tmp.path().join("tests");
        std::fs::create_dir_all(&tests).unwrap();
        // Two test functions with conditionals at offending-statement
        // lines 2 and 6. The second test uses a `while` rather than a
        // `for` because Phase 2 introduced an exemption for `for` loops
        // whose body is only bare/helper asserts — keeping that
        // exemption out of this sort-order regression test.
        std::fs::write(
            tests.join("test_b.py"),
            "def test_b1():\n    if True:\n        assert True\n\n\
             def test_b2():\n    while True:\n        assert True\n        break\n",
        )
        .unwrap();
        // One test function with a conditional on line 2.
        std::fs::write(
            tests.join("test_a.py"),
            "def test_a():\n    if True:\n        assert True\n",
        )
        .unwrap();

        let config = Config::default();
        let report = lint(&[tmp.path()], &config).unwrap();
        let keys: Vec<(String, usize)> = report
            .findings
            .iter()
            .map(|f| (f.file.file_name().unwrap().to_string_lossy().into_owned(), f.line))
            .collect();
        assert_eq!(
            keys,
            vec![
                ("test_a.py".to_string(), 2),
                ("test_b.py".to_string(), 2),
                ("test_b.py".to_string(), 6),
            ]
        );
    }
}
