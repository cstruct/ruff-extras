//! A change to `uv.lock` affects the code importing the packages that changed, and the
//! packages depending on them.

use std::path::PathBuf;

use ruff_extras::affected::{AffectedTests, ChangedFile, FileChanges, Workspace};

fn root(fixture: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join(fixture)
        .canonicalize()
        .unwrap()
}

/// The line of the lock of `fixture` holding the version of `package`.
fn version_line(fixture: &str, package: &str) -> u32 {
    let lock = std::fs::read_to_string(root(fixture).join("uv.lock")).unwrap();
    let name = format!("name = \"{package}\"");
    let line = lock.lines().position(|line| line == name).unwrap();
    u32::try_from(line).unwrap() + 2
}

fn lock_changed(fixture: &str, changes: Option<FileChanges>) -> Vec<ChangedFile> {
    vec![ChangedFile {
        path: root(fixture).join("uv.lock"),
        changes,
    }]
}

fn line_changed(fixture: &str, line: u32) -> Vec<ChangedFile> {
    let changes = FileChanges {
        added_lines: vec![line],
        removals: Vec::new(),
    };
    lock_changed(fixture, Some(changes))
}

fn affected(fixture: &str, changed: &[ChangedFile]) -> (AffectedTests, Vec<String>) {
    let workspace = Workspace::discover(&root(fixture)).unwrap();
    let result = workspace.affected_tests(changed);
    let root = root(fixture);
    let node_ids = result
        .selectors
        .iter()
        .map(|selector| selector.node_id(&root))
        .collect();
    (result, node_ids)
}

/// The tests of `fixture` affected by a new version of `package`.
fn upgraded(fixture: &str, package: &str) -> Vec<String> {
    let line = version_line(fixture, package);
    affected(fixture, &line_changed(fixture, line)).1
}

const SHOP_TESTS: &str = "packages/shop/tests/test_shop.py";
const TOOLS_TESTS: &str = "packages/tools/tests/test_tools.py";

#[test]
fn a_changed_package_affects_the_tests_reaching_an_import_of_it() {
    // `PyYAML` is imported as `yaml`, which the files of the installed package tell.
    let line = version_line("lock_workspace", "pyyaml");
    let (result, node_ids) = affected("lock_workspace", &line_changed("lock_workspace", line));
    assert_eq!(result.changed_symbols, ["uv.lock:pyyaml"]);
    assert_eq!(node_ids, [format!("{SHOP_TESTS}::test_load")]);
    assert_eq!(
        result.tests[0].trace,
        [
            "tests.test_shop:load",
            "shop.config:load",
            "shop.config:yaml",
            "uv.lock:pyyaml"
        ]
    );
}

#[test]
fn a_changed_package_affects_the_packages_depending_on_it() {
    // `httpx` depends on `httpcore`, which depends on `h11`.
    let line = version_line("lock_workspace", "h11");
    let (result, node_ids) = affected("lock_workspace", &line_changed("lock_workspace", line));
    assert_eq!(node_ids, [format!("{SHOP_TESTS}::test_fetch")]);
    assert_eq!(
        result.tests[0].trace,
        [
            "tests.test_shop:fetch",
            "shop.client:fetch",
            "shop.client:httpx",
            "uv.lock:httpx",
            "uv.lock:httpcore",
            "uv.lock:h11"
        ]
    );
}

#[test]
fn pytest_and_its_plugins_affect_all_tests() {
    // `time-machine` registers a pytest plugin, and pytest depends on `pluggy`.
    for package in ["time-machine", "pytest", "pluggy"] {
        assert_eq!(
            upgraded("lock_workspace", package),
            [SHOP_TESTS, TOOLS_TESTS]
        );
    }
    let line = version_line("lock_workspace", "pluggy");
    let (result, _) = affected("lock_workspace", &line_changed("lock_workspace", line));
    let trace = &result.tests.last().unwrap().trace;
    assert_eq!(
        trace[trace.len() - 3..],
        [
            "<pytest and its plugins>",
            "uv.lock:pytest",
            "uv.lock:pluggy"
        ]
    );
}

#[test]
fn changes_that_are_not_to_one_package_affect_what_imports_any() {
    // The first line of the lock, and a lock without changed lines to go by.
    for changed in [
        line_changed("lock_workspace", 1),
        lock_changed("lock_workspace", None),
    ] {
        let (_, node_ids) = affected("lock_workspace", &changed);
        assert_eq!(node_ids, [SHOP_TESTS, TOOLS_TESTS]);
    }
}

#[test]
fn a_changed_entry_of_a_member_changes_the_member() {
    // What `shop` requires changed, as when its `pyproject.toml` does.
    assert_eq!(upgraded("lock_workspace", "shop"), [SHOP_TESTS]);
}

#[test]
fn a_changed_package_affects_the_workspace_packages_importing_it() {
    let workspace = Workspace::discover(&root("lock_workspace")).unwrap();
    let line = version_line("lock_workspace", "pyyaml");
    let result = workspace.affected_by_imports(&line_changed("lock_workspace", line));
    let names: Vec<_> = result
        .packages
        .iter()
        .map(|package| package.name.as_str())
        .collect();
    assert_eq!(names, ["shop"]);
    assert_eq!(result.changed_symbols, ["uv.lock:pyyaml"]);
}

const APP_TESTS: &str = "packages/app/tests/test_app.py";

#[test]
fn modules_are_guessed_from_names_when_packages_are_not_installed() {
    // `acme-toolkit` is imported as `acme_toolkit`, and `python-acme-dates` as `acme_dates`.
    assert_eq!(
        upgraded("lock_project", "acme-toolkit"),
        [format!("{APP_TESTS}::test_toolkit")]
    );
    assert_eq!(
        upgraded("lock_project", "python-acme-dates"),
        [format!("{APP_TESTS}::test_dates")]
    );
}

#[test]
fn a_package_nothing_seems_to_import_affects_the_members_requiring_it() {
    // `acme-images` is imported as `AcmeIL`, which nothing tells. `app` requires it, and
    // `other` does not.
    assert_eq!(upgraded("lock_project", "acme-images"), [APP_TESTS]);
}
