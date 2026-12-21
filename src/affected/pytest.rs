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

use super::imports::{Graph, ModuleId, NodeId, NodeKey};
use super::{ChangedFile, Workspace, fastapi};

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
    /// The fixtures requested by the fixture.
    requested: Vec<String>,
    autouse: bool,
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

/// Whether pytest collects tests from `path` with its default `python_files`.
pub(super) fn is_test_file(path: &Path) -> bool {
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return false;
    };
    path.extension().is_some_and(|extension| extension == "py")
        && (stem.starts_with("test_") || stem.ends_with("_test"))
}

/// Whether pytest collects `function` as a test with its default `python_functions`.
pub(super) fn is_test_function(function: &StmtFunctionDef) -> bool {
    function.name.as_str().starts_with("test") && fixture_autouse(function).is_none()
}

/// Whether pytest collects tests from `class`: by its default `python_classes`, or because it
/// looks like a `unittest.TestCase`.
pub(super) fn is_test_class(class: &StmtClassDef) -> bool {
    class.name.as_str().starts_with("Test")
        || class.arguments.as_ref().is_some_and(|arguments| {
            arguments
                .args
                .iter()
                .any(|base| callee_name(base).is_some_and(|name| name.ends_with("TestCase")))
        })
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

/// The fixtures requested by a test or fixture function: its parameters, `usefixtures` marks
/// and `request.getfixturevalue("name")` calls.
fn requested_fixtures(function: &StmtFunctionDef) -> Vec<String> {
    let parameters = &function.parameters;
    let mut requested: Vec<String> = parameters
        .posonlyargs
        .iter()
        .chain(&parameters.args)
        .chain(&parameters.kwonlyargs)
        // Parameters with defaults are not filled in with fixtures.
        .filter(|parameter| parameter.default.is_none())
        .map(|parameter| parameter.parameter.name.as_str())
        .filter(|name| !matches!(*name, "self" | "cls"))
        .map(str::to_string)
        .collect();
    for decorator in &function.decorator_list {
        requested.extend(usefixtures(&decorator.expression));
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

/// The fixture defined by `function`, if any.
fn fixture(function: &StmtFunctionDef) -> Option<Fixture> {
    let autouse = fixture_autouse(function)?;
    Some(Fixture {
        requested: requested_fixtures(function),
        autouse,
    })
}

impl PytestInfo {
    pub(super) fn collect(body: &[Stmt], is_test_file: bool) -> Self {
        let mut info = Self::default();
        info.collect_module(body, is_test_file);
        info
    }

    fn collect_module(&mut self, body: &[Stmt], is_test_file: bool) {
        for stmt in body {
            match stmt {
                Stmt::FunctionDef(function) => {
                    let name = function.name.id.to_string();
                    if let Some(fixture) = fixture(function) {
                        self.fixtures.insert(name, fixture);
                    } else if is_test_file && is_test_function(function) {
                        self.items.push(TestItem {
                            symbol: name.clone(),
                            name,
                            scopes: Vec::new(),
                            requested: requested_fixtures(function),
                            class_with_tests: None,
                        });
                    }
                }
                Stmt::ClassDef(class) if is_test_file && is_test_class(class) => {
                    self.collect_class(class, class.name.id.to_string(), &[], &[]);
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
                    self.collect_module(&if_stmt.body, is_test_file);
                    for clause in &if_stmt.elif_else_clauses {
                        self.collect_module(&clause.body, is_test_file);
                    }
                }
                Stmt::Try(try_stmt) => {
                    self.collect_module(&try_stmt.body, is_test_file);
                    for handler in &try_stmt.handlers {
                        let ruff_python_ast::ExceptHandler::ExceptHandler(handler) = handler;
                        self.collect_module(&handler.body, is_test_file);
                    }
                    self.collect_module(&try_stmt.orelse, is_test_file);
                    self.collect_module(&try_stmt.finalbody, is_test_file);
                }
                Stmt::With(with) => self.collect_module(&with.body, is_test_file),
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
                    Some(fixture) => requested.extend(fixture.requested),
                    None => has_tests |= is_test_function(function),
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
                Stmt::FunctionDef(function) if is_test_function(function) => {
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
                Stmt::ClassDef(nested) if is_test_class(nested) => {
                    let nested_name = format!("{name}::{}", nested.name.id);
                    self.collect_class(nested, nested_name, &scopes, &requested);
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
            if let Some(fixture) = graph.modules[module].pytest.fixtures.get(name) {
                for requested in &fixture.requested {
                    // A fixture requesting its own name overrides the one further up.
                    let from = if requested == name { index + 1 } else { 0 };
                    self.request(requested, from);
                }
                return;
            }
            // Names that are bound but not defined as fixtures here may be imported fixtures,
            // or unrelated; keep looking to be safe.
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
/// imported into those modules are followed to their definitions, and fixtures of the plugins
/// they load are used when nothing else is found.
pub(super) fn fixture_definitions(
    graph: &Graph,
    chain: &[ModuleId],
    name: &str,
    from: usize,
) -> Vec<(ModuleId, String)> {
    let fixtures_of = |module: ModuleId| -> Vec<(ModuleId, String)> {
        graph
            .definitions(module, name, &[])
            .into_iter()
            .filter(|(module, name)| graph.modules[*module].pytest.fixtures.contains_key(name))
            .collect()
    };
    for &module in chain.iter().skip(from) {
        let fixtures = fixtures_of(module);
        if !fixtures.is_empty() {
            return fixtures;
        }
    }
    chain
        .iter()
        .flat_map(|&module| {
            let member = graph.modules[module].member;
            graph.modules[module]
                .pytest
                .plugins
                .iter()
                .flat_map(move |plugin| graph.candidates(plugin, member))
        })
        .flat_map(fixtures_of)
        .collect()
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
    let mut edges: Vec<(NodeKey, Target)> = Vec::new();

    let graph = &*graph_mut;
    for module in 0..graph.modules.len() {
        let info = &graph.modules[module].pytest;
        let member = graph.modules[module].member;

        // Fixtures depend on the fixtures of their own module they request. Fixtures found
        // elsewhere depend on where the test requesting them is, and are added per test.
        for (name, fixture) in &info.fixtures {
            for requested in &fixture.requested {
                if requested != name && graph.bound[module].contains(requested) {
                    edges.push((
                        NodeKey::Symbol(module, name.clone()),
                        Target::Node(NodeKey::Symbol(module, requested.clone())),
                    ));
                }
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

        // Per file, the names of all tests and whether each is affected.
        let mut files: BTreeMap<&Path, Vec<(&TestItem, bool)>> = BTreeMap::new();
        let mut affected = Vec::new();
        for test in &tests {
            let module = &graph.modules[test.module];
            let item = &module.pytest.items[test.item];
            let is_affected = taint.tainted[test.node];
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
            let mut trace = Vec::new();
            let mut node = test.node;
            while let Some(dependency) = taint.via[node]
                && !is_changed
            {
                trace.extend(graph.describe(dependency));
                node = dependency;
            }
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

    use super::PytestInfo;

    fn collect(source: &str) -> PytestInfo {
        let parsed = parse_unchecked_source(source, PySourceType::Python);
        PytestInfo::collect(&parsed.syntax().body, true)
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
    fn only_collects_tests_from_test_files() {
        let parsed = parse_unchecked_source(
            "import pytest\n\n@pytest.fixture\ndef db(): ...\n\ndef test_x(db): ...\n",
            PySourceType::Python,
        );
        let info = PytestInfo::collect(&parsed.syntax().body, false);
        assert!(info.items.is_empty());
        assert!(info.fixtures.contains_key("db"));
        assert!(super::is_test_file("tests/test_a.py".as_ref()));
        assert!(super::is_test_file("tests/a_test.py".as_ref()));
        assert!(!super::is_test_file("tests/conftest.py".as_ref()));
        assert!(!super::is_test_file("tests/testing.py".as_ref()));
        assert!(!super::is_test_file("tests/test_a.pyi".as_ref()));
    }
}
