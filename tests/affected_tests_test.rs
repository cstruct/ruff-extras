use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use ruff_extras::affected::{AffectedTests, ChangedFile, FileChanges, Workspace};

const PRICING: &str = "packages/shop/src/shop/pricing.py";
const TEST_CART: &str = "packages/shop/tests/test_cart.py";
const ALL_TEST_FILES: [&str; 6] = [
    "packages/billing/tests/test_customer.py",
    "packages/billing/tests/test_invoice.py",
    "packages/shop/tests/test_cart.py",
    "packages/shop/tests/test_pricing.py",
    "packages/shop/tests/unit/test_db.py",
    "tests/test_smoke.py",
];

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join(name)
        .canonicalize()
        .unwrap()
}

fn affected_tests_in(fixture: &str, changed: Vec<(&str, Option<FileChanges>)>) -> AffectedTests {
    let root = fixture_path(fixture);
    let workspace = Workspace::discover_project(&root).unwrap();
    let changed: Vec<_> = changed
        .into_iter()
        .map(|(path, changes)| ChangedFile {
            path: root.join(path),
            changes,
        })
        .collect();
    workspace.affected_tests(&changed)
}

/// The tests affected by adding or modifying `line` of `path` in the workspace fixture.
fn affected_by_line(path: &str, line: u32) -> AffectedTests {
    affected_tests_in(
        "pytest_workspace",
        vec![(
            path,
            Some(FileChanges {
                added_lines: vec![line],
                removals: Vec::new(),
            }),
        )],
    )
}

fn node_ids(result: &AffectedTests) -> Vec<String> {
    let root = fixture_path("pytest_workspace");
    result
        .selectors
        .iter()
        .map(|selector| selector.node_id(&root))
        .collect()
}

#[test]
fn selects_tests_reaching_a_changed_symbol() {
    // The body of `tax`, which `billing.invoice:invoice_total` calls.
    let result = affected_by_line(PRICING, 5);
    assert_eq!(result.changed_symbols, ["shop.pricing:tax"]);
    assert_eq!(
        node_ids(&result),
        [
            "packages/billing/tests/test_invoice.py::InvoiceTests::test_total",
            // Inherits `test_total`.
            "packages/billing/tests/test_invoice.py::TestInherited",
            "packages/shop/tests/test_pricing.py::test_tax",
            // All tests of the file are affected.
            "tests/test_smoke.py",
        ]
    );
    let names: Vec<_> = result.tests.iter().map(|test| test.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "InvoiceTests::test_total",
            "TestInherited",
            "test_tax",
            "test_checkout"
        ]
    );
    assert!(result.tests.iter().all(|test| !test.changed));
}

#[test]
fn follows_imports_inside_functions_and_classes() {
    // The body of `apply_discount`, which `Cart.total` calls and `test_discount` imports
    // inside the test.
    let result = affected_by_line(PRICING, 9);
    assert_eq!(
        node_ids(&result),
        [
            // Not `test_empty`, which creates a `Cart` and never calls `total`.
            "packages/shop/tests/test_cart.py::test_total",
            // Both tests of the class.
            "packages/shop/tests/test_cart.py::TestDiscount",
            "packages/shop/tests/test_pricing.py::test_discount",
            "tests/test_smoke.py",
        ]
    );
}

#[test]
fn resolves_fixtures_through_conftest_files() {
    // `connect` is only used by the `db` fixture, which the `cart` fixture requests and the
    // `db` fixture of `tests/unit/conftest.py` overrides by requesting it.
    let result = affected_by_line("packages/shop/src/shop/db.py", 2);
    assert_eq!(
        node_ids(&result),
        [
            "packages/shop/tests/test_cart.py::test_total",
            "packages/shop/tests/test_cart.py::TestDiscount::test_half",
            "packages/shop/tests/unit/test_db.py::test_unit_db",
        ]
    );
}

#[test]
fn reports_how_a_test_reaches_the_change() {
    // `DEFAULTS` is read by `load_settings`, which the `settings` fixture of the conftest.py
    // at the workspace root calls.
    let result = affected_by_line("packages/shop/src/shop/config.py", 1);
    assert_eq!(
        node_ids(&result),
        [
            "packages/shop/tests/test_cart.py::test_currency",
            "tests/test_smoke.py"
        ]
    );
    assert_eq!(
        result.tests[0].trace,
        [
            "conftest:settings",
            "conftest:load_settings",
            "shop.config:load_settings",
            "shop.config:DEFAULTS",
        ]
    );
}

#[test]
fn autouse_fixtures_affect_all_tests_below_them() {
    let result = affected_by_line("packages/shop/tests/unit/conftest.py", 11);
    assert_eq!(result.changed_symbols, ["tests.unit.conftest:isolate"]);
    assert_eq!(node_ids(&result), ["packages/shop/tests/unit/test_db.py"]);
}

#[test]
fn plugins_affect_all_tests_below_them() {
    // `shop.testing` is loaded through `pytest_plugins` in the conftest.py at the workspace
    // root. Which tests use the fixtures and hooks of a plugin cannot be told apart.
    let result = affected_by_line("packages/shop/src/shop/testing.py", 6);
    assert_eq!(node_ids(&result), ALL_TEST_FILES);
}

#[test]
fn resolves_fixtures_imported_into_conftest_files() {
    // `customer` is imported by `packages/billing/tests/conftest.py`, and requested by
    // `test_registered` with `usefixtures`.
    let result = affected_by_line("packages/billing/src/billing/testing.py", 6);
    assert_eq!(result.changed_symbols, ["billing.testing:customer"]);
    assert_eq!(
        node_ids(&result),
        ["packages/billing/tests/test_customer.py"]
    );
}

#[test]
fn resolves_modules_next_to_tests() {
    // `tests/` is not a package, so `test_cart.py` imports `tests/helpers.py` as `helpers`.
    let result = affected_by_line("packages/shop/tests/helpers.py", 2);
    assert_eq!(
        node_ids(&result),
        ["packages/shop/tests/test_cart.py::test_total"]
    );
}

#[test]
fn changed_test_methods_are_selected_alone() {
    let result = affected_by_line(TEST_CART, 28);
    assert_eq!(
        result.changed_symbols,
        ["tests.test_cart:TestDiscount::test_none"]
    );
    assert_eq!(
        node_ids(&result),
        ["packages/shop/tests/test_cart.py::TestDiscount::test_none"]
    );
    assert!(result.tests[0].changed);
    assert!(result.tests[0].trace.is_empty());
}

#[test]
fn changed_class_attributes_select_the_class() {
    let result = affected_by_line(TEST_CART, 21);
    assert_eq!(
        node_ids(&result),
        ["packages/shop/tests/test_cart.py::TestDiscount"]
    );
    let names: Vec<_> = result.tests.iter().map(|test| test.name.as_str()).collect();
    assert_eq!(
        names,
        ["TestDiscount::test_half", "TestDiscount::test_none"]
    );
    assert!(result.tests.iter().all(|test| test.changed));
}

#[test]
fn files_without_line_information_are_selected_entirely() {
    let result = affected_tests_in(
        "pytest_workspace",
        vec![("packages/shop/tests/test_pricing.py", None)],
    );
    assert_eq!(node_ids(&result), ["packages/shop/tests/test_pricing.py"]);
    assert!(result.tests.iter().all(|test| test.changed));
}

#[test]
fn package_metadata_affects_everything_importing_the_package() {
    let result = affected_by_line("packages/shop/pyproject.toml", 3);
    // Every test imports `shop.config` through the conftest.py at the workspace root.
    assert_eq!(node_ids(&result), ALL_TEST_FILES);
}

#[test]
fn tests_of_a_class_are_selected_separately() {
    // `invoice_number` is only used by `InvoiceTests::test_number`.
    let result = affected_by_line("packages/billing/src/billing/invoice.py", 9);
    assert_eq!(
        node_ids(&result),
        [
            "packages/billing/tests/test_invoice.py::InvoiceTests::test_number",
            "packages/billing/tests/test_invoice.py::TestInherited",
        ]
    );
}

#[test]
fn unrelated_changes_select_nothing() {
    let result = affected_tests_in("pytest_workspace", vec![("README.md", None)]);
    assert!(result.tests.is_empty());
    assert!(result.selectors.is_empty());
}

#[test]
fn projects_without_a_workspace_are_a_single_package() {
    let result = affected_tests_in(
        "pytest_project",
        vec![(
            "app.py",
            Some(FileChanges {
                added_lines: vec![2],
                removals: Vec::new(),
            }),
        )],
    );
    assert_eq!(result.changed_symbols, ["app:greet"]);
    let names: Vec<_> = result.tests.iter().map(|test| test.name.as_str()).collect();
    assert_eq!(names, ["test_greet"]);
}

/// A command that runs git, or a program running git, apart from the git around the tests.
///
/// Git passes the repository and index it is working on to its hooks in variables like
/// `GIT_INDEX_FILE`. Tests run from a hook, as by committing with a hook running them, would
/// otherwise have the git of their own repositories use those.
fn isolated(program: &str) -> Command {
    let mut command = Command::new(program);
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            command.env_remove(name);
        }
    }
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    command
}

fn run(directory: &Path, arguments: &[&str], stdin: &str) -> Output {
    let mut child = isolated(env!("CARGO_BIN_EXE_ruff-extras"))
        .arg("affected-tests")
        .args(arguments)
        .current_dir(directory)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn stdout_lines(output: Output) -> Vec<String> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn cli_reads_diff_from_stdin() {
    let diff = "\
diff --git a/tests/pytest_workspace/packages/shop/src/shop/pricing.py b/tests/pytest_workspace/packages/shop/src/shop/pricing.py
--- a/tests/pytest_workspace/packages/shop/src/shop/pricing.py
+++ b/tests/pytest_workspace/packages/shop/src/shop/pricing.py
@@ -5 +5 @@ def tax(amount, rate=\"standard\"):
-    return amount * RATES[rate] * 2
+    return amount * RATES[rate]
";
    // Run from a member: paths are printed relative to the working directory.
    let directory = fixture_path("pytest_workspace").join("packages/shop");
    let output = run(
        &directory,
        &["--diff", "-", "--output-format", "json"],
        diff,
    );
    assert!(output.status.success());
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        json["changed_symbols"],
        serde_json::json!(["shop.pricing:tax"])
    );
    let node_ids: Vec<_> = json["node_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap())
        .collect();
    assert_eq!(node_ids.len(), 4);
    assert!(node_ids.contains(&"tests/test_pricing.py::test_tax"));
    let test = json["tests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|test| test["name"] == "test_tax")
        .unwrap();
    assert_eq!(test["id"], "tests/test_pricing.py::test_tax");
    assert_eq!(test["changed"], false);
    assert_eq!(
        test["trace"],
        serde_json::json!(["tests.test_pricing:tax", "shop.pricing:tax"])
    );
}

/// A copy of the workspace fixture in a git repository of its own.
struct Repository {
    path: PathBuf,
}

impl Repository {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("ruff-extras-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        copy_directory(&fixture_path("pytest_workspace"), &path);
        let repository = Self { path };
        repository.git(&["init", "--quiet"]);
        repository.commit("Initial commit");
        repository
    }

    fn git(&self, arguments: &[&str]) {
        let output = isolated("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(arguments)
            .current_dir(&self.path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn commit(&self, message: &str) {
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "--message", message]);
    }

    fn write(&self, path: &str, contents: &str) {
        fs::write(self.path.join(path), contents).unwrap();
    }

    /// Replace `from` with `to` in a file, which must contain it.
    fn replace(&self, path: &str, from: &str, to: &str) {
        let contents = fs::read_to_string(self.path.join(path)).unwrap();
        assert!(contents.contains(from));
        self.write(path, &contents.replace(from, to));
    }

    fn affected_tests(&self, arguments: &[&str]) -> Vec<String> {
        stdout_lines(run(&self.path, arguments, ""))
    }
}

impl Drop for Repository {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn copy_directory(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_directory(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
fn cli_selects_tests_affected_by_the_working_tree() {
    let repository = Repository::new("working-tree");
    assert!(repository.affected_tests(&[]).is_empty());

    // An uncommitted change, an untracked test file, and an untracked module it uses.
    repository.replace(
        "packages/shop/tests/helpers.py",
        "[10] * count",
        "[10.0] * count",
    );
    repository.write(
        "packages/shop/tests/test_new.py",
        "from shop.extra import extra\n\n\ndef test_extra():\n    assert extra()\n",
    );
    repository.write(
        "packages/shop/src/shop/extra.py",
        "def extra():\n    return True\n",
    );
    let expected = [
        "packages/shop/tests/test_cart.py::test_total",
        "packages/shop/tests/test_new.py",
    ];
    assert_eq!(repository.affected_tests(&[]), expected);
    assert_eq!(repository.affected_tests(&["HEAD"]), expected);
    assert_eq!(repository.affected_tests(&["--base", "HEAD"]), expected);

    // Staged changes are part of the working tree too.
    repository.git(&["add", "--all"]);
    assert_eq!(repository.affected_tests(&[]), expected);

    repository.commit("Change helpers");
    assert!(repository.affected_tests(&[]).is_empty());
}

#[test]
fn cli_selects_tests_affected_by_a_range() {
    let repository = Repository::new("range");
    repository.replace(
        "packages/shop/src/shop/db.py",
        "{\"url\": url}",
        "{\"url\": url, \"pool\": 1}",
    );
    repository.commit("Change db");
    repository.replace(
        "packages/shop/src/shop/pricing.py",
        "return amount * RATES[rate]",
        "return amount * RATES[rate] * 1",
    );
    repository.commit("Change tax");

    let tax = [
        "packages/billing/tests/test_invoice.py::InvoiceTests::test_total",
        "packages/billing/tests/test_invoice.py::TestInherited",
        "packages/shop/tests/test_pricing.py::test_tax",
        "tests/test_smoke.py",
    ];
    let db = [
        "packages/shop/tests/test_cart.py::test_total",
        "packages/shop/tests/test_cart.py::TestDiscount::test_half",
        "packages/shop/tests/unit/test_db.py::test_unit_db",
    ];
    assert_eq!(repository.affected_tests(&["HEAD~1..HEAD"]), tax);
    assert_eq!(repository.affected_tests(&["HEAD~1.."]), tax);
    assert_eq!(repository.affected_tests(&["HEAD~2..HEAD~1"]), db);
    assert_eq!(repository.affected_tests(&["HEAD~2...HEAD~1"]), db);
    let mut both: Vec<_> = tax.iter().chain(&db).map(|id| id.to_string()).collect();
    both.sort();
    let mut selected = repository.affected_tests(&["HEAD~2..HEAD"]);
    selected.sort();
    assert_eq!(selected, both);

    // Uncommitted changes are not part of a range. They move the lines the range refers to
    // though, so the file is treated as changed entirely.
    repository.replace(
        "packages/shop/src/shop/pricing.py",
        "RATES = {",
        "# Rates\nRATES = {",
    );
    let selected = repository.affected_tests(&["HEAD~1..HEAD"]);
    assert!(selected.len() > tax.len());
    assert!(
        selected
            .iter()
            .any(|id| id == "packages/shop/tests/test_cart.py")
    );
}

#[test]
fn cli_selects_renamed_test_files() {
    let repository = Repository::new("rename");
    repository.git(&[
        "mv",
        "packages/shop/tests/unit/test_db.py",
        "packages/shop/tests/test_db.py",
    ]);
    // Moving the file changes which conftest.py files apply to it.
    assert_eq!(
        repository.affected_tests(&[]),
        ["packages/shop/tests/test_db.py"]
    );
}

#[test]
fn cli_reports_git_errors() {
    let repository = Repository::new("errors");
    let output = run(&repository.path, &["no-such-revision"], "");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no-such-revision"));
    let output = run(&repository.path, &["--base=--output=/dev/null"], "");
    assert!(!output.status.success());
}
