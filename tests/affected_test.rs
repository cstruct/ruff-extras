use std::{
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
};

use ruff_extras::affected::{AffectedPackages, ChangedFile, FileChanges, Removal, Workspace};

fn workspace_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/uv_workspace")
        .canonicalize()
        .unwrap()
}

fn affected(changed: &[&str]) -> AffectedPackages {
    let root = workspace_path();
    let workspace = Workspace::discover(&root.join("apps/api")).unwrap();
    workspace.affected(changed.iter().map(|path| root.join(path)))
}

fn affected_by_imports(changed: Vec<(&str, Option<FileChanges>)>) -> AffectedPackages {
    let root = workspace_path();
    let workspace = Workspace::discover(&root).unwrap();
    let changed: Vec<_> = changed
        .into_iter()
        .map(|(path, changes)| ChangedFile {
            path: root.join(path),
            changes,
        })
        .collect();
    workspace.affected_by_imports(&changed)
}

fn added(lines: &[u32]) -> Option<FileChanges> {
    Some(FileChanges {
        added_lines: lines.to_vec(),
        removals: Vec::new(),
    })
}

fn names(result: &AffectedPackages) -> Vec<&str> {
    result
        .packages
        .iter()
        .map(|package| package.name.as_str())
        .collect()
}

fn run_affected(arguments: &[&str], stdin: &str) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ruff-extras"))
        .arg("affected")
        .args(arguments)
        .current_dir(workspace_path())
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

#[test]
fn discovers_members_respecting_excludes() {
    let workspace = Workspace::discover(&workspace_path()).unwrap();
    let mut names: Vec<_> = workspace
        .members()
        .iter()
        .map(|member| member.name.as_str())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        ["Utils_Lib", "api", "cli", "core", "core-contrib", "worker"]
    );
}

#[test]
fn change_propagates_to_transitive_dependents() {
    let result = affected(&["packages/core/src/core/__init__.py"]);
    assert_eq!(
        names(&result),
        ["Utils_Lib", "api", "cli", "core", "worker"]
    );

    let core = &result.packages[3];
    assert!(core.changed);
    assert!(core.affected_by.is_empty());
    let cli = &result.packages[2];
    assert!(!cli.changed);
    assert_eq!(cli.affected_by, ["api"]);
}

#[test]
fn change_in_leaf_affects_only_dependents() {
    let result = affected(&["apps/api/main.py"]);
    assert_eq!(names(&result), ["api", "cli"]);
}

#[test]
fn files_belong_to_the_deepest_member() {
    let result = affected(&["packages/core/contrib/plugin.py"]);
    assert_eq!(names(&result), ["core-contrib"]);
}

#[test]
fn excluded_and_root_files_are_unowned() {
    let result = affected(&["packages/excluded/x.py", "uv.lock"]);
    assert!(result.packages.is_empty());
    assert_eq!(result.unowned_files.len(), 2);
}

#[test]
fn cli_reads_git_diff_from_stdin() {
    let diff = "\
diff --git a/tests/uv_workspace/packages/utils/utils.py b/tests/uv_workspace/packages/utils/utils.py
--- a/tests/uv_workspace/packages/utils/utils.py
+++ b/tests/uv_workspace/packages/utils/utils.py
@@ -1 +1 @@
-x = 1
+x = 2
";
    let output = run_affected(&[], diff);
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Utils_Lib\napi\ncli\n"
    );
}

#[test]
fn cli_prints_json() {
    let output = run_affected(
        &["--output-format", "json"],
        "tests/uv_workspace/apps/worker/worker.py\nREADME.md\n",
    );
    assert!(output.status.success());
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["packages"][0]["name"], "worker");
    assert_eq!(json["packages"][0]["changed"], true);
    assert_eq!(json["packages"].as_array().unwrap().len(), 1);
    assert!(
        json["unowned_files"][0]
            .as_str()
            .unwrap()
            .ends_with("README.md")
    );
}

const CORE_MATH: &str = "packages/core/src/core/math.py";

#[test]
fn imports_follow_reexported_symbols() {
    // Line 10 is the body of `multiply`, which `core` re-exports and `core-contrib` imports
    // without declaring a dependency on `core`.
    let result = affected_by_imports(vec![(CORE_MATH, added(&[10]))]);
    assert_eq!(result.changed_symbols, ["core.math:multiply"]);
    assert_eq!(names(&result), ["core", "core-contrib"]);
    assert_eq!(result.packages[1].affected_by, ["core"]);
}

#[test]
fn imports_follow_references_within_modules() {
    // `_check` is only used by `add`, which `utils_lib.total` calls, which `api` and `cli` use.
    let result = affected_by_imports(vec![(CORE_MATH, added(&[2]))]);
    assert_eq!(result.changed_symbols, ["core.math:_check"]);
    assert_eq!(names(&result), ["Utils_Lib", "api", "cli", "core"]);
}

#[test]
fn imports_ignore_changes_outside_statements() {
    let result = affected_by_imports(vec![(CORE_MATH, added(&[3]))]);
    assert!(result.changed_symbols.is_empty());
    assert_eq!(names(&result), ["core"]);
}

#[test]
fn imports_track_removed_statements() {
    let result = affected_by_imports(vec![(
        CORE_MATH,
        Some(FileChanges {
            added_lines: Vec::new(),
            removals: vec![Removal {
                before_line: 9,
                text: "def subtract(a, b):\n    return a - b\n\n\n".into(),
            }],
        }),
    )]);
    assert_eq!(result.changed_symbols, ["core.math:subtract"]);
    assert_eq!(names(&result), ["core"]);
}

#[test]
fn imports_treat_unknown_changes_as_whole_module() {
    let result = affected_by_imports(vec![("packages/core/src/core/text.py", None)]);
    assert_eq!(result.changed_symbols, ["core.text"]);
    assert_eq!(names(&result), ["core", "worker"]);
}

#[test]
fn imports_propagate_package_body_changes_to_submodule_importers() {
    // Line 7 of `core/__init__.py` runs whenever any `core` module is imported.
    let result = affected_by_imports(vec![("packages/core/src/core/__init__.py", added(&[7]))]);
    assert_eq!(result.changed_symbols, ["core"]);
    assert_eq!(
        names(&result),
        ["Utils_Lib", "api", "cli", "core", "core-contrib", "worker"]
    );
}

#[test]
fn imports_treat_package_metadata_changes_as_whole_package() {
    let result = affected_by_imports(vec![("packages/core/pyproject.toml", added(&[3]))]);
    assert_eq!(
        names(&result),
        ["Utils_Lib", "api", "cli", "core", "core-contrib", "worker"]
    );
}

#[test]
fn imports_follow_names_used_by_module_body() {
    // No other package imports `core:logging`, but the body of `core/__init__.py` uses it, and
    // that body runs whenever a `core` module is imported.
    let result = affected_by_imports(vec![("packages/core/src/core/__init__.py", added(&[1]))]);
    assert_eq!(result.changed_symbols, ["core:logging"]);
    assert_eq!(
        names(&result),
        ["Utils_Lib", "api", "cli", "core", "core-contrib", "worker"]
    );
}

#[test]
fn imports_treat_deleted_modules_as_changed() {
    let result = affected_by_imports(vec![("apps/api/src/api/removed.py", None)]);
    assert_eq!(result.changed_symbols, ["api.removed"]);
    assert_eq!(names(&result), ["api"]);
}

#[test]
fn cli_traces_imports_from_git_diff() {
    let diff = "\
diff --git a/tests/uv_workspace/packages/core/src/core/text.py b/tests/uv_workspace/packages/core/src/core/text.py
--- a/tests/uv_workspace/packages/core/src/core/text.py
+++ b/tests/uv_workspace/packages/core/src/core/text.py
@@ -2 +2 @@ def shout(text):
-    return text.upper()
+    return text.upper() + \"!\"
";
    let output = run_affected(&["--trace", "imports", "--output-format", "json"], diff);
    assert!(output.status.success());
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        json["changed_symbols"],
        serde_json::json!(["core.text:shout"])
    );
    let names: Vec<_> = json["packages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|package| package["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["core", "worker"]);
}

fn absolute(paths: &[&str]) -> Vec<PathBuf> {
    let root = workspace_path();
    paths.iter().map(|path| root.join(path)).collect()
}

#[test]
fn dependencies_can_be_limited_to_paths() {
    let root = workspace_path();
    let workspace = Workspace::discover(&root).unwrap();
    let changed = [root.join("packages/core/src/core/__init__.py")];
    let affected_in = |paths: &[&str]| workspace.affected_in(&changed, &absolute(paths));

    assert_eq!(
        names(&affected_in(&[])),
        ["Utils_Lib", "api", "cli", "core", "worker"]
    );
    // The packages inside a directory.
    assert_eq!(names(&affected_in(&["apps"])), ["api", "cli", "worker"]);
    // `core-contrib` is inside the directory too, but does not depend on `core`.
    assert_eq!(names(&affected_in(&["packages/core"])), ["core"]);
    assert!(affected_in(&["packages/core/contrib"]).packages.is_empty());
    // The package a file or directory belongs to.
    assert_eq!(names(&affected_in(&["apps/worker/src"])), ["worker"]);
    assert_eq!(
        names(&affected_in(&["apps/api/pyproject.toml", "packages/utils"])),
        ["Utils_Lib", "api"]
    );
}

#[test]
fn imports_can_be_limited_to_paths() {
    let root = workspace_path();
    let workspace = Workspace::discover(&root).unwrap();
    // `_check` is only used by `add`, which `utils_lib.total` calls, which `api` and `cli` use.
    let changed = [ChangedFile {
        path: root.join(CORE_MATH),
        changes: added(&[2]),
    }];
    let affected_in = |paths: &[&str]| workspace.affected_by_imports_in(&changed, &absolute(paths));

    assert_eq!(
        names(&affected_in(&[])),
        ["Utils_Lib", "api", "cli", "core"]
    );
    assert_eq!(names(&affected_in(&["apps"])), ["api", "cli"]);
    assert_eq!(names(&affected_in(&["apps/api"])), ["api"]);
    assert_eq!(
        names(&affected_in(&["apps/api", "packages/utils"])),
        ["Utils_Lib", "api"]
    );
    assert!(affected_in(&["apps/worker"]).packages.is_empty());

    // Paths inside a package only look at that part of the package. `core/text.py` does not
    // use `_check`, and the changed file is not in the path.
    assert!(
        affected_in(&["packages/core/src/core/text.py"])
            .packages
            .is_empty()
    );
    // `core/__init__.py` imports `add`, which uses `_check`.
    let reexport = affected_in(&["packages/core/src/core/__init__.py"]);
    assert_eq!(names(&reexport), ["core"]);
    assert!(!reexport.packages[0].changed);
    // The changed file itself.
    let changed_file = affected_in(&[CORE_MATH]);
    assert_eq!(names(&changed_file), ["core"]);
    assert!(changed_file.packages[0].changed);
}

#[test]
fn cli_limits_packages_to_paths() {
    let diff = "\
diff --git a/tests/uv_workspace/packages/core/src/core/text.py b/tests/uv_workspace/packages/core/src/core/text.py
--- a/tests/uv_workspace/packages/core/src/core/text.py
+++ b/tests/uv_workspace/packages/core/src/core/text.py
@@ -2 +2 @@ def shout(text):
-    return text.upper()
+    return text.upper() + \"!\"
";
    let stdout = |arguments: &[&str]| {
        let output = run_affected(arguments, diff);
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    // `shout` is used by `worker`, which declares a dependency on `core`.
    assert_eq!(stdout(&["--trace", "imports"]), "core\nworker\n");
    assert_eq!(stdout(&["--trace", "imports", "apps/"]), "worker\n");
    assert_eq!(stdout(&["--trace", "imports", "apps/api/", "apps/cli"]), "");
    // Following declared dependencies, every package depending on `core` is affected.
    assert_eq!(stdout(&["apps/"]), "api\ncli\nworker\n");
    assert_eq!(stdout(&["packages/core/src/core/math.py"]), "core\n");

    let output = run_affected(&["no/such/path"], diff);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no/such/path"));
}
