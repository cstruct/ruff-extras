//! Methods are symbols of their own: a change to a method affects the code reaching both its
//! class and an access of an attribute with its name, instead of all code using the class.

use std::path::PathBuf;

use ruff_extras::affected::{AffectedTests, ChangedFile, FileChanges, Workspace};

const SERVICE: &str = "packages/store/src/store/service.py";
const BACKEND: &str = "packages/store/src/store/backend.py";

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/methods_workspace")
        .canonicalize()
        .unwrap()
}

fn changed(path: &str, line: u32) -> Vec<ChangedFile> {
    vec![ChangedFile {
        path: root().join(path),
        changes: Some(FileChanges {
            added_lines: vec![line],
            removals: Vec::new(),
        }),
    }]
}

fn affected(path: &str, line: u32) -> AffectedTests {
    let workspace = Workspace::discover(&root()).unwrap();
    workspace.affected_tests(&changed(path, line))
}

/// The tests of a file in `packages/store/tests` affected by adding or modifying `line` of
/// `path`, or the name of the file when all of them are.
fn tests_of(file: &str, path: &str, line: u32) -> Vec<String> {
    let root = root();
    let file = format!("packages/store/tests/{file}");
    affected(path, line)
        .selectors
        .iter()
        .map(|selector| selector.node_id(&root))
        .filter_map(|id| match id.split_once("::") {
            Some((selected, test)) => (selected == file).then(|| test.to_string()),
            None => (id == file).then_some(id),
        })
        .collect()
}

/// The tests of `test_service.py` affected by adding or modifying `line` of `path`.
fn tests(path: &str, line: u32) -> Vec<String> {
    tests_of("test_service.py", path, line)
}

/// The packages affected by adding or modifying `line` of `path`.
fn packages(path: &str, line: u32) -> Vec<String> {
    let workspace = Workspace::discover(&root()).unwrap();
    let result = workspace.affected_by_imports(&changed(path, line));
    result
        .packages
        .into_iter()
        .map(|package| package.name)
        .collect()
}

#[test]
fn a_changed_method_affects_the_tests_calling_it() {
    // The body of `Reads.read`. Most tests use `service`, an instance of a class deriving
    // from `Reads`. Of those, `test_read` calls `read`, and `test_read_twice` calls
    // `read_twice`, which calls `self.read`.
    let result = affected(SERVICE, 9);
    assert_eq!(result.changed_symbols, ["store.service:Reads.read"]);
    assert_eq!(
        tests(SERVICE, 9),
        // `test_named` calls a method whose name it is passed.
        ["test_read", "test_read_twice", "test_named"]
    );
    let test = |name: &str| {
        let test = result.tests.iter().find(|test| test.name == name);
        test.unwrap().trace.clone()
    };
    assert_eq!(test("test_read"), ["store.service:Reads.read"]);
    assert_eq!(
        test("test_read_twice"),
        ["store.service:Reads.read_twice", "store.service:Reads.read"]
    );
}

#[test]
fn what_a_method_uses_affects_the_tests_calling_the_method() {
    // The body of `lookup`, which only `Reads.read` calls.
    assert_eq!(
        tests(BACKEND, 5),
        ["test_read", "test_read_twice", "test_named"]
    );
}

#[test]
fn methods_stay_their_own_through_decorators_that_wrap_them() {
    // `@logged` and `@retried(2)` are functions of the workspace returning a function that
    // calls the method, and `@property` is known not to hand the method to other code.
    assert_eq!(tests(SERVICE, 18), ["test_write", "test_named"]);
    assert_eq!(tests(SERVICE, 22), ["test_write_again", "test_named"]);
    assert_eq!(tests(SERVICE, 26), ["test_size", "test_named"]);
}

#[test]
fn attributes_named_by_strings_are_accesses() {
    // `monkeypatch.setattr(service, "describe", ...)` in `test_patched`.
    assert_eq!(tests(SERVICE, 34), ["test_patched", "test_named"]);
}

#[test]
fn methods_that_may_be_called_without_being_named_are_part_of_their_class() {
    // `__init__` is called by creating an instance, so by all tests using `Service` or
    // `service`.
    assert_eq!(
        tests(SERVICE, 31),
        [
            "test_read",
            "test_read_twice",
            "test_write",
            "test_write_again",
            "test_size",
            "test_created",
            "test_patched",
            "test_named",
        ]
    );
    // `@registered` keeps the method in a list, which other code may call it from.
    assert_eq!(tests(SERVICE, 40), ["test_plugin"]);
    // `logging.Handler` is not part of the workspace, and may call the methods of the
    // classes deriving from it.
    assert_eq!(tests(SERVICE, 48), ["test_handler"]);
    assert_eq!(tests(SERVICE, 51), ["test_handler"]);
}

#[test]
fn a_method_nothing_accesses_affects_no_test() {
    // `Plugin.stop`, which `test_plugin` creating a `Plugin` does not call.
    let result = affected(SERVICE, 43);
    assert_eq!(result.changed_symbols, ["store.service:Plugin.stop"]);
    assert!(result.selectors.is_empty());
}

#[test]
fn attributes_with_unknown_names_are_of_the_class_of_the_value() {
    // `Fields.call` calls `getattr(self, name)()`, which may be any method of `Fields`.
    // `test_named` calls `getattr(service, name)()`, which may be any method of anything,
    // but it does not use `Fields`.
    assert_eq!(tests(SERVICE, 61), ["test_fields"]);
}

#[test]
fn a_changed_method_affects_the_packages_calling_it() {
    // `report` calls `service.read`, and `audit` calls `Service().describe()`.
    assert_eq!(packages(SERVICE, 9), ["report", "store"]);
    assert_eq!(packages(SERVICE, 34), ["audit", "store"]);
    // Both create or use a `Service`.
    assert_eq!(packages(SERVICE, 31), ["audit", "report", "store"]);
}

const CLI: &str = "packages/store/src/store/cli.py";

#[test]
fn a_module_imported_in_a_function_is_used_by_its_attributes() {
    // `test_version` imports `cli` as `tool` and calls `tool.version()`, and `test_whole`
    // passes the module to `vars`.
    assert_eq!(
        tests_of("test_cli.py", CLI, 7),
        ["packages/store/tests/test_cli.py"]
    );
    // The body of `unused`.
    assert_eq!(tests_of("test_cli.py", CLI, 11), ["test_whole"]);
}

#[test]
fn code_run_as_a_script_is_not_run_by_importing_the_module() {
    // `if __name__ == "__main__":` calls `service.read`. Only `test_whole`, which uses
    // everything in the module, depends on it.
    let result = affected(CLI, 15);
    assert_eq!(
        result.changed_symbols,
        ["store.cli:__main__", "store.cli:result"]
    );
    assert_eq!(tests_of("test_cli.py", CLI, 15), ["test_whole"]);
    assert_eq!(tests_of("test_cli.py", SERVICE, 9), ["test_whole"]);
}
