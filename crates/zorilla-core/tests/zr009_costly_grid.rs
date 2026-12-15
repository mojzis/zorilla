//! End-to-end tests for `ZR009 costly-grid`: config, the conftest
//! pre-pass in `lint`, notes, and the shared `costly_grid_4x4x4` example.

use std::path::{Path, PathBuf};

use tempfile::TempDir;
use zorilla_core::{compute_stats, lint, Config, Finding, Report};

fn example_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join("costly_grid_4x4x4")
}

fn zr009(findings: &[Finding]) -> Vec<&Finding> {
    findings.iter().filter(|f| f.code == "ZR009").collect()
}

/// Write `files` (relative path, contents) under a fresh temp dir that
/// is its own repository root, and lint it with the config it holds.
fn lint_report(files: &[(&str, &str)]) -> Report {
    let tmp = TempDir::new().expect("test setup");
    std::fs::create_dir(tmp.path().join(".git")).expect("test setup");
    for (rel, text) in files {
        let path = tmp.path().join(rel);
        std::fs::create_dir_all(path.parent().expect("test setup")).expect("test setup");
        std::fs::write(path, text).expect("test setup");
    }
    let config = Config::discover(tmp.path()).expect("test setup");
    lint(&[tmp.path()], &config).expect("test setup")
}

fn lint_tree(files: &[(&str, &str)]) -> Vec<Finding> {
    lint_report(files).findings
}

fn enabled(costly: &str) -> String {
    format!("[rules.ZR009]\nenabled = true\ncostly_fixtures = [\"{costly}\"]\n")
}

/// `postgres_server` is set up once per session; `connection` opens a
/// connection per test, which is the per-case cost.
const ROOT_CONFTEST: &str = "\
import pytest

@pytest.fixture(scope=\"session\")
def postgres_server():
    yield 1

@pytest.fixture
def connection(postgres_server):
    yield 1
";

const SESSION_CONFTEST: &str =
    "import pytest\n\n@pytest.fixture\ndef session(connection):\n    return 1\n";

const GRID_64: &str = "\
import pytest

KINDS = [1, 2, 3, 4]

@pytest.mark.parametrize(\"a\", KINDS)
@pytest.mark.parametrize(\"b\", KINDS)
@pytest.mark.parametrize(\"c\", KINDS)
def test_grid(FIXTURE, a, b, c):
    pass
";

fn grid_using(fixture: &str) -> String {
    GRID_64.replace("FIXTURE", fixture)
}

#[test]
fn shared_example_is_flagged_once_with_64_cases() {
    let dir = example_dir();
    let config = Config::discover(&dir).unwrap();
    let report = lint(&[&dir], &config).unwrap();
    let found = zr009(&report.findings);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].file.ends_with("db/permissions/test_permissions.py"));
    assert_eq!(found[0].line, 29);
    assert_eq!(
        found[0].message,
        "64 cases each set up costly fixture seeded_db; test the rule as a plain function and \
         keep one wiring case on the costly fixture, or give seeded_db a wider scope"
    );
    assert!(report.notes.is_empty());
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("test setup");
    for entry in std::fs::read_dir(from).expect("test setup") {
        let path = entry.expect("test setup").path();
        let target = to.join(path.file_name().expect("test setup"));
        if path.is_dir() {
            copy_tree(&path, &target);
        } else {
            std::fs::copy(&path, &target).expect("test setup");
        }
    }
}

#[test]
fn a_test_file_linted_alone_still_sees_conftests_above_it() {
    // Copied out of `tests/fixtures/`, which the default `exclude` skips
    // when a file path is named explicitly — as a pre-commit hook does.
    // Naming `session` (defined two conftests up) makes the chain visible.
    let tmp = TempDir::new().unwrap();
    copy_tree(&example_dir(), tmp.path());
    std::fs::write(
        tmp.path().join("zorilla.toml"),
        "[rules.ZR009]\nenabled = true\ncostly_fixtures = [\"session\"]\n",
    )
    .unwrap();
    let file = tmp.path().join("db").join("permissions").join("test_permissions.py");
    let config = Config::discover(tmp.path()).unwrap();
    let report = lint(&[&file], &config).unwrap();
    assert_eq!(report.files_discovered, 1, "only the test file is linted");
    let found = zr009(&report.findings);
    assert_eq!(found.len(), 1);
    assert!(found[0].message.starts_with("64 cases reach costly fixture session via seeded_db;"));
}

#[test]
fn rule_is_silent_unless_enabled() {
    let found = lint_tree(&[
        ("zorilla.toml", "[rules.ZR009]\ncostly_fixtures = [\"connection\"]\n"),
        ("conftest.py", ROOT_CONFTEST),
        ("tests/conftest.py", SESSION_CONFTEST),
        ("tests/test_grid.py", &grid_using("session")),
    ]);
    assert!(zr009(&found).is_empty(), "{found:?}");

    let found = lint_tree(&[
        ("zorilla.toml", &enabled("connection")),
        ("conftest.py", ROOT_CONFTEST),
        ("tests/conftest.py", SESSION_CONFTEST),
        ("tests/test_grid.py", &grid_using("session")),
    ]);
    assert_eq!(zr009(&found).len(), 1, "enabled = true turns it on");
}

#[test]
fn same_grid_without_a_costly_fixture_is_not_flagged() {
    let found = lint_tree(&[
        ("zorilla.toml", &enabled("connection")),
        ("conftest.py", ROOT_CONFTEST),
        ("tests/test_grid.py", &grid_using("tmp_path")),
    ]);
    assert!(zr009(&found).is_empty(), "{found:?}");
}

#[test]
fn costly_fixture_two_conftest_levels_up_is_flagged() {
    let found = lint_tree(&[
        ("zorilla.toml", &enabled("connection")),
        ("conftest.py", ROOT_CONFTEST),
        ("tests/conftest.py", SESSION_CONFTEST),
        ("tests/db/test_grid.py", &grid_using("session")),
    ]);
    let found = zr009(&found);
    assert_eq!(found.len(), 1);
    assert!(found[0]
        .message
        .starts_with("64 cases reach costly fixture connection via session; test the rule"));
    assert!(found[0].message.ends_with("or give connection a wider scope"));
}

#[test]
fn nearer_conftest_shadows_a_farther_one() {
    // tests/db/conftest.py redefines `session` without a database, so the
    // test in tests/db/ never reaches it; tests/ still does.
    let found = lint_tree(&[
        ("zorilla.toml", &enabled("connection")),
        ("conftest.py", ROOT_CONFTEST),
        ("tests/conftest.py", SESSION_CONFTEST),
        (
            "tests/db/conftest.py",
            "import pytest\n\n@pytest.fixture\ndef session():\n    return 1\n",
        ),
        ("tests/db/test_grid.py", &grid_using("session")),
        ("tests/test_grid.py", &grid_using("session")),
    ]);
    let found = zr009(&found);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].file.ends_with("tests/test_grid.py"));
}

#[test]
fn session_scoped_costly_fixture_behind_function_scoped_wrappers_is_not_flagged() {
    // `session` and `connection` re-run per case, but they are thin: the
    // named costly fixture is set up once per session.
    let found = lint_tree(&[
        ("zorilla.toml", &enabled("postgres_server")),
        ("conftest.py", ROOT_CONFTEST),
        ("tests/conftest.py", SESSION_CONFTEST),
        ("tests/test_grid.py", &grid_using("session")),
    ]);
    assert!(zr009(&found).is_empty(), "{found:?}");
}

#[test]
fn uncountable_grid_is_a_note_that_does_not_fail_check() {
    let test = "import pytest\nfrom tests.cases import CASES\n\n\
                @pytest.mark.parametrize(\"a\", CASES)\n\
                def test_grid(session, a):\n    assert a is not None\n";
    let report = lint_report(&[
        ("zorilla.toml", &enabled("connection")),
        ("conftest.py", ROOT_CONFTEST),
        ("tests/conftest.py", SESSION_CONFTEST),
        ("tests/cases.py", "CASES = list(range(64))\n"),
        ("tests/test_grid.py", test),
    ]);
    assert!(zr009(&report.findings).is_empty(), "{:?}", report.findings);
    assert_eq!(report.exit_code(), 0);
    assert_eq!(report.notes.len(), 1, "{:?}", report.notes);
    assert_eq!(report.notes[0].code, "ZR009");
    assert!(report.notes[0].message.starts_with("unknown grid size:"));
    assert_eq!(compute_stats(&report).notes.get("ZR009"), Some(&1));

    // A note is a result like any other: an inline suppression drops it.
    let suppressed = test.replace(
        "def test_grid(session, a):",
        "def test_grid(session, a):  # zorilla: ignore[ZR009]",
    );
    let report = lint_report(&[
        ("zorilla.toml", &enabled("connection")),
        ("conftest.py", ROOT_CONFTEST),
        ("tests/conftest.py", SESSION_CONFTEST),
        ("tests/test_grid.py", &suppressed),
    ]);
    assert!(report.notes.is_empty(), "{:?}", report.notes);
}

#[test]
fn autouse_and_usefixtures_from_conftest_reach_the_costly_fixture() {
    let auto = lint_tree(&[
        ("zorilla.toml", &enabled("connection")),
        ("conftest.py", ROOT_CONFTEST),
        (
            "tests/conftest.py",
            "import pytest\n\n@pytest.fixture(autouse=True)\n\
             def clean_db(connection):\n    yield\n",
        ),
        ("tests/test_grid.py", &grid_using("tmp_path")),
    ]);
    let auto = zr009(&auto);
    assert_eq!(auto.len(), 1, "{auto:?}");
    assert!(auto[0].message.contains("connection via clean_db;"), "{}", auto[0].message);

    let used = lint_tree(&[
        ("zorilla.toml", &enabled("connection")),
        ("conftest.py", ROOT_CONFTEST),
        (
            "tests/conftest.py",
            "import pytest\n\n@pytest.fixture\ndef clean_db(connection):\n    yield\n",
        ),
        (
            "tests/test_grid.py",
            &grid_using("tmp_path").replace(
                "@pytest.mark.parametrize(\"a\"",
                "@pytest.mark.usefixtures(\"clean_db\")\n@pytest.mark.parametrize(\"a\"",
            ),
        ),
    ]);
    assert_eq!(zr009(&used).len(), 1, "{used:?}");
}

#[test]
fn raises_only_fixture_from_conftest_is_flagged() {
    let found = lint_tree(&[
        ("zorilla.toml", &enabled("connection")),
        ("conftest.py", ROOT_CONFTEST),
        ("tests/conftest.py", SESSION_CONFTEST),
        (
            "tests/test_repo.py",
            "import pytest\n\ndef test_rejects(session):\n\
             \x20   with pytest.raises(ValueError):\n\
             \x20       Repo(session, limit=-1)\n",
        ),
    ]);
    let found = zr009(&found);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!((found[0].line, found[0].column), (3, 18));
    assert!(found[0].message.contains("only passed into a constructor expected to raise"));
}
