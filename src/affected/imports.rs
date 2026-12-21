//! Trace affected packages through the imports and symbol references of their Python code.
//!
//! Every module in the workspace is split into top-level statements. Each statement either binds
//! names (`def`, `class`, assignments, imports), which become *symbols* of the module, or runs
//! for its side effects, which become part of the module's *body*. A symbol depends on the names
//! its statement references: other symbols of the same module, or the symbols and modules it
//! imports. Importing anything from a module also depends on the module's body, as importing
//! runs it.
//!
//! The statements touched by a diff mark their symbols as changed. A package is affected when any
//! symbol or body reachable from its own modules is changed.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{Expr, ExprContext, PySourceType, Stmt, StmtClassDef};
use ruff_python_parser::parse_unchecked_source;
use ruff_source_file::LineIndex;
use ruff_text_size::{Ranged, TextRange, TextSize};

use super::pytest::{self, PytestInfo};
use super::{AffectedPackage, AffectedPackages, ChangedFile, FileChanges, Workspace};

pub(super) type ModuleId = usize;
pub(super) type NodeId = usize;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum NodeKey {
    /// A name bound at the top level of a module. The tests of a test class are symbols of
    /// their own, named like `TestClass::test_method`.
    Symbol(ModuleId, String),
    /// The top-level statements of a module that bind no names.
    Body(ModuleId),
    /// Everything in a module, as used by `import module` and `from module import *`.
    Whole(ModuleId),
    /// Everything that runs when a module is imported: its body and, in turn, the modules it
    /// imports at the top level.
    Import(ModuleId),
    /// What every test in a module depends on without referencing it: importing the module
    /// and its `conftest.py` files, their hooks and autouse fixtures.
    TestSetup(ModuleId),
}

/// Something a top-level statement depends on.
#[derive(Clone, Debug)]
enum Dependency {
    /// A name referenced by the statement, resolved within its module.
    Name(String),
    /// `import module`
    Module(String),
    /// `from module import name`
    Symbol(String, String),
    /// `from module import *`
    Star(String),
}

/// A top-level statement, or the header of a top-level compound statement.
#[derive(Debug)]
struct Unit {
    first_line: u32,
    last_line: u32,
    /// The names bound by the statement and what each depends on. Empty for statements that
    /// are part of the module body.
    bindings: Vec<(String, Vec<Dependency>)>,
    /// What the statement depends on when it binds no names.
    body_dependencies: Vec<Dependency>,
    /// The modules imported by the statement when it is an import.
    imports: Vec<String>,
}

impl Unit {
    fn contains(&self, line: u32) -> bool {
        self.first_line <= line && line <= self.last_line
    }

    fn len(&self) -> u32 {
        self.last_line - self.first_line
    }
}

#[derive(Debug)]
pub(super) struct Module {
    pub(super) name: String,
    pub(super) member: usize,
    pub(super) path: PathBuf,
    is_package: bool,
    /// Top-level statements; empty for modules deleted by the diff.
    units: Vec<Unit>,
    /// The tests and fixtures defined by the module.
    pub(super) pytest: PytestInfo,
}

/// Collects the names loaded by an AST node, and the imports nested inside it.
struct NameCollector<'a> {
    module: &'a str,
    is_package: bool,
    names: BTreeSet<String>,
    imports: Vec<Dependency>,
}

impl<'ast> Visitor<'ast> for NameCollector<'_> {
    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        match stmt {
            // Imports inside functions and classes bind local names, so what they import is a
            // dependency of the enclosing statement.
            Stmt::Import(import) => {
                for alias in &import.names {
                    self.imports
                        .push(Dependency::Module(alias.name.id.to_string()));
                }
            }
            Stmt::ImportFrom(import) => {
                let Some(module) = resolve_from_module(
                    self.module,
                    self.is_package,
                    import.level,
                    import.module.as_ref().map(|module| module.id.as_str()),
                ) else {
                    return;
                };
                for alias in &import.names {
                    let name = alias.name.id.to_string();
                    self.imports.push(if name == "*" {
                        Dependency::Star(module.clone())
                    } else {
                        Dependency::Symbol(module.clone(), name)
                    });
                }
            }
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        if let Expr::Name(name) = expr
            && name.ctx == ExprContext::Load
        {
            self.names.insert(name.id.to_string());
        }
        visitor::walk_expr(self, expr);
    }
}

impl NameCollector<'_> {
    fn into_dependencies(self) -> Vec<Dependency> {
        self.names
            .into_iter()
            .map(Dependency::Name)
            .chain(self.imports)
            .collect()
    }
}

/// Resolve the module of a `from ... import` statement in `importer` to an absolute module name.
fn resolve_from_module(
    importer: &str,
    importer_is_package: bool,
    level: u32,
    module: Option<&str>,
) -> Option<String> {
    if level == 0 {
        return module.map(str::to_string);
    }
    let mut base: Vec<&str> = importer.split('.').collect();
    if !importer_is_package {
        base.pop();
    }
    for _ in 1..level {
        base.pop()?;
    }
    if let Some(module) = module {
        base.push(module);
    }
    (!base.is_empty()).then(|| base.join("."))
}

/// The top-level names an assignment target binds or mutates, e.g. `x` in `x.y[0] = 1`.
fn target_names(target: &Expr, names: &mut Vec<String>) {
    match target {
        Expr::Name(name) => names.push(name.id.to_string()),
        Expr::Tuple(tuple) => tuple.elts.iter().for_each(|elt| target_names(elt, names)),
        Expr::List(list) => list.elts.iter().for_each(|elt| target_names(elt, names)),
        Expr::Starred(starred) => target_names(&starred.value, names),
        Expr::Attribute(attribute) => target_names(&attribute.value, names),
        Expr::Subscript(subscript) => target_names(&subscript.value, names),
        _ => {}
    }
}

/// Splits a module's source into [`Unit`]s.
struct UnitExtractor<'a> {
    module: &'a str,
    is_package: bool,
    /// Whether pytest collects tests from the module, which splits its test classes into a
    /// symbol per test.
    is_test_file: bool,
    source: &'a str,
    line_index: LineIndex,
    units: Vec<Unit>,
}

impl<'a> UnitExtractor<'a> {
    fn extract(
        module: &'a str,
        is_package: bool,
        is_test_file: bool,
        source: &'a str,
        body: &[Stmt],
    ) -> Vec<Unit> {
        let mut extractor = Self {
            module,
            is_package,
            is_test_file,
            source,
            line_index: LineIndex::from_source_text(source),
            units: Vec::new(),
        };
        extractor.collect_all(body);
        extractor.units
    }

    fn collector(&self) -> NameCollector<'a> {
        NameCollector {
            module: self.module,
            is_package: self.is_package,
            names: BTreeSet::new(),
            imports: Vec::new(),
        }
    }

    fn stmt_dependencies(&self, stmt: &Stmt) -> Vec<Dependency> {
        let mut collector = self.collector();
        collector.visit_stmt(stmt);
        collector.into_dependencies()
    }

    fn exprs_dependencies<'e>(&self, exprs: impl IntoIterator<Item = &'e Expr>) -> Vec<Dependency> {
        let mut collector = self.collector();
        for expr in exprs {
            collector.visit_expr(expr);
        }
        collector.into_dependencies()
    }

    fn line(&self, offset: TextSize) -> u32 {
        u32::try_from(self.line_index.line_index(offset).get()).unwrap_or(u32::MAX)
    }

    fn push(
        &mut self,
        range: TextRange,
        bindings: Vec<(String, Vec<Dependency>)>,
        body_dependencies: Vec<Dependency>,
    ) {
        // The end offset is exclusive; step back so a range ending a line maps to that line.
        let end = if range.end() > range.start() {
            range.end() - TextSize::from(1)
        } else {
            range.end()
        };
        let end = end.min(TextSize::try_from(self.source.len()).unwrap_or(TextSize::from(0)));
        self.units.push(Unit {
            first_line: self.line(range.start()),
            last_line: self.line(end),
            bindings,
            body_dependencies,
            imports: Vec::new(),
        });
    }

    /// Record the modules imported by the units pushed since there were `first` of them.
    fn set_imports(&mut self, first: usize, imports: &[String]) {
        for unit in &mut self.units[first..] {
            unit.imports = imports.to_vec();
        }
    }

    fn push_bindings(&mut self, stmt: &Stmt, targets: &[&Expr]) {
        let mut names = Vec::new();
        for target in targets {
            target_names(target, &mut names);
        }
        let dependencies = self.stmt_dependencies(stmt);
        if names.is_empty() {
            self.push(stmt.range(), Vec::new(), dependencies);
        } else {
            let bindings = names
                .into_iter()
                .map(|name| (name, dependencies.clone()))
                .collect();
            self.push(stmt.range(), bindings, Vec::new());
        }
    }

    /// Split a test class into a unit per test, so that a change to one test does not change
    /// the others. `name` is the symbol of the class: its name, prefixed with the names of the
    /// test classes it is nested in.
    ///
    /// The class binds two symbols: `name`, which depends on everything in the class, and the
    /// class scope, which covers the code shared by its tests (decorators, bases and all
    /// statements that are not tests).
    fn collect_test_class(&mut self, class: &StmtClassDef, name: String) {
        let mut shared = self.collector();
        for decorator in &class.decorator_list {
            shared.visit_decorator(decorator);
        }
        if let Some(arguments) = &class.arguments {
            shared.visit_arguments(arguments);
        }
        let mut class_dependencies = Vec::new();
        for stmt in &class.body {
            match stmt {
                Stmt::FunctionDef(function) if pytest::is_test_function(function) => {
                    let test = format!("{name}::{}", function.name.id);
                    let dependencies = self.stmt_dependencies(stmt);
                    self.push(stmt.range(), vec![(test.clone(), dependencies)], Vec::new());
                    class_dependencies.push(Dependency::Name(test));
                }
                Stmt::ClassDef(nested) if pytest::is_test_class(nested) => {
                    let nested_name = format!("{name}::{}", nested.name.id);
                    self.collect_test_class(nested, nested_name.clone());
                    class_dependencies.push(Dependency::Name(nested_name));
                }
                _ => shared.visit_stmt(stmt),
            }
        }
        let scope = pytest::class_scope(&name);
        class_dependencies.push(Dependency::Name(scope.clone()));
        self.push(
            class.range(),
            vec![
                (name, class_dependencies),
                (scope, shared.into_dependencies()),
            ],
            Vec::new(),
        );
    }

    fn collect(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::FunctionDef(function) => {
                let dependencies = self.stmt_dependencies(stmt);
                self.push(
                    stmt.range(),
                    vec![(function.name.id.to_string(), dependencies)],
                    Vec::new(),
                );
            }
            Stmt::ClassDef(class) if self.is_test_file && pytest::is_test_class(class) => {
                self.collect_test_class(class, class.name.id.to_string());
            }
            Stmt::ClassDef(class) => {
                let dependencies = self.stmt_dependencies(stmt);
                self.push(
                    stmt.range(),
                    vec![(class.name.id.to_string(), dependencies)],
                    Vec::new(),
                );
            }
            Stmt::Assign(assign) => {
                let targets: Vec<_> = assign.targets.iter().collect();
                self.push_bindings(stmt, &targets);
            }
            Stmt::AugAssign(assign) => self.push_bindings(stmt, &[&assign.target]),
            Stmt::AnnAssign(assign) => self.push_bindings(stmt, &[&assign.target]),
            Stmt::TypeAlias(alias) => self.push_bindings(stmt, &[&alias.name]),
            Stmt::Delete(delete) => {
                let targets: Vec<_> = delete.targets.iter().collect();
                self.push_bindings(stmt, &targets);
            }
            Stmt::Import(import) => {
                let mut imports = Vec::new();
                let bindings = import
                    .names
                    .iter()
                    .map(|alias| {
                        let module = alias.name.id.to_string();
                        let name = match &alias.asname {
                            Some(asname) => asname.id.to_string(),
                            None => module.split('.').next().unwrap_or(&module).to_string(),
                        };
                        imports.push(module.clone());
                        (name, vec![Dependency::Module(module)])
                    })
                    .collect();
                let first = self.units.len();
                self.push(stmt.range(), bindings, Vec::new());
                self.set_imports(first, &imports);
            }
            Stmt::ImportFrom(import) => {
                let Some(module) = resolve_from_module(
                    self.module,
                    self.is_package,
                    import.level,
                    import.module.as_ref().map(|module| module.id.as_str()),
                ) else {
                    return;
                };
                let mut bindings = Vec::new();
                let mut body_dependencies = Vec::new();
                // `from package import name` may import the submodule `package.name`.
                let mut imports = vec![module.clone()];
                for alias in &import.names {
                    let name = alias.name.id.to_string();
                    imports.push(format!("{module}.{name}"));
                    if name == "*" {
                        body_dependencies.push(Dependency::Star(module.clone()));
                    } else {
                        let bound = alias
                            .asname
                            .as_ref()
                            .map_or_else(|| name.clone(), |asname| asname.id.to_string());
                        bindings.push((bound, vec![Dependency::Symbol(module.clone(), name)]));
                    }
                }
                let first = self.units.len();
                if !bindings.is_empty() {
                    self.push(stmt.range(), bindings, Vec::new());
                }
                if !body_dependencies.is_empty() {
                    self.push(stmt.range(), Vec::new(), body_dependencies);
                }
                self.set_imports(first, &imports);
            }
            // For compound statements, the header becomes a unit spanning the whole statement and
            // the nested statements become units of their own. A changed line maps to the
            // smallest unit containing it.
            Stmt::If(if_stmt) => {
                let tests = std::iter::once(&*if_stmt.test).chain(
                    if_stmt
                        .elif_else_clauses
                        .iter()
                        .filter_map(|clause| clause.test.as_ref()),
                );
                self.push(stmt.range(), Vec::new(), self.exprs_dependencies(tests));
                self.collect_all(&if_stmt.body);
                for clause in &if_stmt.elif_else_clauses {
                    self.collect_all(&clause.body);
                }
            }
            Stmt::For(for_stmt) => {
                let mut names = Vec::new();
                target_names(&for_stmt.target, &mut names);
                let dependencies = self.exprs_dependencies([&*for_stmt.iter]);
                let bindings = names
                    .into_iter()
                    .map(|name| (name, dependencies.clone()))
                    .collect();
                self.push(stmt.range(), bindings, dependencies);
                self.collect_all(&for_stmt.body);
                self.collect_all(&for_stmt.orelse);
            }
            Stmt::While(while_stmt) => {
                self.push(
                    stmt.range(),
                    Vec::new(),
                    self.exprs_dependencies([&*while_stmt.test]),
                );
                self.collect_all(&while_stmt.body);
                self.collect_all(&while_stmt.orelse);
            }
            Stmt::With(with) => {
                let mut names = Vec::new();
                for item in &with.items {
                    if let Some(vars) = &item.optional_vars {
                        target_names(vars, &mut names);
                    }
                }
                let dependencies =
                    self.exprs_dependencies(with.items.iter().map(|item| &item.context_expr));
                let bindings = names
                    .into_iter()
                    .map(|name| (name, dependencies.clone()))
                    .collect();
                self.push(stmt.range(), bindings, dependencies);
                self.collect_all(&with.body);
            }
            Stmt::Try(try_stmt) => {
                let handler_types = try_stmt.handlers.iter().filter_map(|handler| {
                    let ruff_python_ast::ExceptHandler::ExceptHandler(handler) = handler;
                    handler.type_.as_deref()
                });
                self.push(
                    stmt.range(),
                    Vec::new(),
                    self.exprs_dependencies(handler_types),
                );
                self.collect_all(&try_stmt.body);
                for handler in &try_stmt.handlers {
                    let ruff_python_ast::ExceptHandler::ExceptHandler(handler) = handler;
                    self.collect_all(&handler.body);
                }
                self.collect_all(&try_stmt.orelse);
                self.collect_all(&try_stmt.finalbody);
            }
            Stmt::Match(match_stmt) => {
                let guards = match_stmt
                    .cases
                    .iter()
                    .filter_map(|case| case.guard.as_deref());
                self.push(
                    stmt.range(),
                    Vec::new(),
                    self.exprs_dependencies(std::iter::once(&*match_stmt.subject).chain(guards)),
                );
                for case in &match_stmt.cases {
                    self.collect_all(&case.body);
                }
            }
            _ => self.push(stmt.range(), Vec::new(), self.stmt_dependencies(stmt)),
        }
    }

    fn collect_all(&mut self, body: &[Stmt]) {
        for stmt in body {
            self.collect(stmt);
        }
    }
}

/// The module name of a file, e.g. `core.utils` for `<member>/src/core/utils.py`, and whether
/// it is a package (`__init__`).
fn module_name(member_path: &Path, path: &Path) -> Option<(String, bool)> {
    let source_root = member_path.join("src");
    let relative = path
        .strip_prefix(&source_root)
        .or_else(|_| path.strip_prefix(member_path))
        .ok()?;
    let mut parts: Vec<String> = relative
        .with_extension("")
        .components()
        .map(|component| component.as_os_str().to_str().map(str::to_string))
        .collect::<Option<_>>()?;
    let is_package = parts.last().is_some_and(|last| last == "__init__");
    if is_package {
        parts.pop();
    }
    (!parts.is_empty()).then(|| (parts.join("."), is_package))
}

/// Other names `path` can be imported by: the path from the first parent directory that is not
/// a package, which is the directory pytest and `python path/to/script.py` add to `sys.path`.
fn module_alias(member_path: &Path, path: &Path) -> Option<String> {
    let mut parts = Vec::new();
    let stem = path.file_stem()?.to_str()?;
    if stem != "__init__" {
        parts.push(stem);
    }
    let mut directory = path.parent()?;
    while directory != member_path
        && (directory.join("__init__.py").is_file() || directory.join("__init__.pyi").is_file())
    {
        parts.push(directory.file_name()?.to_str()?);
        directory = directory.parent()?;
    }
    parts.reverse();
    (!parts.is_empty()).then(|| parts.join("."))
}

fn is_python_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("py" | "pyi")
    )
}

/// The dependency graph between the symbols and bodies of all modules in the workspace.
pub(super) struct Graph<'a> {
    pub(super) workspace: &'a Workspace,
    pub(super) modules: Vec<Module>,
    modules_by_name: HashMap<String, Vec<ModuleId>>,
    pub(super) modules_by_path: HashMap<PathBuf, ModuleId>,
    /// Names bound at the top level of each module.
    pub(super) bound: Vec<HashSet<String>>,
    /// Modules star-imported by each module.
    pub(super) stars: Vec<Vec<String>>,
    ids: HashMap<NodeKey, NodeId>,
    keys: Vec<NodeKey>,
    /// `dependencies[node]` lists the nodes `node` depends on.
    dependencies: Vec<Vec<NodeId>>,
}

/// The nodes reached by a change.
pub(super) struct Taint {
    pub(super) tainted: Vec<bool>,
    /// The dependency each tainted node was first reached through; `None` for changed nodes.
    pub(super) via: Vec<Option<NodeId>>,
}

impl<'a> Graph<'a> {
    pub(super) fn new(workspace: &'a Workspace, changed_files: &[ChangedFile]) -> Self {
        let mut graph = Self {
            workspace,
            modules: Vec::new(),
            modules_by_name: HashMap::new(),
            modules_by_path: HashMap::new(),
            bound: Vec::new(),
            stars: Vec::new(),
            ids: HashMap::new(),
            keys: Vec::new(),
            dependencies: Vec::new(),
        };

        for (member_index, member) in workspace.members.iter().enumerate() {
            for entry in ignore::WalkBuilder::new(&member.path).build().flatten() {
                let path = entry.path();
                if entry.file_type().is_some_and(|kind| kind.is_file())
                    && is_python_file(path)
                    && workspace.owner(path) == Some(member_index)
                {
                    graph.add_module(member_index, path);
                }
            }
        }
        // Deleted and renamed-away modules no longer exist on disk, but code importing them is
        // still affected.
        for file in changed_files {
            if is_python_file(&file.path)
                && !file.path.exists()
                && let Some(member) = workspace.owner(&file.path)
            {
                graph.add_module(member, &file.path);
            }
        }

        graph.build_edges();
        graph
    }

    fn add_module(&mut self, member: usize, path: &Path) {
        if self.modules_by_path.contains_key(path) {
            return;
        }
        let Some((name, is_package)) = module_name(&self.workspace.members[member].path, path)
        else {
            return;
        };
        let is_test_file = pytest::is_test_file(path);
        let (units, pytest) = std::fs::read_to_string(path)
            .map(|source| {
                let parsed = parse_unchecked_source(&source, PySourceType::from(path));
                let body = &parsed.syntax().body;
                (
                    UnitExtractor::extract(&name, is_package, is_test_file, &source, body),
                    PytestInfo::collect(body, is_test_file),
                )
            })
            .unwrap_or_default();
        let id = self.modules.len();
        self.bound.push(
            units
                .iter()
                .flat_map(|unit| unit.bindings.iter().map(|(name, _)| name.clone()))
                .collect(),
        );
        self.stars.push(
            units
                .iter()
                .flat_map(|unit| &unit.body_dependencies)
                .filter_map(|dependency| match dependency {
                    Dependency::Star(module) => Some(module.clone()),
                    _ => None,
                })
                .collect(),
        );
        let alias =
            module_alias(&self.workspace.members[member].path, path).filter(|alias| *alias != name);
        for name in std::iter::once(name.clone()).chain(alias) {
            self.modules_by_name.entry(name).or_default().push(id);
        }
        self.modules_by_path.insert(path.to_path_buf(), id);
        self.modules.push(Module {
            name,
            member,
            path: path.to_path_buf(),
            is_package,
            units,
            pytest,
        });
    }

    pub(super) fn node(&mut self, key: NodeKey) -> NodeId {
        if let Some(&id) = self.ids.get(&key) {
            return id;
        }
        let id = self.keys.len();
        self.ids.insert(key.clone(), id);
        self.keys.push(key);
        self.dependencies.push(Vec::new());
        id
    }

    pub(super) fn edge(&mut self, from: NodeId, to: NodeId) {
        if from != to {
            self.dependencies[from].push(to);
        }
    }

    /// Modules named `name`, preferring those in the importing member.
    pub(super) fn candidates(&self, name: &str, member: usize) -> Vec<ModuleId> {
        let Some(modules) = self.modules_by_name.get(name) else {
            return Vec::new();
        };
        let local: Vec<_> = modules
            .iter()
            .copied()
            .filter(|&module| self.modules[module].member == member)
            .collect();
        if local.is_empty() {
            modules.clone()
        } else {
            local
        }
    }

    fn build_edges(&mut self) {
        for module in 0..self.modules.len() {
            let member = self.modules[module].member;
            let body = self.node(NodeKey::Body(module));
            let whole = self.node(NodeKey::Whole(module));
            self.edge(whole, body);

            // Importing a module runs its parent packages first.
            if let Some((parent, _)) = self.modules[module].name.rsplit_once('.') {
                for parent in self.candidates(parent, member) {
                    let parent_body = self.node(NodeKey::Body(parent));
                    self.edge(body, parent_body);
                }
            }

            let mut bound: Vec<_> = self.bound[module].iter().cloned().collect();
            bound.sort_unstable();
            for name in bound {
                let symbol = self.node(NodeKey::Symbol(module, name));
                self.edge(whole, symbol);
            }

            let units = std::mem::take(&mut self.modules[module].units);
            for unit in &units {
                for (name, dependencies) in &unit.bindings {
                    let from = self.node(NodeKey::Symbol(module, name.clone()));
                    self.add_dependencies(module, from, dependencies);
                }
                if !unit.body_dependencies.is_empty() {
                    self.add_dependencies(module, body, &unit.body_dependencies);
                }
            }
            self.modules[module].units = units;
        }
    }

    fn add_dependencies(&mut self, module: ModuleId, from: NodeId, dependencies: &[Dependency]) {
        let member = self.modules[module].member;
        for dependency in dependencies {
            match dependency {
                Dependency::Name(name) => {
                    if self.bound[module].contains(name) {
                        let to = self.node(NodeKey::Symbol(module, name.clone()));
                        self.edge(from, to);
                    } else {
                        // Names not bound in the module may come from a star import.
                        for star in self.stars[module].clone() {
                            for target in self.candidates(&star, member) {
                                let to = self.node(NodeKey::Whole(target));
                                self.edge(from, to);
                            }
                        }
                    }
                }
                Dependency::Module(name) | Dependency::Star(name) => {
                    for target in self.candidates(name, member) {
                        let to = self.node(NodeKey::Whole(target));
                        self.edge(from, to);
                    }
                }
                Dependency::Symbol(module_name, name) => {
                    let submodules = self.candidates(&format!("{module_name}.{name}"), member);
                    for target in self.candidates(module_name, member) {
                        let to = self.node(NodeKey::Body(target));
                        self.edge(from, to);
                        if submodules.is_empty() {
                            let to = self.symbol(target, name);
                            self.edge(from, to);
                        }
                    }
                    for submodule in submodules {
                        let to = self.node(NodeKey::Whole(submodule));
                        self.edge(from, to);
                    }
                }
            }
        }
    }

    /// The node for symbol `name` of `module`, resolving names the module does not bind itself.
    pub(super) fn symbol(&mut self, module: ModuleId, name: &str) -> NodeId {
        let key = NodeKey::Symbol(module, name.to_string());
        if self.ids.contains_key(&key) || self.bound[module].contains(name) {
            return self.node(key);
        }
        let symbol = self.node(key);
        let member = self.modules[module].member;
        for star in self.stars[module].clone() {
            for target in self.candidates(&star, member) {
                let to = self.node(NodeKey::Whole(target));
                self.edge(symbol, to);
            }
        }
        if self.bound[module].contains("__getattr__") {
            let to = self.node(NodeKey::Symbol(module, "__getattr__".to_string()));
            self.edge(symbol, to);
        }
        symbol
    }

    /// Add an [`NodeKey::Import`] node for every module.
    pub(super) fn add_import_edges(&mut self) {
        for module in 0..self.modules.len() {
            let member = self.modules[module].member;
            let name = &self.modules[module].name;
            // Importing a module imports its parent packages first.
            let mut imported: BTreeSet<&str> = name
                .rsplit_once('.')
                .map(|(parent, _)| parent)
                .into_iter()
                .collect();
            for unit in &self.modules[module].units {
                imported.extend(unit.imports.iter().map(String::as_str));
            }
            let targets: Vec<_> = imported
                .into_iter()
                .flat_map(|name| self.candidates(name, member))
                .collect();

            let import = self.node(NodeKey::Import(module));
            let body = self.node(NodeKey::Body(module));
            self.edge(import, body);
            for target in targets {
                let to = self.node(NodeKey::Import(target));
                self.edge(import, to);
            }
        }
    }

    /// The nodes changed by the edits in `file`.
    pub(super) fn changed_nodes(&mut self, file: &ChangedFile, seeds: &mut Vec<NodeId>) {
        let Some(member) = self.workspace.owner(&file.path) else {
            return;
        };
        if file.path == self.workspace.members[member].path.join("pyproject.toml") {
            // A package's dependencies may change the behavior of all of its modules.
            for module in 0..self.modules.len() {
                if self.modules[module].member == member {
                    seeds.push(self.node(NodeKey::Body(module)));
                }
            }
            return;
        }
        let Some(&module) = self.modules_by_path.get(&file.path) else {
            return;
        };
        match &file.changes {
            Some(changes) if file.path.exists() => {
                self.changed_units(module, &file.path, changes, seeds);
            }
            _ => seeds.push(self.node(NodeKey::Body(module))),
        }
    }

    fn changed_units(
        &mut self,
        module: ModuleId,
        path: &Path,
        changes: &FileChanges,
        seeds: &mut Vec<NodeId>,
    ) {
        let units = std::mem::take(&mut self.modules[module].units);
        let smallest = |predicate: &dyn Fn(&Unit) -> bool| {
            units
                .iter()
                .filter(|unit| predicate(unit))
                .min_by_key(|unit| unit.len())
        };

        let mut changed: Vec<&Unit> = Vec::new();
        let mut removed_units = Vec::new();
        for &line in &changes.added_lines {
            changed.extend(smallest(&|unit| unit.contains(line)));
        }
        for removal in &changes.removals {
            let before = removal.before_line;
            // Lines removed inside a statement change that statement.
            if let Some(unit) =
                smallest(&|unit| unit.contains(before.saturating_sub(1)) && unit.contains(before))
            {
                changed.push(unit);
                continue;
            }
            let first_line = removal.text.lines().find(|line| !line.trim().is_empty());
            let Some(first_line) = first_line else {
                continue;
            };
            if first_line.starts_with(char::is_whitespace) {
                // Indented lines removed at the end of a statement belong to that statement.
                match smallest(&|unit| unit.contains(before.saturating_sub(1))) {
                    Some(unit) => changed.push(unit),
                    None => seeds.push(self.node(NodeKey::Body(module))),
                }
                continue;
            }
            // Whole statements were removed; find out which names they bound.
            let name = &self.modules[module].name;
            let is_package = self.modules[module].is_package;
            let parsed = parse_unchecked_source(&removal.text, PySourceType::from(path));
            removed_units.extend(UnitExtractor::extract(
                name,
                is_package,
                pytest::is_test_file(path),
                &removal.text,
                &parsed.syntax().body,
            ));
        }

        let mut changed_keys = Vec::new();
        for unit in changed.into_iter().chain(&removed_units) {
            if unit.bindings.is_empty() {
                changed_keys.push(NodeKey::Body(module));
            } else {
                changed_keys.extend(
                    unit.bindings
                        .iter()
                        .map(|(name, _)| NodeKey::Symbol(module, name.clone())),
                );
            }
        }
        self.modules[module].units = units;
        for key in changed_keys {
            seeds.push(self.node(key));
        }
    }

    fn member_of(&self, node: NodeId) -> usize {
        match &self.keys[node] {
            NodeKey::Symbol(module, _)
            | NodeKey::Body(module)
            | NodeKey::Whole(module)
            | NodeKey::Import(module)
            | NodeKey::TestSetup(module) => self.modules[*module].member,
        }
    }

    pub(super) fn describe(&self, node: NodeId) -> Option<String> {
        match &self.keys[node] {
            NodeKey::Symbol(module, name) => Some(format!("{}:{name}", self.modules[*module].name)),
            NodeKey::Body(module) => Some(self.modules[*module].name.clone()),
            NodeKey::Whole(_) | NodeKey::Import(_) | NodeKey::TestSetup(_) => None,
        }
    }

    /// Propagate changes from the changed nodes to everything depending on them. This marks the
    /// same nodes as following the dependencies of every node to a changed node.
    pub(super) fn taint(&self, seeds: &[NodeId]) -> Taint {
        let mut dependents = vec![Vec::new(); self.keys.len()];
        for (node, dependencies) in self.dependencies.iter().enumerate() {
            for &dependency in dependencies {
                dependents[dependency].push(node);
            }
        }
        let mut tainted = vec![false; self.keys.len()];
        let mut via = vec![None; self.keys.len()];
        let mut queue = VecDeque::new();
        for &seed in seeds {
            if !tainted[seed] {
                tainted[seed] = true;
                queue.push_back(seed);
            }
        }
        while let Some(node) = queue.pop_front() {
            for &dependent in &dependents[node] {
                if !tainted[dependent] {
                    tainted[dependent] = true;
                    via[dependent] = Some(node);
                    queue.push_back(dependent);
                }
            }
        }
        Taint { tainted, via }
    }
}

impl Workspace {
    /// Compute the packages affected by `changed_files` (with absolute paths) by following the
    /// imports and symbol references of each package's Python code.
    ///
    /// A package is affected when one of its files changed, or when its code references a
    /// changed symbol, directly or through other symbols in the workspace.
    pub fn affected_by_imports(&self, changed_files: &[ChangedFile]) -> AffectedPackages {
        let mut graph = Graph::new(self, changed_files);

        let mut changed_members = vec![false; self.members.len()];
        let mut unowned_files = BTreeSet::new();
        let mut seeds = Vec::new();
        for file in changed_files {
            match self.owner(&file.path) {
                Some(member) => changed_members[member] = true,
                None => {
                    unowned_files.insert(file.path.clone());
                }
            }
            graph.changed_nodes(file, &mut seeds);
        }

        let Taint { tainted, .. } = graph.taint(&seeds);

        let mut affected = changed_members.clone();
        let mut affected_by = vec![BTreeSet::new(); self.members.len()];
        for (node, dependencies) in graph.dependencies.iter().enumerate() {
            let member = graph.member_of(node);
            if tainted[node] {
                affected[member] = true;
            }
            for &dependency in dependencies {
                let dependency_member = graph.member_of(dependency);
                if tainted[dependency] && dependency_member != member {
                    affected_by[member].insert(self.members[dependency_member].name.clone());
                }
            }
        }

        let mut packages: Vec<_> = (0..self.members.len())
            .filter(|&member| affected[member])
            .map(|member| AffectedPackage {
                name: self.members[member].name.clone(),
                path: self.members[member].path.clone(),
                changed: changed_members[member],
                affected_by: std::mem::take(&mut affected_by[member])
                    .into_iter()
                    .collect(),
            })
            .collect();
        packages.sort_by(|a, b| a.name.cmp(&b.name));

        let changed_symbols: BTreeSet<_> = seeds
            .iter()
            .filter_map(|&seed| graph.describe(seed))
            .collect();

        AffectedPackages {
            packages,
            unowned_files: unowned_files.into_iter().collect(),
            changed_symbols: changed_symbols.into_iter().collect(),
        }
    }
}
