//! Select the pytest tests affected by a change.
//!
//! Tests are the nodes of the import graph that pytest collects: `test*` functions, and the
//! `test*` methods of `Test*` and `TestCase` classes, in `test_*.py` and `*_test.py` files. A
//! test is affected when it changed, or when it reaches a changed symbol through the names it
//! references.
//!
//! Tests also depend on code they never reference by name, which is added to the graph here:
//!
//! - the fixtures a test requests, found the way pytest finds them: in the test's module, then
//!   in the `conftest.py` of its directory and of each parent directory
//! - the fixtures those fixtures request, and autouse fixtures
//! - the hooks of the `conftest.py` files, and the modules in `pytest_plugins`
//! - everything that runs when the test's module and the `conftest.py` files are imported

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{Expr, Stmt, StmtClassDef, StmtFunctionDef};

use super::imports::{Graph, ModuleId, NodeId, NodeKey, Taint};
use super::{ChangedFile, Workspace, fastapi};

/// How many tests are followed to what they reach at once. More take more memory.
const ROOTS_AT_ONCE: usize = 512;

/// A test affected by a change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AffectedTest {
    /// The absolute path of the file defining the test.
    pub file: PathBuf,
    /// The test within its file, e.g. `test_add` or `TestMath::test_add`. A test class is
    /// listed instead of its tests when it has none of its own, as it then inherits them.
    pub name: String,
    /// Whether the test itself changed, rather than something it depends on.
    pub changed: bool,
    /// The symbols leading from the test to the change it depends on, ending in the changed
    /// symbol. Empty when the test itself changed.
    pub trace: Vec<String>,
}

/// A file, class or function to pass to pytest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestSelector {
    /// The absolute path of the test file.
    pub file: PathBuf,
    /// The class or function within the file, or `None` to select all of its tests.
    pub name: Option<String>,
}

impl TestSelector {
    /// The pytest node ID of the selection, with the file relative to `base` when inside it.
    pub fn node_id(&self, base: &Path) -> String {
        node_id(&self.file, self.name.as_deref(), base)
    }
}

impl AffectedTest {
    /// The pytest node ID of the test, with the file relative to `base` when inside it.
    pub fn node_id(&self, base: &Path) -> String {
        node_id(&self.file, Some(&self.name), base)
    }
}

fn node_id(file: &Path, name: Option<&str>, base: &Path) -> String {
    let file = file.strip_prefix(base).unwrap_or(file).display();
    match name {
        Some(name) => format!("{file}::{name}"),
        None => file.to_string(),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AffectedTests {
    /// The affected tests, sorted by file and in the order they are defined.
    pub tests: Vec<AffectedTest>,
    /// The smallest selection running all affected tests: whole files and classes when all of
    /// their tests are affected, single tests otherwise.
    pub selectors: Vec<TestSelector>,
    /// Changed top-level symbols as `module:name`, or `module` for other module-level code.
    pub changed_symbols: Vec<String>,
}

/// The tests and fixtures defined by a module.
#[derive(Debug, Default)]
pub(super) struct PytestInfo {
    /// The tests pytest collects from the module; empty unless it is a test file.
    items: Vec<TestItem>,
    /// Fixtures defined at the top level of the module.
    fixtures: HashMap<String, Fixture>,
    /// Fixtures requested for every test of the module through `pytestmark`.
    usefixtures: Vec<String>,
    /// The modules named by `pytest_plugins`.
    plugins: Vec<String>,
}

#[derive(Debug)]
struct Fixture {
    /// The symbol of the module holding the function of the fixture, which has another name
    /// than the fixture when it is given one with `name=`.
    function: String,
    /// The fixtures requested by the fixture.
    requested: Vec<String>,
    autouse: bool,
}

/// Where fixtures are found by name.
#[derive(Debug, Default)]
pub(super) struct FixtureIndex {
    /// Per module, the fixtures visible in it by name, as the modules defining them and
    /// their names there: its own fixtures, and those it imports.
    visible: Vec<HashMap<String, Vec<(ModuleId, String)>>>,
    /// The modules defining a fixture of each name.
    by_name: HashMap<String, Vec<ModuleId>>,
}

impl FixtureIndex {
    pub(super) fn build(graph: &Graph) -> Self {
        let modules = 0..graph.modules.len();
        let mut index = Self {
            visible: vec![HashMap::new(); graph.modules.len()],
            by_name: HashMap::new(),
        };
        for module in modules.clone() {
            for name in graph.modules[module].pytest.fixtures.keys() {
                index.visible[module].insert(name.clone(), vec![(module, name.clone())]);
                index.by_name.entry(name.clone()).or_default().push(module);
            }
        }
        // Fixtures are visible where their functions are imported, under any name.
        for module in modules.clone() {
            for imported in graph.imported_names(module) {
                for (defined, function) in graph.definitions(module, imported, &[]) {
                    let fixtures = &graph.modules[defined].pytest.fixtures;
                    for (name, fixture) in fixtures {
                        let visible = index.visible[module].entry(name.clone()).or_default();
                        if fixture.function == function
                            && !visible.contains(&(defined, name.clone()))
                        {
                            visible.push((defined, name.clone()));
                        }
                    }
                    index.visible[module].retain(|_, visible| !visible.is_empty());
                }
            }
        }
        // And where their modules are imported with `from module import *`.
        for module in modules {
            let member = graph.modules[module].member;
            for star in &graph.stars[module] {
                for target in graph.candidates(star, member) {
                    for (name, defined) in index.visible[target].clone() {
                        index.visible[module].entry(name).or_insert(defined);
                    }
                }
            }
        }
        index
    }

    /// The fixtures of a name registered in ways that are not followed, such as by a plugin:
    /// those of the workspace member of `module`, or else of the whole workspace.
    fn anywhere<'g>(&'g self, graph: &'g Graph, module: ModuleId, name: &str) -> Vec<ModuleId> {
        let modules = self
            .by_name
            .get(name)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let member = graph.modules[module].member;
        let local: Vec<_> = modules
            .iter()
            .copied()
            .filter(|&module| graph.modules[module].member == member)
            .collect();
        if local.is_empty() {
            modules.to_vec()
        } else {
            local
        }
    }
}

#[derive(Debug)]
struct TestItem {
    /// The test within its file, e.g. `TestMath::test_add`.
    name: String,
    /// The symbol holding the code of the test.
    symbol: String,
    /// The class scopes of the classes containing the test.
    scopes: Vec<String>,
    /// The fixtures requested by the test, including those requested for all tests of its
    /// classes.
    requested: Vec<String>,
    /// For test classes: whether the class defines tests itself.
    class_with_tests: Option<bool>,
}

/// What pytest collects as tests, from its `python_files`, `python_classes` and
/// `python_functions` settings.
#[derive(Debug, Clone)]
pub(super) struct Collection {
    files: Vec<String>,
    classes: Vec<String>,
    functions: Vec<String>,
}

impl Default for Collection {
    fn default() -> Self {
        Self {
            files: Settings::DEFAULT_FILES.map(str::to_string).to_vec(),
            classes: Settings::DEFAULT_CLASSES.map(str::to_string).to_vec(),
            functions: Settings::DEFAULT_FUNCTIONS.map(str::to_string).to_vec(),
        }
    }
}

/// The collection settings of one pytest configuration file. Settings that are not given are
/// `None`.
#[derive(Debug, Default)]
struct Settings {
    files: Option<Vec<String>>,
    classes: Option<Vec<String>>,
    functions: Option<Vec<String>>,
}

impl Settings {
    const DEFAULT_FILES: [&'static str; 2] = ["test_*.py", "*_test.py"];
    const DEFAULT_CLASSES: [&'static str; 1] = ["Test"];
    const DEFAULT_FUNCTIONS: [&'static str; 1] = ["test"];

    /// Read the pytest configuration in `directory`, if it has one, from the files pytest
    /// looks for in its order of preference.
    fn read(directory: &Path) -> Option<Self> {
        let read = |name: &str| std::fs::read_to_string(directory.join(name)).ok();
        let ini = |name: &str, section: &str| {
            let values = ini_section(&read(name)?, section)?;
            let list = |key: &str| {
                values
                    .get(key)
                    .map(|value| value.split_whitespace().map(str::to_string).collect())
            };
            Some(Self {
                files: list("python_files"),
                classes: list("python_classes"),
                functions: list("python_functions"),
            })
        };
        ini("pytest.ini", "pytest")
            .or_else(|| ini(".pytest.ini", "pytest"))
            .or_else(|| Self::from_pyproject(&read("pyproject.toml")?))
            .or_else(|| ini("tox.ini", "pytest"))
            .or_else(|| ini("setup.cfg", "tool:pytest"))
    }

    fn from_pyproject(contents: &str) -> Option<Self> {
        let pyproject: toml::Value = toml::from_str(contents).ok()?;
        let pytest = pyproject.get("tool")?.get("pytest")?;
        // `[tool.pytest.ini_options]`, or the settings directly in `[tool.pytest]`.
        let options = pytest.get("ini_options").unwrap_or(pytest);
        let list = |key: &str| match options.get(key)? {
            toml::Value::String(value) => {
                Some(value.split_whitespace().map(str::to_string).collect())
            }
            toml::Value::Array(values) => Some(
                values
                    .iter()
                    .filter_map(|value| value.as_str().map(str::to_string))
                    .collect(),
            ),
            _ => None,
        };
        Some(Self {
            files: list("python_files"),
            classes: list("python_classes"),
            functions: list("python_functions"),
        })
    }
}

/// The settings of a section of an INI file, with the lines continuing a value joined to it.
fn ini_section(contents: &str, section: &str) -> Option<HashMap<String, String>> {
    let mut values: Option<HashMap<String, String>> = None;
    let mut last_key: Option<String> = None;
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(['#', ';']) {
            continue;
        }
        if let Some(name) = trimmed
            .strip_prefix('[')
            .and_then(|name| name.strip_suffix(']'))
        {
            if values.is_some() {
                break;
            }
            if name.trim() == section {
                values = Some(HashMap::new());
            }
            last_key = None;
            continue;
        }
        let Some(values) = &mut values else {
            continue;
        };
        if line.starts_with(char::is_whitespace) {
            if let Some(value) = last_key.as_ref().and_then(|key| values.get_mut(key)) {
                value.push(' ');
                value.push_str(trimmed);
            }
        } else if let Some((key, value)) = trimmed.split_once(['=', ':']) {
            let key = key.trim().to_string();
            values.insert(key.clone(), value.trim().to_string());
            last_key = Some(key);
        }
    }
    values
}

impl Collection {
    /// The settings for the files in `directory`, from the pytest configuration in it and in
    /// each of its parent directories up to `root`. Which of those pytest uses depends on
    /// where it is run and with which arguments, so a test is what any of them collects.
    pub(super) fn discover(directory: &Path, root: &Path) -> Self {
        let settings: Vec<_> = directory
            .ancestors()
            .take_while(|ancestor| ancestor.starts_with(root))
            .filter_map(Settings::read)
            .collect();
        if settings.is_empty() {
            return Self::default();
        }
        fn merged<const N: usize>(
            settings: &[Settings],
            given: impl Fn(&Settings) -> &Option<Vec<String>>,
            default: [&str; N],
        ) -> Vec<String> {
            let mut merged: Vec<String> = Vec::new();
            for settings in settings {
                let patterns = match given(settings) {
                    Some(patterns) => patterns.clone(),
                    None => default.map(str::to_string).to_vec(),
                };
                for pattern in patterns {
                    if !merged.contains(&pattern) {
                        merged.push(pattern);
                    }
                }
            }
            merged
        }
        Self {
            files: merged(
                &settings,
                |settings| &settings.files,
                Settings::DEFAULT_FILES,
            ),
            classes: merged(
                &settings,
                |settings| &settings.classes,
                Settings::DEFAULT_CLASSES,
            ),
            functions: merged(
                &settings,
                |settings| &settings.functions,
                Settings::DEFAULT_FUNCTIONS,
            ),
        }
    }

    /// Whether pytest collects tests from `path`, an absolute path.
    pub(super) fn is_test_file(&self, path: &Path) -> bool {
        if path.extension().is_none_or(|extension| extension != "py") {
            return false;
        }
        let (Some(name), Some(full)) = (
            path.file_name().and_then(|name| name.to_str()),
            path.to_str(),
        ) else {
            return false;
        };
        // Like `fnmatch`, where `*` also matches the separators of a path.
        let options = glob::MatchOptions {
            case_sensitive: true,
            require_literal_separator: false,
            require_literal_leading_dot: false,
        };
        self.files.iter().any(|pattern| {
            // Patterns without a directory are matched against the name of the file, and
            // others against the end of its path.
            let (pattern, text) = if !pattern.contains('/') {
                (pattern.clone(), name)
            } else if pattern.starts_with('/') {
                (pattern.clone(), full)
            } else {
                (format!("*/{pattern}"), full)
            };
            glob::Pattern::new(&pattern).is_ok_and(|pattern| pattern.matches_with(text, options))
        })
    }

    /// Whether `name` starts with one of `patterns`, or matches one that is a glob.
    fn matches_name(patterns: &[String], name: &str) -> bool {
        patterns.iter().any(|pattern| {
            name.starts_with(pattern.as_str())
                || (pattern.contains(['*', '?', '['])
                    && glob::Pattern::new(pattern).is_ok_and(|pattern| pattern.matches(name)))
        })
    }

    /// Whether pytest collects `function` as a test.
    pub(super) fn is_test_function(&self, function: &StmtFunctionDef) -> bool {
        Self::matches_name(&self.functions, function.name.as_str())
            && fixture_autouse(function).is_none()
    }

    /// Whether pytest collects tests from `class`: by its name, or because it looks like a
    /// `unittest.TestCase`.
    pub(super) fn is_test_class(&self, class: &StmtClassDef) -> bool {
        Self::matches_name(&self.classes, class.name.as_str())
            || class.arguments.as_ref().is_some_and(|arguments| {
                arguments
                    .args
                    .iter()
                    .any(|base| callee_name(base).is_some_and(|name| name.ends_with("TestCase")))
            })
    }
}

/// The symbol for the code shared by the tests of the test class with symbol `class`.
pub(super) fn class_scope(class: &str) -> String {
    format!("{class}::<class>")
}

/// The last segment of a dotted name, e.g. `fixture` for `pytest.fixture`.
fn callee_name(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Name(name) => Some(name.id.as_str()),
        Expr::Attribute(attribute) => Some(attribute.attr.as_str()),
        _ => None,
    }
}

/// Collects the string arguments of calls to a function, e.g. `usefixtures("a", "b")`.
struct CallStrings<'n> {
    callee: &'n str,
    strings: Vec<String>,
}

impl<'ast> Visitor<'ast> for CallStrings<'_> {
    fn visit_expr(&mut self, expr: &'ast Expr) {
        if let Expr::Call(call) = expr
            && callee_name(&call.func) == Some(self.callee)
        {
            self.strings
                .extend(call.arguments.args.iter().filter_map(string_literal));
        }
        visitor::walk_expr(self, expr);
    }
}

fn string_literal(expr: &Expr) -> Option<String> {
    match expr {
        Expr::StringLiteral(string) => Some(string.value.to_str().to_string()),
        _ => None,
    }
}

/// The fixtures named by `usefixtures` marks in `expr`.
fn usefixtures(expr: &Expr) -> Vec<String> {
    let mut calls = CallStrings {
        callee: "usefixtures",
        strings: Vec::new(),
    };
    calls.visit_expr(expr);
    calls.strings
}

/// The parameters a decorator gives values, when it is one like
/// `@pytest.mark.parametrize("method, path", [...])`. With `indirect`, the values are passed
/// to the fixtures of those names instead.
pub(super) fn parametrized(decorator: &Expr) -> Option<Vec<String>> {
    let Expr::Call(call) = decorator else {
        return None;
    };
    let is_parametrize = super::imports::attribute_path(&call.func)
        .is_some_and(|(name, path)| path.last().unwrap_or(&name) == "parametrize");
    if !is_parametrize || call.arguments.find_keyword("indirect").is_some() {
        return None;
    }
    match call.arguments.find_argument_value("argnames", 0)? {
        Expr::StringLiteral(names) => {
            let names = names.value.to_str().split(',');
            Some(names.map(|name| name.trim().to_string()).collect())
        }
        Expr::Tuple(ruff_python_ast::ExprTuple { elts, .. })
        | Expr::List(ruff_python_ast::ExprList { elts, .. }) => elts
            .iter()
            .map(|name| match name {
                Expr::StringLiteral(name) => Some(name.value.to_str().to_string()),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

/// The fixture `value` stands for, when it is one written as `lf("name")` or
/// `lazy_fixture("name")`, which pytest plugins fill in with the fixture of that name.
pub(super) fn lazy_fixture(value: &Expr) -> Option<String> {
    let Expr::Call(call) = value else {
        return None;
    };
    matches!(callee_name(&call.func), Some("lf" | "lazy_fixture"))
        .then(|| call.arguments.args.first().and_then(string_literal))
        .flatten()
}

/// The fixtures requested by a test or fixture function: its parameters, `usefixtures` marks,
/// `request.getfixturevalue("name")` calls, and the fixtures `parametrize` gives it with
/// `lf("name")`.
fn requested_fixtures(function: &StmtFunctionDef) -> Vec<String> {
    let parameters = &function.parameters;
    // Parameters given values by `parametrize` are not filled in with fixtures.
    let parametrized: Vec<String> = function
        .decorator_list
        .iter()
        .filter_map(|decorator| parametrized(&decorator.expression))
        .flatten()
        .collect();
    let mut requested: Vec<String> = parameters
        .posonlyargs
        .iter()
        .chain(&parameters.args)
        .chain(&parameters.kwonlyargs)
        // Nor are parameters with defaults.
        .filter(|parameter| parameter.default.is_none())
        .map(|parameter| parameter.parameter.name.as_str())
        .filter(|name| !matches!(*name, "self" | "cls"))
        .filter(|name| !parametrized.iter().any(|parametrized| parametrized == name))
        .map(str::to_string)
        .collect();
    for decorator in &function.decorator_list {
        requested.extend(usefixtures(&decorator.expression));
        for callee in ["lf", "lazy_fixture"] {
            let mut lazy = CallStrings {
                callee,
                strings: Vec::new(),
            };
            lazy.visit_expr(&decorator.expression);
            requested.extend(lazy.strings);
        }
    }
    let mut calls = CallStrings {
        callee: "getfixturevalue",
        strings: Vec::new(),
    };
    calls.visit_body(&function.body);
    requested.extend(calls.strings);
    requested
}

/// Whether `function` is a fixture, decorated with `fixture`, `pytest.fixture` or alike, and if
/// so whether it is an autouse fixture.
fn fixture_autouse(function: &StmtFunctionDef) -> Option<bool> {
    function.decorator_list.iter().find_map(|decorator| {
        let (callee, arguments) = match &decorator.expression {
            Expr::Call(call) => (&*call.func, Some(&call.arguments)),
            other => (other, None),
        };
        (callee_name(callee) == Some("fixture")).then(|| {
            arguments.is_some_and(|arguments| {
                arguments.keywords.iter().any(|keyword| {
                    keyword.arg.as_ref().is_some_and(|arg| arg.as_str() == "autouse")
                        // Anything but a literal `False` may turn out to be true.
                        && !matches!(&keyword.value, Expr::BooleanLiteral(literal) if !literal.value)
                })
            })
        })
    })
}

/// Whether `function` is a fixture.
pub(super) fn is_fixture(function: &StmtFunctionDef) -> bool {
    fixture_autouse(function).is_some()
}

/// The fixture defined by `function`, if any, and its name.
fn fixture(function: &StmtFunctionDef) -> Option<(String, Fixture)> {
    let autouse = fixture_autouse(function)?;
    // `@pytest.fixture(name="client")` gives the fixture another name than its function.
    let name = function
        .decorator_list
        .iter()
        .filter_map(|decorator| decorator.expression.as_call_expr())
        .filter(|call| callee_name(&call.func) == Some("fixture"))
        .find_map(|call| string_literal(&call.arguments.find_keyword("name")?.value))
        .unwrap_or_else(|| function.name.id.to_string());
    Some((
        name,
        Fixture {
            function: function.name.id.to_string(),
            requested: requested_fixtures(function),
            autouse,
        },
    ))
}

impl PytestInfo {
    /// Whether the fixture `name` of the module is defined by `function`.
    pub(super) fn is_fixture_of(&self, name: &str, function: &str) -> bool {
        self.fixtures
            .get(name)
            .is_some_and(|fixture| fixture.function == function)
    }

    /// Collect the tests and fixtures of a module. `tests` is what pytest collects as tests
    /// from the module, or `None` when it does not collect any.
    pub(super) fn collect(body: &[Stmt], tests: Option<&Collection>) -> Self {
        let mut info = Self::default();
        info.collect_module(body, tests);
        info
    }

    fn collect_module(&mut self, body: &[Stmt], tests: Option<&Collection>) {
        for stmt in body {
            match stmt {
                Stmt::FunctionDef(function) => {
                    let name = function.name.id.to_string();
                    if let Some((fixture_name, fixture)) = fixture(function) {
                        self.fixtures.insert(fixture_name, fixture);
                    } else if tests.is_some_and(|tests| tests.is_test_function(function)) {
                        self.items.push(TestItem {
                            symbol: name.clone(),
                            name,
                            scopes: Vec::new(),
                            requested: requested_fixtures(function),
                            class_with_tests: None,
                        });
                    }
                }
                Stmt::ClassDef(class) => {
                    if let Some(tests) = tests.filter(|tests| tests.is_test_class(class)) {
                        self.collect_class(class, class.name.id.to_string(), &[], &[], tests);
                    }
                }
                Stmt::Assign(assign) => {
                    for target in &assign.targets {
                        self.collect_assignment(target, &assign.value);
                    }
                }
                Stmt::AnnAssign(assign) => {
                    if let Some(value) = &assign.value {
                        self.collect_assignment(&assign.target, value);
                    }
                }
                // Tests and fixtures may be defined conditionally.
                Stmt::If(if_stmt) => {
                    self.collect_module(&if_stmt.body, tests);
                    for clause in &if_stmt.elif_else_clauses {
                        self.collect_module(&clause.body, tests);
                    }
                }
                Stmt::Try(try_stmt) => {
                    self.collect_module(&try_stmt.body, tests);
                    for handler in &try_stmt.handlers {
                        let ruff_python_ast::ExceptHandler::ExceptHandler(handler) = handler;
                        self.collect_module(&handler.body, tests);
                    }
                    self.collect_module(&try_stmt.orelse, tests);
                    self.collect_module(&try_stmt.finalbody, tests);
                }
                Stmt::With(with) => self.collect_module(&with.body, tests),
                _ => {}
            }
        }
    }

    fn collect_assignment(&mut self, target: &Expr, value: &Expr) {
        let Expr::Name(target) = target else {
            return;
        };
        match target.id.as_str() {
            "pytestmark" => self.usefixtures.extend(usefixtures(value)),
            "pytest_plugins" => match value {
                Expr::List(list) => self
                    .plugins
                    .extend(list.elts.iter().filter_map(string_literal)),
                Expr::Tuple(tuple) => self
                    .plugins
                    .extend(tuple.elts.iter().filter_map(string_literal)),
                value => self.plugins.extend(string_literal(value)),
            },
            _ => {}
        }
    }

    /// Collect the tests of a test class. `name` is the symbol of the class, `scopes` the
    /// scopes of the classes it is nested in, and `inherited` the fixtures requested for all
    /// tests of those classes.
    fn collect_class(
        &mut self,
        class: &StmtClassDef,
        name: String,
        scopes: &[String],
        inherited: &[String],
        tests: &Collection,
    ) {
        let mut requested = inherited.to_vec();
        for decorator in &class.decorator_list {
            requested.extend(usefixtures(&decorator.expression));
        }
        let mut has_tests = false;
        for stmt in &class.body {
            match stmt {
                Stmt::FunctionDef(function) => match fixture(function) {
                    // Fixtures of the class may be requested by any of its tests.
                    Some((_, fixture)) => requested.extend(fixture.requested),
                    None => has_tests |= tests.is_test_function(function),
                },
                Stmt::Assign(assign) => {
                    let is_pytestmark = assign
                        .targets
                        .iter()
                        .any(|target| matches!(target, Expr::Name(name) if name.id.as_str() == "pytestmark"));
                    if is_pytestmark {
                        requested.extend(usefixtures(&assign.value));
                    }
                }
                _ => {}
            }
        }

        let scope = class_scope(&name);
        self.items.push(TestItem {
            name: name.clone(),
            symbol: scope.clone(),
            scopes: scopes.to_vec(),
            requested: requested.clone(),
            class_with_tests: Some(has_tests),
        });

        let mut scopes = scopes.to_vec();
        scopes.push(scope);
        for stmt in &class.body {
            match stmt {
                Stmt::FunctionDef(function) if tests.is_test_function(function) => {
                    let test = format!("{name}::{}", function.name.id);
                    let mut requested = requested.clone();
                    requested.extend(requested_fixtures(function));
                    self.items.push(TestItem {
                        symbol: test.clone(),
                        name: test,
                        scopes: scopes.clone(),
                        requested,
                        class_with_tests: None,
                    });
                }
                Stmt::ClassDef(nested) if tests.is_test_class(nested) => {
                    let nested_name = format!("{name}::{}", nested.name.id);
                    self.collect_class(nested, nested_name, &scopes, &requested, tests);
                }
                _ => {}
            }
        }
    }
}

/// Something a test depends on.
enum Target {
    Node(NodeKey),
    /// A name of a module that may come from one of its star imports.
    StarImported(ModuleId, String),
}

/// Finds the fixtures a test requests, the way pytest does.
struct FixtureResolver<'g, 'w> {
    graph: &'g Graph<'w>,
    /// The modules searched for fixtures, nearest first: the test's module followed by the
    /// `conftest.py` of its directory and of each parent directory.
    chain: &'g [ModuleId],
    seen: HashSet<(String, usize)>,
    targets: Vec<Target>,
}

impl FixtureResolver<'_, '_> {
    /// Request fixture `name`, searching the chain from index `from`.
    fn request(&mut self, name: &str, from: usize) {
        if !self.seen.insert((name.to_string(), from)) {
            return;
        }
        let (graph, chain) = (self.graph, self.chain);
        for (index, &module) in chain.iter().enumerate().skip(from) {
            let is_bound = graph.bound[module].contains(name);
            if is_bound {
                self.targets
                    .push(Target::Node(NodeKey::Symbol(module, name.to_string())));
            } else if !graph.stars[module].is_empty() {
                self.targets
                    .push(Target::StarImported(module, name.to_string()));
            }
            if let Some(fixtures) = graph.fixture_index.visible[module].get(name) {
                for (defined, fixture) in fixtures {
                    self.fixture(*defined, fixture, index);
                }
                return;
            }
            // Names that are bound but not fixtures here may be unrelated; keep looking.
        }
        // Not found where pytest looks: the fixture is built in, or registered in a way that
        // is not followed.
        if let Some(&module) = chain.first() {
            for defined in graph.fixture_index.anywhere(graph, module, name) {
                self.fixture(defined, name, chain.len());
            }
        }
    }

    /// Depend on the fixture `name` of `module`, found at `index` of the chain, and on the
    /// fixtures it requests.
    fn fixture(&mut self, module: ModuleId, name: &str, index: usize) {
        let Some(fixture) = self.graph.modules[module].pytest.fixtures.get(name) else {
            return;
        };
        self.targets.push(Target::Node(NodeKey::Symbol(
            module,
            fixture.function.clone(),
        )));
        for requested in &fixture.requested {
            // A fixture requesting its own name overrides the one further up.
            let from = if requested == name { index + 1 } else { 0 };
            self.request(requested, from);
        }
    }
}

/// The test's module followed by the `conftest.py` files pytest loads for it, nearest first.
pub(super) fn conftest_chain(graph: &Graph, module: ModuleId) -> Vec<ModuleId> {
    let mut chain = vec![module];
    let root = graph.workspace.root();
    let directories = graph.modules[module]
        .path
        .parent()
        .into_iter()
        .flat_map(Path::ancestors);
    for directory in directories {
        if let Some(&conftest) = graph.modules_by_path.get(&directory.join("conftest.py"))
            && conftest != module
        {
            chain.push(conftest);
        }
        if directory == root {
            break;
        }
    }
    chain
}

/// Where the fixture `name` is defined, as modules and the names of the fixture functions.
/// `chain` are the modules searched, nearest first, starting from index `from`. Fixtures
/// imported into those modules are followed to their definitions. When nothing is found, the
/// fixtures of the plugins they load are used, and else those of the name anywhere.
pub(super) fn fixture_definitions(
    graph: &Graph,
    chain: &[ModuleId],
    name: &str,
    from: usize,
) -> Vec<(ModuleId, String)> {
    let index = &graph.fixture_index;
    let functions = |fixtures: &[(ModuleId, String)]| -> Vec<(ModuleId, String)> {
        fixtures
            .iter()
            .filter_map(|(module, name)| {
                let fixture = graph.modules[*module].pytest.fixtures.get(name)?;
                Some((*module, fixture.function.clone()))
            })
            .collect()
    };
    for &module in chain.iter().skip(from) {
        if let Some(fixtures) = index
            .visible
            .get(module)
            .and_then(|visible| visible.get(name))
        {
            return functions(fixtures);
        }
    }
    let plugins: Vec<_> = chain
        .iter()
        .flat_map(|&module| {
            let member = graph.modules[module].member;
            graph.modules[module]
                .pytest
                .plugins
                .iter()
                .flat_map(move |plugin| graph.candidates(plugin, member))
        })
        .filter_map(|plugin| index.visible.get(plugin)?.get(name))
        .flat_map(|fixtures| functions(fixtures))
        .collect();
    if !plugins.is_empty() {
        return plugins;
    }
    let Some(&module) = chain.first() else {
        return Vec::new();
    };
    let anywhere: Vec<_> = index
        .anywhere(graph, module, name)
        .into_iter()
        .map(|module| (module, name.to_string()))
        .collect();
    functions(&anywhere)
}

/// Names pytest looks up in test modules and `conftest.py` files without them being referenced.
fn is_implicitly_used(name: &str) -> bool {
    name.starts_with("pytest_")
        || matches!(
            name,
            "pytestmark"
                | "setup_module"
                | "teardown_module"
                | "setup_function"
                | "teardown_function"
                | "setUpModule"
                | "tearDownModule"
        )
}

/// A test in the graph.
struct TestNode {
    module: ModuleId,
    item: usize,
    node: NodeId,
    /// The nodes whose change is a change to the test itself.
    own: Vec<NodeId>,
}

/// Add the dependencies pytest creates between tests, fixtures and `conftest.py` files to the
/// graph, returning the tests.
fn add_tests(graph_mut: &mut Graph) -> Vec<TestNode> {
    graph_mut.add_import_edges();
    graph_mut.fixture_index = FixtureIndex::build(graph_mut);
    let mut edges: Vec<(NodeKey, Target)> = Vec::new();

    let graph = &*graph_mut;
    for module in 0..graph.modules.len() {
        let info = &graph.modules[module].pytest;
        let member = graph.modules[module].member;

        // Fixtures depend on the fixtures of their own module they request. Fixtures found
        // elsewhere depend on where the test requesting them is, and are added per test.
        for (name, fixture) in &info.fixtures {
            for requested in &fixture.requested {
                let function = match info.fixtures.get(requested) {
                    _ if requested == name => continue,
                    Some(requested) => &requested.function,
                    None if graph.bound[module].contains(requested) => requested,
                    None => continue,
                };
                edges.push((
                    NodeKey::Symbol(module, fixture.function.clone()),
                    Target::Node(NodeKey::Symbol(module, function.clone())),
                ));
            }
        }
        for plugin in &info.plugins {
            for target in graph.candidates(plugin, member) {
                edges.push((
                    NodeKey::Symbol(module, "pytest_plugins".to_string()),
                    Target::Node(NodeKey::Whole(target)),
                ));
            }
        }
        if info.items.is_empty() {
            continue;
        }

        let chain = conftest_chain(graph, module);
        let mut resolver = FixtureResolver {
            graph,
            chain: &chain,
            seen: HashSet::new(),
            targets: Vec::new(),
        };
        for (index, &searched) in chain.iter().enumerate() {
            resolver
                .targets
                .push(Target::Node(NodeKey::Import(searched)));
            let mut implicit: Vec<_> = graph.bound[searched]
                .iter()
                .filter(|name| is_implicitly_used(name))
                .collect();
            implicit.sort_unstable();
            for name in implicit {
                resolver
                    .targets
                    .push(Target::Node(NodeKey::Symbol(searched, name.clone())));
            }
            let mut autouse: Vec<_> = graph.modules[searched]
                .pytest
                .fixtures
                .iter()
                .filter(|(_, fixture)| fixture.autouse)
                .map(|(name, _)| name)
                .collect();
            autouse.sort_unstable();
            for name in autouse {
                resolver.request(name, index);
            }
        }
        for name in &info.usefixtures {
            resolver.request(name, 0);
        }
        let setup = NodeKey::TestSetup(module);
        // Every test is run by pytest and its plugins.
        edges.push((setup.clone(), Target::Node(NodeKey::TestRunner)));
        edges.extend(
            std::mem::take(&mut resolver.targets)
                .into_iter()
                .map(|target| (setup.clone(), target)),
        );

        for item in &info.items {
            let node = NodeKey::Symbol(module, item.symbol.clone());
            edges.push((node.clone(), Target::Node(setup.clone())));
            for scope in &item.scopes {
                edges.push((
                    node.clone(),
                    Target::Node(NodeKey::Symbol(module, scope.clone())),
                ));
            }
            resolver.seen.clear();
            for name in &item.requested {
                resolver.request(name, 0);
            }
            edges.extend(
                std::mem::take(&mut resolver.targets)
                    .into_iter()
                    .map(|target| (node.clone(), target)),
            );
        }
    }

    let graph = graph_mut;
    for (from, target) in edges {
        let from = graph.node(from);
        let to = match target {
            Target::Node(key) => graph.node(key),
            Target::StarImported(module, name) => graph.symbol(module, &name),
        };
        graph.edge(from, to);
    }

    let mut tests = Vec::new();
    for module in 0..graph.modules.len() {
        for item in 0..graph.modules[module].pytest.items.len() {
            let test = &graph.modules[module].pytest.items[item];
            let keys: Vec<_> = std::iter::once(&test.symbol)
                .chain(&test.scopes)
                .map(|symbol| NodeKey::Symbol(module, symbol.clone()))
                .chain([NodeKey::Body(module)])
                .collect();
            let own: Vec<_> = keys.into_iter().map(|key| graph.node(key)).collect();
            tests.push(TestNode {
                module,
                item,
                node: own[0],
                own,
            });
        }
    }
    tests
}

impl Workspace {
    /// Select the pytest tests affected by `changed_files` (with absolute paths): tests that
    /// changed, and tests depending on changed code through imports, references and fixtures.
    pub fn affected_tests(&self, changed_files: &[ChangedFile]) -> AffectedTests {
        let mut graph = Graph::new(self, changed_files);
        let tests = add_tests(&mut graph);
        fastapi::add_api_edges(&mut graph);

        let mut seeds = Vec::new();
        for file in changed_files {
            match &file.changes {
                // A file touched without changing any lines was renamed or copied, which
                // changes how its imports and fixtures are resolved.
                Some(changes) if changes.added_lines.is_empty() && changes.removals.is_empty() => {
                    let file = ChangedFile {
                        path: file.path.clone(),
                        changes: None,
                    };
                    graph.changed_nodes(&file, &mut seeds);
                }
                _ => graph.changed_nodes(file, &mut seeds),
            }
        }
        if fastapi::route_table_changed(&graph, changed_files) {
            seeds.push(graph.node(NodeKey::RouteTable));
        }
        let taint = graph.taint(&seeds);
        let changed: HashSet<NodeId> = seeds.iter().copied().collect();

        // Per test, the nodes leading from it to a change, when it is affected.
        let follow = |taint: &Taint, from: NodeId| {
            let mut way = Vec::new();
            let mut node = from;
            while let Some(dependency) = taint.via[node] {
                way.push(dependency);
                node = dependency;
            }
            way
        };
        let mut ways: Vec<Option<Vec<NodeId>>> = vec![None; tests.len()];
        let candidates: Vec<usize> = (0..tests.len())
            .filter(|&test| taint.tainted[tests[test].node])
            .collect();
        if graph.has_methods(&taint) {
            // A change reaching a method only affects the tests that reach the class of the
            // method and an access of an attribute with its name.
            for candidates in candidates.chunks(ROOTS_AT_ONCE) {
                let roots: Vec<_> = candidates
                    .iter()
                    .map(|&test| vec![tests[test].node])
                    .collect();
                let reach = graph.reach(&roots);
                for (root, &test) in candidates.iter().enumerate() {
                    if !seeds.iter().any(|&seed| reach.has(seed, root)) {
                        continue;
                    }
                    let node = tests[test].node;
                    let within = graph.taint_within(&reach, root, &seeds, Some(node));
                    ways[test] = Some(follow(&within, node));
                }
            }
        } else {
            for test in candidates {
                ways[test] = Some(follow(&taint, tests[test].node));
            }
        }

        // Per file, the names of all tests and whether each is affected.
        let mut files: BTreeMap<&Path, Vec<(&TestItem, bool)>> = BTreeMap::new();
        let mut affected = Vec::new();
        for (test, way) in tests.iter().zip(&ways) {
            let module = &graph.modules[test.module];
            let item = &module.pytest.items[test.item];
            let is_affected = way.is_some();
            files
                .entry(&module.path)
                .or_default()
                .push((item, is_affected));
            // The tests of an affected class are affected themselves, so only list the class
            // when it has no tests but those it inherits.
            if !is_affected || item.class_with_tests == Some(true) {
                continue;
            }
            let is_changed = test.own.iter().any(|node| changed.contains(node));
            let mut trace: Vec<_> = way
                .iter()
                .flatten()
                .filter(|_| !is_changed)
                .map(|&node| graph.explain(node))
                .collect();
            // A method of a client class is followed both as the requests it sends and as
            // its code.
            trace.dedup();
            affected.push(AffectedTest {
                file: module.path.clone(),
                name: item.name.clone(),
                changed: is_changed,
                trace,
            });
        }
        affected.sort_by(|a, b| a.file.cmp(&b.file));

        let mut selectors = Vec::new();
        for (file, mut items) in files {
            // A class is affected as a whole when all of its tests are.
            for index in 0..items.len() {
                let (class, is_affected) = items[index];
                if is_affected || class.class_with_tests.is_none() {
                    continue;
                }
                let prefix = format!("{}::", class.name);
                let mut tests = items[index + 1..].iter().filter(|(item, _)| {
                    item.class_with_tests.is_none() && item.name.starts_with(&prefix)
                });
                let mut tests = tests.by_ref().peekable();
                items[index].1 =
                    tests.peek().is_some() && tests.all(|(_, is_affected)| *is_affected);
            }
            if items.iter().all(|(_, is_affected)| *is_affected) {
                selectors.push(TestSelector {
                    file: file.to_path_buf(),
                    name: None,
                });
                continue;
            }
            let mut selected_classes: Vec<String> = Vec::new();
            for (item, is_affected) in items {
                if !is_affected
                    || selected_classes
                        .iter()
                        .any(|class| item.name.starts_with(class))
                {
                    continue;
                }
                if item.class_with_tests.is_some() {
                    selected_classes.push(format!("{}::", item.name));
                }
                selectors.push(TestSelector {
                    file: file.to_path_buf(),
                    name: Some(item.name.clone()),
                });
            }
        }

        let changed_symbols: BTreeSet<_> = seeds
            .iter()
            .filter_map(|&seed| graph.describe(seed))
            .collect();

        AffectedTests {
            tests: affected,
            selectors,
            changed_symbols: changed_symbols.into_iter().collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use ruff_python_ast::PySourceType;
    use ruff_python_parser::parse_unchecked_source;

    use super::{Collection, PytestInfo};

    fn collect(source: &str) -> PytestInfo {
        let parsed = parse_unchecked_source(source, PySourceType::Python);
        PytestInfo::collect(&parsed.syntax().body, Some(&Collection::default()))
    }

    /// The collected tests and the fixtures each requests.
    fn items(info: &PytestInfo) -> Vec<(&str, Vec<&str>)> {
        info.items
            .iter()
            .map(|item| {
                (
                    item.name.as_str(),
                    item.requested.iter().map(String::as_str).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn collects_test_functions_and_their_fixtures() {
        let info = collect(
            r#"
import pytest

def helper(db): ...

def test_plain(): ...

async def test_parameters(db, /, client, *args, flag=True, cache, **kwargs): ...

@pytest.mark.usefixtures("clean", "seeded")
def test_marked(request):
    request.getfixturevalue("late")

@pytest.fixture
def test_data(): ...
"#,
        );
        assert_eq!(
            items(&info),
            [
                ("test_plain", vec![]),
                ("test_parameters", vec!["db", "client", "cache"]),
                ("test_marked", vec!["request", "clean", "seeded", "late"]),
            ]
        );
        assert_eq!(info.fixtures.keys().collect::<Vec<_>>(), ["test_data"]);
    }

    #[test]
    fn collects_test_classes() {
        let info = collect(
            r#"
import unittest
import pytest

class Helper:
    def test_ignored(self): ...

@pytest.mark.usefixtures("db")
class TestOuter:
    @pytest.fixture
    def local(self, tmp_path): ...

    def test_one(self, local): ...

    def helper(self, unused): ...

    class TestInner:
        pytestmark = pytest.mark.usefixtures("inner")

        def test_two(self): ...

class Legacy(unittest.TestCase):
    def test_three(self): ...

class TestEmpty(Legacy): ...
"#,
        );
        assert_eq!(
            items(&info),
            [
                ("TestOuter", vec!["db", "tmp_path"]),
                ("TestOuter::test_one", vec!["db", "tmp_path", "local"]),
                ("TestOuter::TestInner", vec!["db", "tmp_path", "inner"]),
                (
                    "TestOuter::TestInner::test_two",
                    vec!["db", "tmp_path", "inner"]
                ),
                ("Legacy", vec![]),
                ("Legacy::test_three", vec![]),
                ("TestEmpty", vec![]),
            ]
        );
        let test_two = &info.items[3];
        assert_eq!(
            test_two.scopes,
            ["TestOuter::<class>", "TestOuter::TestInner::<class>"]
        );
        let with_tests: Vec<_> = info
            .items
            .iter()
            .filter_map(|item| item.class_with_tests)
            .collect();
        assert_eq!(with_tests, [true, true, true, false]);
    }

    #[test]
    fn collects_fixtures_and_module_configuration() {
        let info = collect(
            r#"
import pytest
from pytest import fixture

pytest_plugins = ("plugins.one", "plugins.two")
pytestmark = [pytest.mark.slow, pytest.mark.usefixtures("everywhere")]

@fixture
def plain(): ...

@pytest.fixture(scope="session", autouse=True)
def always(plain): ...

@pytest.fixture(autouse=False)
def never(): ...

if True:
    @pytest.fixture
    def conditional(): ...

    def test_conditional(): ...
"#,
        );
        assert_eq!(info.plugins, ["plugins.one", "plugins.two"]);
        assert_eq!(info.usefixtures, ["everywhere"]);
        let mut fixtures: Vec<_> = info
            .fixtures
            .iter()
            .map(|(name, fixture)| (name.as_str(), fixture.autouse, fixture.requested.len()))
            .collect();
        fixtures.sort_unstable();
        assert_eq!(
            fixtures,
            [
                ("always", true, 1),
                ("conditional", false, 0),
                ("never", false, 0),
                ("plain", false, 0),
            ]
        );
        assert_eq!(items(&info), [("test_conditional", vec![])]);
    }

    #[test]
    fn reads_collection_settings() {
        let settings = super::Settings::from_pyproject(
            r#"
[tool.pytest.ini_options]
python_files = ["*/*/*_tests/*.py", "check_*.py"]
python_functions = "check_* test"
"#,
        )
        .unwrap();
        assert_eq!(settings.files.unwrap(), ["*/*/*_tests/*.py", "check_*.py"]);
        assert_eq!(settings.functions.unwrap(), ["check_*", "test"]);
        assert_eq!(settings.classes, None);
        assert!(super::Settings::from_pyproject("[project]\nname = 'x'\n").is_none());

        let values = super::ini_section(
            "[tool:other]\npython_files = no\n\n[pytest]\n# comment\npython_files =\n    test_*.py\n    *_spec.py\naddopts = -q\n[next]\npython_classes = No\n",
            "pytest",
        )
        .unwrap();
        assert_eq!(values["python_files"], " test_*.py *_spec.py");
        assert_eq!(values["addopts"], "-q");
        assert!(!values.contains_key("python_classes"));
    }

    #[test]
    fn matches_collection_settings() {
        let tests = Collection {
            files: vec!["*/*/*_tests/*.py".into(), "check_*.py".into()],
            classes: vec!["Test".into(), "*Suite".into()],
            functions: vec!["test".into(), "check_*".into()],
        };
        // Patterns with a directory match the end of the path, others the name of the file.
        assert!(tests.is_test_file("/repo/apps/api/api_tests/workspace.py".as_ref()));
        assert!(tests.is_test_file("/repo/apps/api/api_tests/auth/login.py".as_ref()));
        assert!(tests.is_test_file("/repo/anywhere/check_it.py".as_ref()));
        assert!(!tests.is_test_file("/repo/apps/api/src/workspace.py".as_ref()));
        assert!(!tests.is_test_file("/repo/apps/api/test_workspace.py".as_ref()));
        assert!(Collection::matches_name(&tests.classes, "TestOrders"));
        assert!(Collection::matches_name(&tests.classes, "OrderSuite"));
        assert!(!Collection::matches_name(&tests.classes, "Orders"));
        assert!(Collection::matches_name(&tests.functions, "check_order"));
        assert!(!Collection::matches_name(&tests.functions, "order_check"));
    }

    #[test]
    fn collects_fixtures_with_another_name_than_their_function() {
        let info = collect(
            r#"
import pytest

@pytest.fixture(name="client")
def signed_in(base_client): ...
"#,
        );
        assert!(info.is_fixture_of("client", "signed_in"));
        assert!(!info.is_fixture_of("signed_in", "signed_in"));
    }

    #[test]
    fn only_collects_tests_from_test_files() {
        let parsed = parse_unchecked_source(
            "import pytest\n\n@pytest.fixture\ndef db(): ...\n\ndef test_x(db): ...\n",
            PySourceType::Python,
        );
        let info = PytestInfo::collect(&parsed.syntax().body, None);
        assert!(info.items.is_empty());
        assert!(info.fixtures.contains_key("db"));
        let tests = Collection::default();
        assert!(tests.is_test_file("/tests/test_a.py".as_ref()));
        assert!(tests.is_test_file("/tests/a_test.py".as_ref()));
        assert!(!tests.is_test_file("/tests/conftest.py".as_ref()));
        assert!(!tests.is_test_file("/tests/testing.py".as_ref()));
        assert!(!tests.is_test_file("/tests/test_a.pyi".as_ref()));
    }
}
