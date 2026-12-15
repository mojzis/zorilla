//! End-to-end tests for `ZR009 costly-grid`: config, the conftest
//! pre-pass in `lint`, and the shared `costly_grid_4x4x4` example.

use std::path::{Path, PathBuf};

use tempfile::TempDir;
use zorilla_core::{lint, Config, Finding};

fn example_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join("costly_grid_4x4x4")
}

fn zr009(findings: &[Finding]) -> Vec<&Finding> {
    findings.iter().filter(|f| f.code == "ZR009").collect()
}

/// Write `files` (relative path, contents) under a fresh temp dir that
/// is its own repository root, and lint it with the config it holds.
fn lint_tree(files: &[(&str, &str)]) -> Vec<Finding> {
    let tmp = TempDir::new().expect("test setup");
    std::fs::create_dir(tmp.path().join(".git")).expect("test setup");
    for (rel, text) in files {
        let path = tmp.path().join(rel);
        std::fs::create_dir_all(path.parent().expect("test setup")).expect("test setup");
        std::fs::write(path, text).expect("test setup");
    }
    let config = Config::discover(tmp.path()).expect("test setup");
    lint(&[tmp.path()], &config).expect("test setup").findings
}

const ENABLED: &str = "[rules.ZR009]\nenabled = true\ncostly_fixtures = [\"postgres_server\"]\n";

const ROOT_CONFTEST: &str = "\
import pytest

@pytest.fixture(scope=\"session\")
def postgres_server():
    yield 1

@pytest.fixture(scope=\"session\")
def database_url(postgres_server):
    return 1
";

const SESSION_CONFTEST: &str =
    "import pytest\n\n@pytest.fixture\ndef session(database_url):\n    return 1\n";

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
fn shared_example_is_flagged_once_with_64_cases_and_the_chain() {
    let dir = example_dir();
    let config = Config::discover(&dir).unwrap();
    let report = lint(&[&dir], &config).unwrap();
    let found = zr009(&report.findings);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].file.ends_with("db/permissions/test_permissions.py"));
    assert_eq!(found[0].line, 29);
    assert!(
        found[0].message.starts_with(
            "64 cases reach costly fixture postgres_server via seeded_db → session → database_url;"
        ),
        "{}",
        found[0].message
    );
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
    let tmp = TempDir::new().unwrap();
    copy_tree(&example_dir(), tmp.path());
    let file = tmp.path().join("db").join("permissions").join("test_permissions.py");
    let config = Config::discover(tmp.path()).unwrap();
    let report = lint(&[&file], &config).unwrap();
    assert_eq!(report.files_discovered, 1, "only the test file is linted");
    assert_eq!(zr009(&report.findings).len(), 1);
}

#[test]
fn rule_is_silent_unless_enabled() {
    let found = lint_tree(&[
        ("zorilla.toml", "[rules.ZR009]\ncostly_fixtures = [\"postgres_server\"]\n"),
        ("conftest.py", ROOT_CONFTEST),
        ("tests/conftest.py", SESSION_CONFTEST),
        ("tests/test_grid.py", &grid_using("session")),
    ]);
    assert!(zr009(&found).is_empty(), "{found:?}");

    let found = lint_tree(&[
        ("zorilla.toml", ENABLED),
        ("conftest.py", ROOT_CONFTEST),
        ("tests/conftest.py", SESSION_CONFTEST),
        ("tests/test_grid.py", &grid_using("session")),
    ]);
    assert_eq!(zr009(&found).len(), 1, "enabled = true turns it on");
}

#[test]
fn same_grid_without_a_costly_fixture_is_not_flagged() {
    let found = lint_tree(&[
        ("zorilla.toml", ENABLED),
        ("conftest.py", ROOT_CONFTEST),
        ("tests/test_grid.py", &grid_using("tmp_path")),
    ]);
    assert!(zr009(&found).is_empty(), "{found:?}");
}

#[test]
fn costly_fixture_two_conftest_levels_up_is_flagged() {
    let found = lint_tree(&[
        ("zorilla.toml", ENABLED),
        ("conftest.py", ROOT_CONFTEST),
        ("tests/conftest.py", SESSION_CONFTEST),
        ("tests/db/test_grid.py", &grid_using("session")),
    ]);
    let found = zr009(&found);
    assert_eq!(found.len(), 1);
    assert!(found[0]
        .message
        .starts_with("64 cases reach costly fixture postgres_server via session → database_url;"));
}

#[test]
fn nearer_conftest_shadows_a_farther_one() {
    // tests/db/conftest.py redefines `session` without a database, so the
    // test in tests/db/ never reaches postgres; tests/ still does.
    let found = lint_tree(&[
        ("zorilla.toml", ENABLED),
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
fn session_scoped_chain_to_session_scoped_costly_fixture_is_not_flagged() {
    let found = lint_tree(&[
        ("zorilla.toml", ENABLED),
        ("conftest.py", ROOT_CONFTEST),
        ("tests/test_grid.py", &grid_using("database_url")),
    ]);
    assert!(zr009(&found).is_empty(), "{found:?}");
}

#[test]
fn imported_or_computed_argvalues_are_not_flagged() {
    for values in ["CASES", "[c for c in CASES]", "list(range(64))"] {
        let test = format!(
            "import pytest\nfrom tests.cases import CASES\n\n\
             @pytest.mark.parametrize(\"a\", {values})\n\
             def test_grid(database_url, session, a):\n    pass\n"
        );
        let found = lint_tree(&[
            ("zorilla.toml", ENABLED),
            ("conftest.py", ROOT_CONFTEST),
            (
                "tests/conftest.py",
                "import pytest\n\n@pytest.fixture\ndef session(database_url):\n    return 1\n",
            ),
            ("tests/cases.py", "CASES = list(range(64))\n"),
            ("tests/test_grid.py", &test),
        ]);
        assert!(zr009(&found).is_empty(), "{values}: {found:?}");
    }
}

#[test]
fn autouse_and_usefixtures_from_conftest_reach_the_costly_fixture() {
    let auto = lint_tree(&[
        ("zorilla.toml", ENABLED),
        ("conftest.py", ROOT_CONFTEST),
        (
            "tests/conftest.py",
            "import pytest\n\n@pytest.fixture(autouse=True)\n\
             def clean_db(database_url):\n    yield\n",
        ),
        ("tests/test_grid.py", &grid_using("tmp_path")),
    ]);
    let auto = zr009(&auto);
    assert_eq!(auto.len(), 1, "{auto:?}");
    assert!(auto[0].message.contains("via clean_db → database_url;"), "{}", auto[0].message);

    let used = lint_tree(&[
        ("zorilla.toml", ENABLED),
        ("conftest.py", ROOT_CONFTEST),
        (
            "tests/conftest.py",
            "import pytest\n\n@pytest.fixture\ndef clean_db(database_url):\n    yield\n",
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
        ("zorilla.toml", ENABLED),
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
    assert!(found[0].message.contains("only passed into a call expected to raise"));
}
