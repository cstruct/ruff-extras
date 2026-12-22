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
//!
//! The methods of a class are symbols of their own, named like `Class.method`. Code does not
//! reference a method by a name that can be resolved: it accesses an attribute of some object.
//! So a method is reached by code that reaches both its class and an access of an attribute
//! with its name, anywhere in what the code depends on. Methods that may be called without
//! being named are part of their class instead (see [`Graph::track_methods`]).

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{Expr, ExprContext, PySourceType, Stmt, StmtClassDef};
use ruff_python_parser::parse_unchecked_source;
use ruff_source_file::LineIndex;
use ruff_text_size::{Ranged, TextRange, TextSize};

use super::fastapi::{self, ApiInfo};
use super::lock::{self, Installed, Lock};
use super::pytest::{self, Collection, FixtureIndex, PytestInfo};
use super::{AffectedPackage, AffectedPackages, ChangedFile, FileChanges, Workspace, is_in_paths};

/// A dotted name, `name.a.b`, as the name and its attributes.
type DottedName = (String, Vec<String>);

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
    /// The handlers of all API routes, for requests that cannot be matched to a route.
    AllRoutes,
    /// The handlers of all routes of an application, for such requests of a client that is
    /// known to send its requests to the application.
    AppRoutes(ModuleId, String),
    /// The handlers of the routes whose application is not known, for such requests of a
    /// client that sends its requests to an application created where the client is.
    UnknownAppRoutes,
    /// A method of a client class, as `Class.method`, which the code calling the method on
    /// a client depends on.
    ClientMethod(ModuleId, String),
    /// What any API request may run besides the handler of its route, such as middleware.
    ApiHooks,
    /// The `dependencies` of a router, which are followed from the routes beneath it.
    RouterDependencies(ModuleId, String),
    /// The `dependencies` of a call including a router, by the index of the call in its
    /// module, which are followed from the routes of the router.
    IncludeDependencies(ModuleId, usize),
    /// Which route serves a request. This changes when routes are modified or removed.
    RouteTable,
    /// A package installed from outside of the workspace, by its normalized name, which the
    /// code importing its modules depends on. It is only followed when `uv.lock` changed.
    Package(String),
    /// What runs every test: pytest and its plugins.
    TestRunner,
}

/// Something a top-level statement depends on.
#[derive(Clone, Debug)]
enum Dependency {
    /// A name referenced by the statement, resolved within its module.
    Name(String),
    /// A name referenced through attributes, e.g. `name.a.b`. When the name is a module, this
    /// only depends on the attribute of the module instead of everything in it.
    Attribute(String, Vec<String>),
    /// `import module` at the top level of a module. What is used of the module depends on how
    /// the name it binds is referenced.
    Import(String),
    /// `from module import name` at the top level of a module.
    ImportFrom(String, String),
    /// `import module` inside a function or class, where the name it binds is not tracked.
    Module(String),
    /// `from module import name` inside a function or class.
    Symbol(String, String),
    /// `from package import module` inside a function or class, where the module is only
    /// used through its attributes, as in `module.a.b`: the attributes.
    SubmoduleAttribute(String, String, Vec<String>),
    /// `from module import *`
    Star(String),
    /// An attribute accessed on something that is not a name, such as `method` in
    /// `create().method`, or named by a string, as in `getattr(value, "method")`. It may be a
    /// method of any class.
    Access(String),
    /// An attribute whose name is not known, as in `getattr(value, name)`, of a value that
    /// is an instance of one of the named classes, or of any class when none is named.
    AccessAny(Vec<ClassRef>),
    /// The attributes of one of the named classes listed without accessing them by name, as
    /// in `vars(cls)`. Values of other classes are taken not to be listed for their methods.
    List(Vec<ClassRef>),
}

/// How code tells the class of a value.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ClassRef {
    /// The dotted name of the class, or of the value when it is a class itself.
    Named(DottedName),
    /// The dotted name of a function or class the value is returned by calling.
    Returned(DottedName),
}

/// What a function assigns to one of its names.
#[derive(Debug)]
enum Assigned {
    Classes(Vec<ClassRef>),
    /// Another name of the function.
    Name(String),
    Unknown,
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
    /// For `import` statements: the names bound and the module each denotes.
    module_names: Vec<(String, String)>,
}

impl Unit {
    fn contains(&self, line: u32) -> bool {
        self.first_line <= line && line <= self.last_line
    }

    fn len(&self) -> u32 {
        self.last_line - self.first_line
    }
}

/// A class at the top level of a module, for telling which of its methods are only called by
/// name.
#[derive(Debug)]
struct ClassDef {
    name: String,
    /// The bases, or `None` for a base that is not a dotted name.
    bases: Vec<Option<DottedName>>,
    /// Whether something may call the methods of the class without naming them: a metaclass, a
    /// decorator of the class, or pytest, for a test class.
    is_open: bool,
    /// The methods, and the decorators of each: their dotted names and whether they are
    /// called, as in `@retry(3)`, or `None` for a decorator that is another expression.
    methods: Vec<(String, Vec<Option<Decorator>>)>,
}

/// A decorator: its dotted name, and whether it is called with arguments.
type Decorator = (DottedName, bool);

/// Whether a function only wraps the function it decorates, when it is used as a decorator
/// (`@function`) and when the function it returns is (`@function(...)`).
#[derive(Debug, Clone, Copy, Default)]
struct Wrapper {
    direct: bool,
    factory: bool,
}

/// Functions that may be passed a decorated function without calling it later on.
const INSPECTING_FUNCTIONS: [&str; 13] = [
    "callable",
    "cast",
    "get_type_hints",
    "getattr",
    "hasattr",
    "isasyncgenfunction",
    "iscoroutinefunction",
    "isgeneratorfunction",
    "isinstance",
    "signature",
    "unwrap",
    "update_wrapper",
    "wraps",
];

/// Finds uses of a function passed to a decorator that may let other code call it later
/// on: anything but calling it, returning it, reading its attributes and inspecting it.
struct Leaks<'a> {
    name: &'a str,
    found: bool,
}

impl<'ast> Visitor<'ast> for Leaks<'_> {
    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        match stmt {
            Stmt::Return(statement) if self.is_name(statement.value.as_deref()) => {}
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        match expr {
            Expr::Name(name) if name.id.as_str() == self.name && name.ctx == ExprContext::Load => {
                self.found = true;
            }
            Expr::Attribute(attribute) if self.is_name(Some(&attribute.value)) => {}
            Expr::Call(call) => {
                if !self.is_name(Some(&call.func)) {
                    self.visit_expr(&call.func);
                }
                let is_inspecting = attribute_path(&call.func).is_some_and(|(name, path)| {
                    INSPECTING_FUNCTIONS.contains(&path.last().unwrap_or(&name).as_str())
                });
                for argument in &call.arguments.args {
                    if !(is_inspecting && self.is_name(Some(argument))) {
                        self.visit_expr(argument);
                    }
                }
                for keyword in &call.arguments.keywords {
                    self.visit_expr(&keyword.value);
                }
            }
            _ => visitor::walk_expr(self, expr),
        }
    }
}

impl Leaks<'_> {
    fn is_name(&self, expr: Option<&Expr>) -> bool {
        matches!(expr, Some(Expr::Name(name)) if name.id.as_str() == self.name)
    }
}

/// Whether `function` only wraps the function it is passed as its first argument.
fn is_wrapper(function: &ruff_python_ast::StmtFunctionDef) -> bool {
    let parameters = &function.parameters;
    let Some(first) = parameters.posonlyargs.iter().chain(&parameters.args).next() else {
        return false;
    };
    let mut leaks = Leaks {
        name: first.name().as_str(),
        found: false,
    };
    leaks.visit_body(&function.body);
    !leaks.found
}

/// How `function` hands on the functions it decorates.
fn wrapper(function: &ruff_python_ast::StmtFunctionDef) -> Wrapper {
    // `@function(...)` decorates with the function that is returned.
    let returned = function.body.iter().find_map(|stmt| match stmt {
        Stmt::Return(statement) => match statement.value.as_deref() {
            Some(Expr::Name(name)) => Some(name.id.as_str()),
            _ => None,
        },
        _ => None,
    });
    let factory = function.body.iter().any(|stmt| match stmt {
        Stmt::FunctionDef(inner) => Some(inner.name.id.as_str()) == returned && is_wrapper(inner),
        _ => false,
    });
    Wrapper {
        direct: is_wrapper(function),
        factory,
    }
}

/// Decorators of methods that do not hand the method to code calling it by other means than
/// its name.
const PLAIN_METHOD_DECORATORS: [&str; 15] = [
    "abstractmethod",
    "asynccontextmanager",
    "cache",
    "cached_property",
    "classmethod",
    "contextmanager",
    "deleter",
    "final",
    "getter",
    "lru_cache",
    "overload",
    "override",
    "property",
    "setter",
    "staticmethod",
];

/// Decorators of classes that do not call the methods of the class, except for those with
/// names like `__eq__`.
const PLAIN_CLASS_DECORATORS: [&str; 4] =
    ["dataclass", "final", "runtime_checkable", "total_ordering"];

/// Bases outside of the workspace that do not call the methods of their subclasses, except
/// for those with names like `__init__`.
const PLAIN_BASES: [&str; 8] = [
    "ABC",
    "Generic",
    "Protocol",
    "abc.ABC",
    "object",
    "typing.Generic",
    "typing.Protocol",
    "typing_extensions.Protocol",
];

/// Types whose values have no methods defined in the workspace.
const PLAIN_TYPES: [&str; 14] = [
    "None",
    "bool",
    "bytearray",
    "bytes",
    "complex",
    "dict",
    "float",
    "frozenset",
    "int",
    "list",
    "set",
    "str",
    "tuple",
    "type",
];

/// Functions taking the name of an attribute as a string.
const REFLECTIVE_FUNCTIONS: [&str; 9] = [
    "attrgetter",
    "delattr",
    "getattr",
    "hasattr",
    "methodcaller",
    "object",
    "patch",
    "setattr",
    "spy",
];

/// The last name of a decorator: `setter` for `@value.setter`, `lru_cache` for
/// `@functools.lru_cache(maxsize=1)`.
fn decorator_name(expr: &Expr) -> Option<String> {
    let expr = match expr {
        Expr::Call(call) => &*call.func,
        other => other,
    };
    let (name, mut path) = attribute_path(expr)?;
    Some(path.pop().unwrap_or(name))
}

fn is_identifier(name: &str) -> bool {
    let mut characters = name.chars();
    characters
        .next()
        .is_some_and(|first| first == '_' || first.is_alphabetic())
        && characters.all(|character| character == '_' || character.is_alphanumeric())
}

/// Whether a method has a name like `__init__`, which Python calls itself.
fn is_special_method(name: &str) -> bool {
    name.len() > 4 && name.starts_with("__") && name.ends_with("__")
}

#[derive(Debug)]
pub(super) struct Module {
    pub(super) name: String,
    pub(super) member: usize,
    pub(super) path: PathBuf,
    is_package: bool,
    /// Top-level statements; empty for modules deleted by the diff.
    units: Vec<Unit>,
    /// The classes among them.
    classes: Vec<ClassDef>,
    /// The functions among them that only wrap the functions they decorate.
    wrappers: HashMap<String, Wrapper>,
    /// The functions among them with a return annotation, and the names in it.
    returns: HashMap<String, Vec<DottedName>>,
    /// The tests and fixtures defined by the module.
    pub(super) pytest: PytestInfo,
    /// The API routes and requests of the module.
    pub(super) api: ApiInfo,
}

/// Collects the names loaded by an AST node, and the imports nested inside it.
struct NameCollector<'a> {
    module: &'a str,
    is_package: bool,
    names: BTreeSet<String>,
    /// Names referenced through attributes, with the attributes.
    attributes: BTreeSet<DottedName>,
    imports: Vec<Dependency>,
    /// The names bound by `from module import name` inside the code, with the module and
    /// the name imported.
    imported: Vec<(String, String, String)>,
    /// Attributes accessed on something that is not a name, or named by a string.
    accessed: BTreeSet<String>,
    /// Accesses of attributes whose names are not known: the value accessed, when it is a
    /// dotted name, whether its attributes are only listed, and the name of the variable
    /// holding the name of the attribute, when it is one.
    dynamic: Vec<DynamicAccess>,
    /// Variables holding the fields of a class, from loops like
    /// `for field in dataclasses.fields(value)`. Fields are not methods.
    fields: HashSet<String>,
    /// What is assigned to the names of the functions.
    assigned: HashMap<String, Vec<Assigned>>,
    /// For the methods of a class: the class, and the name of the instance the method is
    /// called on, like `self`.
    instance: Option<(String, String)>,
    /// The parameters of the functions and the names in their annotations, or `None` for
    /// those without one.
    annotations: HashMap<String, Option<Vec<DottedName>>>,
    /// Expressions whose names are not dependencies of the code they are in.
    excluded: Vec<TextRange>,
}

/// An access of an attribute whose name is not known.
struct DynamicAccess {
    /// The value accessed, when it is a dotted name.
    value: Option<DottedName>,
    /// Whether the attributes of the value are only listed, as by `vars(value)`.
    is_listing: bool,
    /// The variable holding the name of the attribute, when it is held by one.
    variable: Option<String>,
}

/// The dotted names in a type annotation, such as `Policy` and `None` in `Policy | None`.
fn annotation_names(annotation: &Expr) -> Vec<DottedName> {
    struct Names(Vec<DottedName>);
    impl<'ast> Visitor<'ast> for Names {
        fn visit_expr(&mut self, expr: &'ast Expr) {
            match expr {
                Expr::StringLiteral(string) => {
                    // A forward reference.
                    for name in string.value.to_str().split(['|', '[', ']', ',']) {
                        let mut segments = name.trim().split('.').map(str::to_string);
                        if let Some(first) = segments.next().filter(|first| is_identifier(first)) {
                            self.0.push((first, segments.collect()));
                        }
                    }
                }
                expr => match attribute_path(expr) {
                    Some(name) => self.0.push(name),
                    None => visitor::walk_expr(self, expr),
                },
            }
        }
    }
    let mut names = Names(Vec::new());
    names.visit_expr(annotation);
    names.0
}

/// Split `name.a.b` into the name and its attributes.
pub(super) fn attribute_path(expr: &Expr) -> Option<DottedName> {
    let mut path = Vec::new();
    let mut expr = expr;
    loop {
        match expr {
            Expr::Attribute(attribute) => {
                path.push(attribute.attr.id.to_string());
                expr = &attribute.value;
            }
            Expr::Name(name) => {
                path.reverse();
                return Some((name.id.to_string(), path));
            }
            _ => return None,
        }
    }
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
                    if name == "*" {
                        self.imports.push(Dependency::Star(module.clone()));
                        continue;
                    }
                    let bound = alias.asname.as_ref().unwrap_or(&alias.name);
                    self.imported
                        .push((bound.id.to_string(), module.clone(), name));
                }
            }
            Stmt::FunctionDef(function) => {
                let parameters = &function.parameters;
                for parameter in parameters
                    .posonlyargs
                    .iter()
                    .chain(&parameters.args)
                    .chain(&parameters.kwonlyargs)
                {
                    let names = parameter.annotation().map(annotation_names);
                    // Parameters of the same name are not told apart.
                    self.annotations
                        .entry(parameter.name().to_string())
                        .and_modify(|known| match (known.as_mut(), &names) {
                            (Some(known), Some(names)) => known.extend(names.iter().cloned()),
                            _ => *known = None,
                        })
                        .or_insert(names);
                }
                visitor::walk_stmt(self, stmt);
            }
            Stmt::For(for_stmt) => {
                self.field_loop(&for_stmt.target, &for_stmt.iter);
                if let Expr::Name(target) = &*for_stmt.target {
                    // The elements of a parameter are of the classes in its annotation.
                    let assigned = match &*for_stmt.iter {
                        Expr::Name(iterated) => Assigned::Name(iterated.id.to_string()),
                        _ => Assigned::Unknown,
                    };
                    self.assign(target.id.as_str(), assigned);
                }
                visitor::walk_stmt(self, stmt);
            }
            Stmt::Assign(assign) => {
                if let [Expr::Name(target)] = assign.targets.as_slice() {
                    self.assign_value(target.id.as_str(), &assign.value);
                }
                visitor::walk_stmt(self, stmt);
            }
            Stmt::AnnAssign(assign) => {
                if let Expr::Name(target) = &*assign.target {
                    let classes = annotation_names(&assign.annotation);
                    let classes = classes.into_iter().map(ClassRef::Named).collect();
                    self.assign(target.id.as_str(), Assigned::Classes(classes));
                }
                visitor::walk_stmt(self, stmt);
            }
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        if self.excluded.contains(&expr.range()) {
            return;
        }
        match expr {
            // The routes of a router depend on the router and on the dependencies it is
            // included with, instead of the code including it. Likewise, requests depend on
            // the handler of a route instead of the code registering it.
            Expr::Call(call) => {
                if let Some(include) = fastapi::include_arguments(call) {
                    self.excluded.push(include.child.range());
                    self.excluded
                        .extend(include.dependencies.map(Ranged::range));
                }
                self.excluded
                    .extend(fastapi::added_route_endpoint(call).map(Ranged::range));
                self.reflection(call);
            }
            Expr::Name(name) if name.ctx == ExprContext::Load => {
                self.names.insert(name.id.to_string());
            }
            Expr::Named(named) => {
                if let Expr::Name(target) = &*named.target {
                    self.assign_value(target.id.as_str(), &named.value);
                }
            }
            Expr::Generator(_) | Expr::ListComp(_) | Expr::SetComp(_) | Expr::DictComp(_) => {
                let generators: &[ruff_python_ast::Comprehension] = match expr {
                    Expr::Generator(generator) => &generator.generators,
                    Expr::ListComp(list) => &list.generators,
                    Expr::SetComp(set) => &set.generators,
                    Expr::DictComp(dict) => &dict.generators,
                    _ => &[],
                };
                for generator in generators {
                    self.field_loop(&generator.target, &generator.iter);
                }
            }
            Expr::Attribute(attribute) => {
                // `cls.__dict__` holds the methods of the class.
                if attribute.attr.as_str() == "__dict__" {
                    self.dynamic.push(DynamicAccess {
                        value: attribute_path(&attribute.value),
                        is_listing: true,
                        variable: None,
                    });
                }
                if let Some(attribute) = attribute_path(expr) {
                    self.attributes.insert(attribute);
                    return;
                }
                self.accessed.insert(attribute.attr.id.to_string());
            }
            _ => {}
        }
        visitor::walk_expr(self, expr);
    }
}

impl NameCollector<'_> {
    /// Record the attributes `call` names with strings, when it is a call like
    /// `getattr(value, "name")`, `monkeypatch.setattr(value, "name", other)` or
    /// `patch("package.module.Class.name")`.
    fn reflection(&mut self, call: &ruff_python_ast::ExprCall) {
        let Some((name, path)) = attribute_path(&call.func) else {
            return;
        };
        let function = path.last().unwrap_or(&name).as_str();
        let value = call.arguments.args.first();
        // Listing the attributes of a class finds its methods without naming them.
        if matches!(function, "vars" | "dir" | "getmembers")
            && let Some(value) = value
        {
            self.dynamic.push(DynamicAccess {
                value: attribute_path(value),
                is_listing: true,
                variable: None,
            });
        }
        if !REFLECTIVE_FUNCTIONS.contains(&function) {
            return;
        }
        // The arguments naming the attributes that are read, and may be called.
        let read: &[usize] = match function {
            "getattr" => &[1],
            "methodcaller" => &[0],
            "attrgetter" => &[0, 1, 2, 3],
            _ => &[],
        };
        for (position, argument) in call.arguments.args.iter().enumerate() {
            match argument {
                Expr::StringLiteral(string) => self.accessed.extend(
                    string
                        .value
                        .to_str()
                        .split('.')
                        .filter(|segment| is_identifier(segment))
                        .map(str::to_string),
                ),
                // `getattr(value, name)` reads an attribute of `value`. The values the other
                // functions are used on are not known.
                _ if read.contains(&position) => {
                    let value = value
                        .filter(|_| function == "getattr")
                        .and_then(attribute_path);
                    // `getattr(value, field.name)`
                    let variable = match argument {
                        Expr::Name(name) => Some(name.id.to_string()),
                        Expr::Attribute(attribute) if attribute.attr.as_str() == "name" => {
                            attribute_path(&attribute.value)
                                .filter(|(_, path)| path.is_empty())
                                .map(|(name, _)| name)
                        }
                        _ => None,
                    };
                    self.dynamic.push(DynamicAccess {
                        value,
                        is_listing: false,
                        variable,
                    });
                }
                _ => {}
            }
        }
    }

    /// Record the variable of a loop over the fields of a class, as in
    /// `for field in dataclasses.fields(value)`.
    fn field_loop(&mut self, target: &Expr, iterated: &Expr) {
        let is_fields = match iterated {
            Expr::Call(call) => attribute_path(&call.func)
                .is_some_and(|(name, path)| path.last().unwrap_or(&name) == "fields"),
            _ => false,
        };
        if let (true, Expr::Name(target)) = (is_fields, target) {
            self.fields.insert(target.id.to_string());
        }
    }

    fn assign(&mut self, name: &str, assigned: Assigned) {
        self.assigned
            .entry(name.to_string())
            .or_default()
            .push(assigned);
    }

    /// Record what `name = value` assigns: what a function or class returns, or another name.
    fn assign_value(&mut self, name: &str, value: &Expr) {
        let value = match value {
            Expr::Await(awaited) => &*awaited.value,
            value => value,
        };
        let assigned = match value {
            Expr::Name(other) => Assigned::Name(other.id.to_string()),
            Expr::Call(call) => match attribute_path(&call.func) {
                Some(callee) => Assigned::Classes(vec![ClassRef::Returned(callee)]),
                None => Assigned::Unknown,
            },
            _ => Assigned::Unknown,
        };
        self.assign(name, assigned);
    }

    /// The classes the value named `name.path` may be an instance of, or may be itself, as
    /// far as the code tells: the class of the method for `self`, the annotation of a
    /// parameter, what is assigned to a name, or the dotted name itself. `None` when the code
    /// does not tell.
    fn classes_of(
        &self,
        name: &str,
        path: &[String],
        visiting: &mut Vec<String>,
    ) -> Option<Vec<ClassRef>> {
        if !path.is_empty() {
            return match self.is_local(name) {
                // An attribute of a value of the function.
                true => None,
                false => Some(vec![ClassRef::Named((name.to_string(), path.to_vec()))]),
            };
        }
        if let Some((class, instance)) = &self.instance
            && instance == name
        {
            return Some(vec![ClassRef::Named((class.clone(), Vec::new()))]);
        }
        if !self.is_local(name) {
            return Some(vec![ClassRef::Named((name.to_string(), Vec::new()))]);
        }
        // Names assigned from each other are of no class that is known.
        if visiting.iter().any(|visited| visited == name) {
            return None;
        }
        visiting.push(name.to_string());
        let mut classes = Vec::new();
        if let Some(annotation) = self.annotations.get(name) {
            classes.extend(annotation.clone()?.into_iter().map(ClassRef::Named));
        }
        for assigned in self.assigned.get(name).into_iter().flatten() {
            match assigned {
                Assigned::Classes(assigned) => classes.extend(assigned.iter().cloned()),
                Assigned::Name(other) => classes.extend(self.classes_of(other, &[], visiting)?),
                Assigned::Unknown => return None,
            }
        }
        visiting.pop();
        Some(classes)
    }

    /// Whether `name` is a parameter or assigned in the functions.
    fn is_local(&self, name: &str) -> bool {
        self.annotations.contains_key(name) || self.assigned.contains_key(name)
    }

    fn into_dependencies(mut self) -> Vec<Dependency> {
        // A name imported inside the code that is only used through its attributes, like
        // `api` in `api.list_items()`, may be a module of which only those are used.
        for (bound, module, name) in std::mem::take(&mut self.imported) {
            let paths: Vec<_> = self
                .attributes
                .iter()
                .filter(|(root, _)| *root == bound)
                .map(|(_, path)| path.clone())
                .collect();
            if self.names.contains(&bound) || paths.is_empty() {
                self.imports.push(Dependency::Symbol(module, name));
                continue;
            }
            for path in paths {
                self.imports.push(Dependency::SubmoduleAttribute(
                    module.clone(),
                    name.clone(),
                    path,
                ));
            }
        }
        let dynamic: Vec<_> = self
            .dynamic
            .iter()
            .filter(|access| {
                // The name of a field is not the name of a method.
                !access
                    .variable
                    .as_ref()
                    .is_some_and(|variable| self.fields.contains(variable))
            })
            .filter_map(|access| {
                let classes = access
                    .value
                    .as_ref()
                    .and_then(|(name, path)| self.classes_of(name, path, &mut Vec::new()));
                match (classes, access.is_listing) {
                    (Some(classes), true) => Some(Dependency::List(classes)),
                    (Some(classes), false) => Some(Dependency::AccessAny(classes)),
                    // Values that are not known to be a class are not listed for methods.
                    (None, true) => None,
                    (None, false) => Some(Dependency::AccessAny(Vec::new())),
                }
            })
            .collect();
        self.names
            .into_iter()
            .map(Dependency::Name)
            .chain(
                self.attributes
                    .into_iter()
                    .map(|(name, path)| Dependency::Attribute(name, path)),
            )
            .chain(self.imports)
            .chain(self.accessed.into_iter().map(Dependency::Access))
            .chain(dynamic)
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

/// Whether `test` is `__name__ == "__main__"`.
fn is_main_guard(test: &Expr) -> bool {
    let Expr::Compare(compare) = test else {
        return false;
    };
    let ([ruff_python_ast::CmpOp::Eq], [left, right]) = (&*compare.ops, &*compare.operands) else {
        return false;
    };
    let is_name = |expr: &Expr| matches!(expr, Expr::Name(name) if name.id.as_str() == "__name__");
    let is_main = |expr: &Expr| matches!(expr, Expr::StringLiteral(string) if string.value.to_str() == "__main__");
    (is_name(left) && is_main(right)) || (is_main(left) && is_name(right))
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
    /// What pytest collects as tests from the module, which splits its test classes into a
    /// symbol per test, or `None` when it does not collect any.
    tests: Option<&'a Collection>,
    source: &'a str,
    line_index: LineIndex,
    units: Vec<Unit>,
    classes: Vec<ClassDef>,
    wrappers: HashMap<String, Wrapper>,
    returns: HashMap<String, Vec<DottedName>>,
}

/// What [`UnitExtractor`] finds in a module.
#[derive(Default)]
struct Extracted {
    units: Vec<Unit>,
    classes: Vec<ClassDef>,
    wrappers: HashMap<String, Wrapper>,
    returns: HashMap<String, Vec<DottedName>>,
}

impl<'a> UnitExtractor<'a> {
    fn extract(
        module: &'a str,
        is_package: bool,
        tests: Option<&'a Collection>,
        source: &'a str,
        body: &[Stmt],
    ) -> Extracted {
        let mut extractor = Self {
            module,
            is_package,
            tests,
            source,
            line_index: LineIndex::from_source_text(source),
            units: Vec::new(),
            classes: Vec::new(),
            wrappers: HashMap::new(),
            returns: HashMap::new(),
        };
        extractor.collect_all(body);
        Extracted {
            units: extractor.units,
            classes: extractor.classes,
            wrappers: extractor.wrappers,
            returns: extractor.returns,
        }
    }

    fn collector(&self) -> NameCollector<'a> {
        NameCollector {
            module: self.module,
            is_package: self.is_package,
            names: BTreeSet::new(),
            attributes: BTreeSet::new(),
            imports: Vec::new(),
            imported: Vec::new(),
            accessed: BTreeSet::new(),
            dynamic: Vec::new(),
            fields: HashSet::new(),
            assigned: HashMap::new(),
            instance: None,
            annotations: HashMap::new(),
            excluded: Vec::new(),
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
            module_names: Vec::new(),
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
        // The dependencies of a router apply to the routes beneath it, and are followed from
        // those instead of from the router.
        let router = match (stmt, targets) {
            (Stmt::Assign(assign), [Expr::Name(_)]) => Some(&*assign.value),
            (Stmt::AnnAssign(assign), [Expr::Name(_)]) => assign.value.as_deref(),
            _ => None,
        };
        let mut collector = self.collector();
        if let Some(Expr::Call(call)) = router {
            collector
                .excluded
                .extend(fastapi::router_dependencies(call).map(Ranged::range));
        }
        collector.visit_stmt(stmt);
        let dependencies = collector.into_dependencies();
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
    fn collect_test_class(&mut self, class: &StmtClassDef, name: String, tests: &Collection) {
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
                Stmt::FunctionDef(function) if tests.is_test_function(function) => {
                    let test = format!("{name}::{}", function.name.id);
                    let dependencies = self.stmt_dependencies(stmt);
                    self.push(stmt.range(), vec![(test.clone(), dependencies)], Vec::new());
                    class_dependencies.push(Dependency::Name(test));
                }
                Stmt::ClassDef(nested) if tests.is_test_class(nested) => {
                    let nested_name = format!("{name}::{}", nested.name.id);
                    self.collect_test_class(nested, nested_name.clone(), tests);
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

    /// The bases of a class, and whether a metaclass or a decorator of the class may call its
    /// methods.
    fn class_def(class: &StmtClassDef, is_test: bool) -> ClassDef {
        let arguments = class.arguments.as_deref();
        let bases = arguments
            .into_iter()
            .flat_map(|arguments| &arguments.args)
            .map(|base| match base {
                // `Generic[T]`
                Expr::Subscript(subscript) => attribute_path(&subscript.value),
                base => attribute_path(base),
            })
            .collect();
        let has_metaclass = arguments.is_some_and(|arguments| {
            arguments
                .find_keyword("metaclass")
                .is_some_and(|metaclass| {
                    decorator_name(&metaclass.value).as_deref() != Some("ABCMeta")
                })
        });
        let is_decorated = class.decorator_list.iter().any(|decorator| {
            !decorator_name(&decorator.expression)
                .is_some_and(|name| PLAIN_CLASS_DECORATORS.contains(&name.as_str()))
        });
        ClassDef {
            name: class.name.id.to_string(),
            bases,
            is_open: is_test || has_metaclass || is_decorated,
            methods: Vec::new(),
        }
    }

    /// Split a class into a unit per method, so that a change to one method does not change
    /// the others, and a unit for the rest of the class: its decorators, bases and the
    /// statements that are not methods.
    fn collect_class(&mut self, class: &StmtClassDef) {
        let name = class.name.id.to_string();
        let mut definition = Self::class_def(class, false);
        let mut shared = self.collector();
        for decorator in &class.decorator_list {
            shared.visit_decorator(decorator);
        }
        if let Some(arguments) = &class.arguments {
            shared.visit_arguments(arguments);
        }
        for stmt in &class.body {
            let Stmt::FunctionDef(function) = stmt else {
                shared.visit_stmt(stmt);
                continue;
            };
            let method = function.name.id.as_str();
            let decorators = function
                .decorator_list
                .iter()
                .map(|decorator| match &decorator.expression {
                    Expr::Call(call) => attribute_path(&call.func).map(|name| (name, true)),
                    other => attribute_path(other).map(|name| (name, false)),
                })
                .collect();
            let mut collector = self.collector();
            let parameters = &function.parameters;
            collector.instance = parameters
                .posonlyargs
                .iter()
                .chain(&parameters.args)
                .next()
                .map(|instance| (name.clone(), instance.name().to_string()));
            collector.visit_stmt(stmt);
            let dependencies = collector.into_dependencies();
            let symbol = format!("{name}.{method}");
            self.push(stmt.range(), vec![(symbol, dependencies)], Vec::new());
            definition.methods.push((method.to_string(), decorators));
        }
        // A method the class uses by its name, as in `run = start`, is used by all code
        // using the class.
        let used: Vec<_> = definition
            .methods
            .iter()
            .filter(|(method, _)| shared.names.contains(method))
            .map(|(method, _)| Dependency::Name(format!("{name}.{method}")))
            .collect();
        let mut dependencies = shared.into_dependencies();
        dependencies.extend(used);
        self.push(class.range(), vec![(name, dependencies)], Vec::new());
        self.classes.push(definition);
    }

    fn collect(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::FunctionDef(function) => {
                let dependencies = self.stmt_dependencies(stmt);
                self.wrappers
                    .insert(function.name.id.to_string(), wrapper(function));
                if let Some(returns) = &function.returns {
                    self.returns
                        .insert(function.name.id.to_string(), annotation_names(returns));
                }
                self.push(
                    stmt.range(),
                    vec![(function.name.id.to_string(), dependencies)],
                    Vec::new(),
                );
            }
            Stmt::ClassDef(class) if self.tests.is_some_and(|tests| tests.is_test_class(class)) => {
                if let Some(tests) = self.tests {
                    self.collect_test_class(class, class.name.id.to_string(), tests);
                    // pytest calls the tests and fixtures the class inherits.
                    self.classes.push(Self::class_def(class, true));
                }
            }
            Stmt::ClassDef(class) => self.collect_class(class),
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
                let mut module_names = Vec::new();
                let bindings = import
                    .names
                    .iter()
                    .map(|alias| {
                        let module = alias.name.id.to_string();
                        // `import a.b` binds `a` to the package `a`.
                        let package = module.split('.').next().unwrap_or(&module).to_string();
                        let (name, denoted) = match &alias.asname {
                            Some(asname) => (asname.id.to_string(), module.clone()),
                            None => (package.clone(), package),
                        };
                        imports.push(module.clone());
                        module_names.push((name.clone(), denoted));
                        (name, vec![Dependency::Import(module)])
                    })
                    .collect();
                let first = self.units.len();
                self.push(stmt.range(), bindings, Vec::new());
                self.set_imports(first, &imports);
                if let Some(unit) = self.units.last_mut() {
                    unit.module_names = module_names;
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
                        bindings.push((bound, vec![Dependency::ImportFrom(module.clone(), name)]));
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
            // The code under `if __name__ == "__main__":` runs when the module is run as a
            // script, and not when it is imported. It is a symbol of its own, which nothing
            // imports, together with the names it assigns.
            Stmt::If(if_stmt) if is_main_guard(&if_stmt.test) => {
                let dependencies = self.stmt_dependencies(stmt);
                let mut names = vec!["__main__".to_string()];
                for stmt in &if_stmt.body {
                    match stmt {
                        Stmt::Assign(assign) => {
                            for target in &assign.targets {
                                target_names(target, &mut names);
                            }
                        }
                        Stmt::AnnAssign(assign) => target_names(&assign.target, &mut names),
                        _ => {}
                    }
                }
                let bindings = names
                    .into_iter()
                    .map(|name| (name, dependencies.clone()))
                    .collect();
                self.push(stmt.range(), bindings, Vec::new());
            }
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
    /// The first segments of the names of the modules, like `shop` of `shop.cart`.
    top_level: HashSet<String>,
    pub(super) modules_by_path: HashMap<PathBuf, ModuleId>,
    /// Names bound at the top level of each module.
    pub(super) bound: Vec<HashSet<String>>,
    /// Names bound at the top level of each module by something other than an import.
    defined: Vec<HashSet<String>>,
    /// Modules star-imported by each module.
    pub(super) stars: Vec<Vec<String>>,
    /// Per module, the names bound by `import` statements and the modules they denote.
    plain_imports: Vec<HashMap<String, Vec<String>>>,
    /// Per module, the names bound by `from module import name` statements.
    from_imports: Vec<HashMap<String, Vec<(String, String)>>>,
    ids: HashMap<NodeKey, NodeId>,
    keys: Vec<NodeKey>,
    /// `dependencies[node]` lists the nodes `node` depends on.
    dependencies: Vec<Vec<NodeId>>,
    /// The names of the attributes accessed by code.
    attributes: HashMap<String, AttributeId>,
    /// `accessed[node]` lists the attributes `node` accesses on values it does not know the
    /// class of.
    accessed: Vec<Vec<AttributeId>>,
    /// Nodes accessing attributes whose names are not known, of values of any class.
    accesses_any: HashSet<NodeId>,
    /// The same for values of the named classes, each as the node, its module, the names of
    /// the classes, and whether the attributes are only listed. They are resolved once the
    /// classes are known.
    dynamic_accesses: Vec<(NodeId, ModuleId, Vec<ClassRef>, bool)>,
    /// The methods that are only reached by accessing an attribute with their name.
    methods: Methods,
    /// The imports of modules from outside of the workspace: the node importing and the
    /// dotted name imported, like `httpx` or `google.cloud.storage`.
    external_imports: Vec<(NodeId, String)>,
    /// What pytest collects as tests from the files of each workspace member.
    collections: Vec<Collection>,
    /// Where fixtures are found by name. Empty until tests are added to the graph.
    pub(super) fixture_index: FixtureIndex,
}

type AttributeId = usize;

/// The methods that are reached by code reaching both their class and an access of an
/// attribute with their name, instead of by all code reaching their class.
#[derive(Debug, Default)]
struct Methods {
    /// Per class, its methods and the attribute each is accessed as.
    of_class: HashMap<NodeId, Vec<(AttributeId, NodeId)>>,
    /// Per attribute, the methods accessed as it and the class of each.
    by_attribute: HashMap<AttributeId, Vec<(NodeId, NodeId)>>,
    /// The attribute each method is accessed as.
    attribute: HashMap<NodeId, AttributeId>,
    /// The class of each method.
    class: HashMap<NodeId, NodeId>,
    /// Per node, the classes it accesses attributes of without their names being known.
    accessed_classes: HashMap<NodeId, Vec<NodeId>>,
    /// Per class, the nodes accessing its attributes that way.
    class_accessors: HashMap<NodeId, Vec<NodeId>>,
}

/// Which of a number of sets of nodes, the roots, reach each node.
pub(super) struct Reach {
    /// How many 64-bit words hold a bit per set of roots.
    words: usize,
    /// Per node, the sets of roots reaching it.
    bits: Vec<u64>,
    /// `dependents[node]` lists the nodes depending on `node`.
    dependents: Vec<Vec<NodeId>>,
    /// Per attribute, the nodes accessing it.
    accessors: HashMap<AttributeId, Vec<NodeId>>,
}

impl Reach {
    /// Whether the roots numbered `root` reach `node`.
    pub(super) fn has(&self, node: NodeId, root: usize) -> bool {
        self.bits[node * self.words + root / 64] & (1 << (root % 64)) != 0
    }
}

/// Add the bits of `from` to those at `at`, returning whether any was added.
fn add_bits(bits: &mut [u64], at: usize, from: &[u64]) -> bool {
    let mut is_changed = false;
    for (word, added) in bits[at..at + from.len()].iter_mut().zip(from) {
        let merged = *word | added;
        is_changed |= merged != *word;
        *word = merged;
    }
    is_changed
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
            top_level: HashSet::new(),
            modules_by_path: HashMap::new(),
            bound: Vec::new(),
            defined: Vec::new(),
            stars: Vec::new(),
            plain_imports: Vec::new(),
            from_imports: Vec::new(),
            ids: HashMap::new(),
            keys: Vec::new(),
            dependencies: Vec::new(),
            attributes: HashMap::new(),
            accessed: Vec::new(),
            accesses_any: HashSet::new(),
            dynamic_accesses: Vec::new(),
            methods: Methods::default(),
            external_imports: Vec::new(),
            collections: workspace
                .members
                .iter()
                .map(|member| Collection::discover(&member.path, &workspace.root))
                .collect(),
            fixture_index: FixtureIndex::default(),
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
        graph.track_methods();
        graph
    }

    /// What pytest collects as tests from `path`, a file of `member`, or `None` when it does
    /// not collect any.
    fn tests(&self, member: usize, path: &Path) -> Option<Collection> {
        let collection = &self.collections[member];
        collection.is_test_file(path).then(|| collection.clone())
    }

    fn add_module(&mut self, member: usize, path: &Path) {
        if self.modules_by_path.contains_key(path) {
            return;
        }
        let Some((name, is_package)) = module_name(&self.workspace.members[member].path, path)
        else {
            return;
        };
        let tests = self.tests(member, path);
        let tests = tests.as_ref();
        let (extracted, pytest, api) = std::fs::read_to_string(path)
            .map(|source| {
                let parsed = parse_unchecked_source(&source, PySourceType::from(path));
                let body = &parsed.syntax().body;
                (
                    UnitExtractor::extract(&name, is_package, tests, &source, body),
                    PytestInfo::collect(body, tests),
                    ApiInfo::collect(body, tests, &source),
                )
            })
            .unwrap_or_default();
        let Extracted {
            units,
            classes,
            wrappers,
            returns,
        } = extracted;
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
        let mut plain_imports: HashMap<String, Vec<String>> = HashMap::new();
        let mut from_imports: HashMap<String, Vec<(String, String)>> = HashMap::new();
        self.defined.push(
            units
                .iter()
                .filter(|unit| unit.imports.is_empty())
                .flat_map(|unit| unit.bindings.iter().map(|(name, _)| name.clone()))
                .collect(),
        );
        for unit in &units {
            for (bound, denoted) in &unit.module_names {
                plain_imports
                    .entry(bound.clone())
                    .or_default()
                    .push(denoted.clone());
            }
            for (bound, dependencies) in &unit.bindings {
                for dependency in dependencies {
                    if let Dependency::ImportFrom(module, name) = dependency {
                        from_imports
                            .entry(bound.clone())
                            .or_default()
                            .push((module.clone(), name.clone()));
                    }
                }
            }
        }
        self.plain_imports.push(plain_imports);
        self.from_imports.push(from_imports);
        let alias =
            module_alias(&self.workspace.members[member].path, path).filter(|alias| *alias != name);
        for name in std::iter::once(name.clone()).chain(alias) {
            self.top_level
                .extend(name.split('.').next().map(str::to_string));
            self.modules_by_name.entry(name).or_default().push(id);
        }
        self.modules_by_path.insert(path.to_path_buf(), id);
        self.modules.push(Module {
            name,
            member,
            path: path.to_path_buf(),
            is_package,
            units,
            classes,
            wrappers,
            returns,
            pytest,
            api,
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
        self.accessed.push(Vec::new());
        id
    }

    /// Record that `from` accesses the attribute `name` of a value it does not know the class
    /// of, which may be a method of any class.
    fn access(&mut self, from: NodeId, name: &str) {
        let next = self.attributes.len();
        let attribute = *self.attributes.entry(name.to_string()).or_insert(next);
        if !self.accessed[from].contains(&attribute) {
            self.accessed[from].push(attribute);
        }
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
                // Everything in a module includes everything in the modules it holds.
                for target in self.denoted_modules(module, &name) {
                    let to = self.node(NodeKey::Whole(target));
                    self.edge(whole, to);
                }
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

    /// Decide which methods are only reached by accessing an attribute with their name. The
    /// others are part of their class: all code reaching the class depends on them.
    ///
    /// A method may be called without being named in the workspace when:
    ///
    /// - it has a name like `__init__`, or a decorator that may register it somewhere;
    /// - its class has a metaclass or a decorator that may do the same;
    /// - a class outside of the workspace, which may call the methods it expects subclasses to
    ///   have, is a base of its class or of a class deriving from its class;
    /// - a test class derives from its class, as pytest calls the tests, fixtures and setup
    ///   methods of test classes.
    fn track_methods(&mut self) {
        let mut index: HashMap<(ModuleId, &str), usize> = HashMap::new();
        let mut classes: Vec<(ModuleId, &ClassDef)> = Vec::new();
        // Classes defined more than once in a module are not told apart.
        let mut is_open = Vec::new();
        for (module, definitions) in self.modules.iter().enumerate() {
            for class in &definitions.classes {
                match index.get(&(module, class.name.as_str())) {
                    Some(&known) => is_open[known] = true,
                    None => {
                        index.insert((module, class.name.as_str()), classes.len());
                        classes.push((module, class));
                        is_open.push(class.is_open);
                    }
                }
            }
        }
        for (module, definitions) in self.modules.iter().enumerate() {
            for class in &definitions.classes {
                let known = index[&(module, class.name.as_str())];
                is_open[known] |= class.is_open;
            }
        }

        let mut bases = vec![Vec::new(); classes.len()];
        let mut derived = vec![Vec::new(); classes.len()];
        for (class, &(module, definition)) in classes.iter().enumerate() {
            for base in &definition.bases {
                let Some((name, path)) = base else {
                    is_open[class] = true;
                    continue;
                };
                let definitions = self.definitions(module, name, path);
                if definitions.is_empty() {
                    let is_bound = self.bound[module].contains(name);
                    let is_builtin = !is_bound && path.is_empty();
                    let is_plain = (is_builtin && PLAIN_BASES.contains(&name.as_str()))
                        || self
                            .qualified_names(module, name, path)
                            .iter()
                            .any(|qualified| PLAIN_BASES.contains(&qualified.as_str()));
                    is_open[class] |= !is_plain;
                }
                for (base_module, base_name) in definitions {
                    match index.get(&(base_module, base_name.as_str())) {
                        Some(&base) => {
                            bases[class].push(base);
                            derived[base].push(class);
                        }
                        // Something else than a class of the workspace.
                        None => is_open[class] = true,
                    }
                }
            }
        }

        // A class is open when any class it derives from is, and when any class deriving
        // from it is.
        fn spread(open: &mut [bool], links: &[Vec<usize>]) {
            let mut queue: Vec<usize> = (0..open.len()).filter(|&class| open[class]).collect();
            while let Some(class) = queue.pop() {
                for &linked in &links[class] {
                    if !open[linked] {
                        open[linked] = true;
                        queue.push(linked);
                    }
                }
            }
        }
        spread(&mut is_open, &derived);
        spread(&mut is_open, &bases);

        // The classes whose attributes are accessed without their names being known: the
        // classes named, those deriving from them, and all bases of those, as an instance may
        // be of any class deriving from the one named.
        let related = |class: usize| {
            let mut family = vec![class];
            let mut seen: HashSet<usize> = family.iter().copied().collect();
            let mut next = 0;
            while let Some(&class) = family.get(next) {
                next += 1;
                family.extend(derived[class].iter().filter(|&&class| seen.insert(class)));
            }
            next = 0;
            while let Some(&class) = family.get(next) {
                next += 1;
                family.extend(bases[class].iter().filter(|&&class| seen.insert(class)));
            }
            family
        };
        // The classes a dotted name of a module stands for, or `None` when it may be a value
        // of any class. A name from outside of the workspace, or a type like `str`, has no
        // methods in the workspace.
        let named = |module: ModuleId, name: &str, path: &[String]| {
            let definitions = self.definitions(module, name, path);
            if definitions.is_empty() {
                let qualified = self.qualified_names(module, name, path);
                let is_any = qualified.iter().any(|name| name == "typing.Any");
                let is_type = path.is_empty() && PLAIN_TYPES.contains(&name);
                return (!is_any && (is_type || !qualified.is_empty())).then(Vec::new);
            }
            definitions
                .iter()
                .map(|(module, name)| index.get(&(*module, name.as_str())).copied())
                .collect::<Option<Vec<usize>>>()
        };
        let mut accesses: Vec<(NodeId, Option<Vec<usize>>)> = Vec::new();
        for (node, module, references, is_listing) in &self.dynamic_accesses {
            let mut found = Some(Vec::new());
            for reference in references {
                let classes = match reference {
                    ClassRef::Named((name, path)) => named(*module, name, path),
                    // Calling a class returns an instance of it, and calling a function what
                    // its return annotation tells.
                    ClassRef::Returned((name, path)) => self
                        .definitions(*module, name, path)
                        .iter()
                        .map(
                            |(module, name)| match index.get(&(*module, name.as_str())) {
                                Some(&class) => Some(vec![class]),
                                None => self.modules[*module]
                                    .returns
                                    .get(name)?
                                    .iter()
                                    .map(|(name, path)| named(*module, name, path))
                                    .collect::<Option<Vec<_>>>()
                                    .map(|classes| classes.concat()),
                            },
                        )
                        .collect::<Option<Vec<_>>>()
                        .filter(|classes| !classes.is_empty())
                        .map(|classes| classes.concat()),
                };
                match (classes, found.as_mut()) {
                    (Some(classes), Some(found)) => {
                        found.extend(classes.into_iter().flat_map(related));
                    }
                    _ => found = None,
                }
            }
            match found {
                Some(found) => accesses.push((*node, Some(found))),
                // Values that are not known to be of a class are not listed for methods.
                None if *is_listing => {}
                None => accesses.push((*node, None)),
            }
        }
        let class_keys: Vec<_> = classes
            .iter()
            .map(|&(module, class)| NodeKey::Symbol(module, class.name.clone()))
            .collect();

        let mut tracked = Vec::new();
        let mut parts = Vec::new();
        for (class, &(module, definition)) in classes.iter().enumerate() {
            for (method, decorators) in &definition.methods {
                let symbol = format!("{}.{method}", definition.name);
                let is_tracked = !is_open[class]
                    && !is_special_method(method)
                    && decorators.iter().all(|decorator| {
                        decorator
                            .as_ref()
                            .is_some_and(|decorator| self.is_plain_decorator(module, decorator))
                    });
                let entry = (module, definition.name.clone(), symbol, method.clone());
                if is_tracked {
                    tracked.push(entry);
                } else {
                    parts.push(entry);
                }
            }
        }
        for (module, class, symbol, _) in parts {
            let class = self.node(NodeKey::Symbol(module, class));
            let method = self.node(NodeKey::Symbol(module, symbol));
            self.edge(class, method);
        }
        for (module, class, symbol, name) in tracked {
            let class = self.node(NodeKey::Symbol(module, class));
            let method = self.node(NodeKey::Symbol(module, symbol));
            // A method defined more than once is tracked once.
            if self.methods.attribute.contains_key(&method) {
                continue;
            }
            let next = self.attributes.len();
            let attribute = *self.attributes.entry(name).or_insert(next);
            self.methods.attribute.insert(method, attribute);
            self.methods.class.insert(method, class);
            self.methods
                .of_class
                .entry(class)
                .or_default()
                .push((attribute, method));
            self.methods
                .by_attribute
                .entry(attribute)
                .or_default()
                .push((class, method));
        }
        for (node, found) in accesses {
            let Some(found) = found else {
                self.accesses_any.insert(node);
                continue;
            };
            for class in found {
                let class = self.node(class_keys[class].clone());
                if !self.methods.of_class.contains_key(&class) {
                    continue;
                }
                let accessed = self.methods.accessed_classes.entry(node).or_default();
                if !accessed.contains(&class) {
                    accessed.push(class);
                    self.methods
                        .class_accessors
                        .entry(class)
                        .or_default()
                        .push(node);
                }
            }
        }
    }

    /// Whether a decorator of a method in `module` leaves the method to be called by its name
    /// only: one known to, or a function of the workspace that only wraps the method.
    fn is_plain_decorator(&self, module: ModuleId, decorator: &Decorator) -> bool {
        let ((name, path), is_called) = decorator;
        let definitions = self.definitions(module, name, path);
        if definitions.is_empty() {
            return PLAIN_METHOD_DECORATORS.contains(&path.last().unwrap_or(name).as_str());
        }
        definitions.iter().all(|(module, function)| {
            self.modules[*module]
                .wrappers
                .get(function)
                .is_some_and(|wrapper| match is_called {
                    true => wrapper.factory,
                    false => wrapper.direct,
                })
        })
    }

    fn add_dependencies(&mut self, module: ModuleId, from: NodeId, dependencies: &[Dependency]) {
        let member = self.modules[module].member;
        for dependency in dependencies {
            match dependency {
                Dependency::Name(name) => self.add_reference(module, from, name, &[]),
                Dependency::Attribute(name, path) => self.add_reference(module, from, name, path),
                Dependency::Access(name) => self.access(from, name),
                Dependency::AccessAny(classes) if classes.is_empty() => {
                    self.accesses_any.insert(from);
                }
                Dependency::AccessAny(classes) => {
                    self.dynamic_accesses
                        .push((from, module, classes.clone(), false));
                }
                Dependency::List(classes) => {
                    self.dynamic_accesses
                        .push((from, module, classes.clone(), true));
                }
                Dependency::Import(name) => {
                    self.note_external(from, member, name, None);
                    for target in self.candidates(name, member) {
                        let to = self.node(NodeKey::Body(target));
                        self.edge(from, to);
                    }
                }
                Dependency::Module(name) | Dependency::Star(name) => {
                    self.note_external(from, member, name, None);
                    for target in self.candidates(name, member) {
                        let to = self.node(NodeKey::Whole(target));
                        self.edge(from, to);
                    }
                }
                // The attribute of the submodule, or the name when it is not a module.
                Dependency::SubmoduleAttribute(module_name, name, path) => {
                    self.note_external(from, member, module_name, Some(name));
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
                        self.add_module_access(from, submodule, path);
                    }
                }
                Dependency::ImportFrom(module_name, name)
                | Dependency::Symbol(module_name, name) => {
                    self.note_external(from, member, module_name, Some(name));
                    let submodules = self.candidates(&format!("{module_name}.{name}"), member);
                    for target in self.candidates(module_name, member) {
                        let to = self.node(NodeKey::Body(target));
                        self.edge(from, to);
                        if submodules.is_empty() {
                            let to = self.symbol(target, name);
                            self.edge(from, to);
                        }
                    }
                    // A submodule bound at the top level is used through references to the
                    // name it is bound to. Inside functions those names are not tracked.
                    let is_tracked = matches!(dependency, Dependency::ImportFrom(..));
                    for submodule in submodules {
                        let to = self.node(if is_tracked {
                            NodeKey::Body(submodule)
                        } else {
                            NodeKey::Whole(submodule)
                        });
                        self.edge(from, to);
                    }
                }
            }
        }
    }

    /// Record that `from` imports `module`, or `name` from it, when that is not a module of
    /// the workspace.
    fn note_external(&mut self, from: NodeId, member: usize, module: &str, name: Option<&str>) {
        let imported = match name {
            Some(name) => format!("{module}.{name}"),
            None => module.to_string(),
        };
        // A module of the workspace, or something in one.
        let is_internal = !self.candidates(module, member).is_empty()
            || !self.candidates(&imported, member).is_empty()
            || module
                .split('.')
                .next()
                .is_some_and(|top| self.top_level.contains(top));
        if !is_internal {
            self.external_imports.push((from, imported));
        }
    }

    /// Add what `from` depends on by referencing `name.path` in `module`.
    pub(super) fn add_reference(
        &mut self,
        module: ModuleId,
        from: NodeId,
        name: &str,
        path: &[String],
    ) {
        let member = self.modules[module].member;
        // The attributes may be methods of what the name holds.
        for segment in path {
            self.access(from, segment);
        }
        if self.bound[module].contains(name) {
            let to = self.node(NodeKey::Symbol(module, name.to_string()));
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
        for target in self.denoted_modules(module, name) {
            self.add_module_access(from, target, path);
        }
    }

    /// Add what `from` depends on by accessing the attributes `path` of `module`: the symbol
    /// of the module the path leads to, or everything in the module when it is used as a whole.
    fn add_module_access(&mut self, from: NodeId, module: ModuleId, path: &[String]) {
        let Some((segment, rest)) = path.split_first() else {
            let to = self.node(NodeKey::Whole(module));
            self.edge(from, to);
            return;
        };
        let body = self.node(NodeKey::Body(module));
        self.edge(from, body);
        let submodules = self.submodules(module, segment);
        if submodules.is_empty() || self.bound[module].contains(segment) {
            let to = self.symbol(module, segment);
            self.edge(from, to);
        }
        for submodule in submodules {
            self.add_module_access(from, submodule, rest);
        }
    }

    /// The modules attribute `name` of `module` may be: a submodule, or a module it imports.
    fn submodules(&self, module: ModuleId, name: &str) -> Vec<ModuleId> {
        let member = self.modules[module].member;
        let mut modules = self.candidates(&format!("{}.{name}", self.modules[module].name), member);
        modules.extend(self.denoted_modules(module, name));
        modules.sort_unstable();
        modules.dedup();
        modules
    }

    /// The modules `name` denotes in `module`, when it is bound by importing a module.
    pub(super) fn denoted_modules(&self, module: ModuleId, name: &str) -> Vec<ModuleId> {
        let mut found = Vec::new();
        self.collect_denoted(module, name, &mut HashSet::new(), &mut found);
        found.sort_unstable();
        found.dedup();
        found
    }

    fn collect_denoted(
        &self,
        module: ModuleId,
        name: &str,
        seen: &mut HashSet<(ModuleId, String)>,
        found: &mut Vec<ModuleId>,
    ) {
        if !seen.insert((module, name.to_string())) {
            return;
        }
        let member = self.modules[module].member;
        for denoted in self.plain_imports[module].get(name).into_iter().flatten() {
            found.extend(self.candidates(denoted, member));
        }
        for (from, imported) in self.from_imports[module].get(name).into_iter().flatten() {
            let submodules = self.candidates(&format!("{from}.{imported}"), member);
            if submodules.is_empty() {
                // The name may be a module re-exported by the module it is imported from.
                for target in self.candidates(from, member) {
                    self.collect_denoted(target, imported, seen, found);
                }
            } else {
                found.extend(submodules);
            }
        }
        if !self.bound[module].contains(name) {
            for star in &self.stars[module] {
                for target in self.candidates(star, member) {
                    self.collect_denoted(target, name, seen, found);
                }
            }
        }
    }

    /// Where `name.path` of `module` may be defined, as modules and the names they bind,
    /// following imports and re-exports within the workspace.
    pub(super) fn definitions(
        &self,
        module: ModuleId,
        name: &str,
        path: &[String],
    ) -> Vec<(ModuleId, String)> {
        let mut found = Vec::new();
        match path.split_last() {
            None => self.collect_definitions(module, name, &mut HashSet::new(), &mut found),
            Some((last, modules)) => {
                let mut current = self.denoted_modules(module, name);
                for segment in modules {
                    let mut next: Vec<_> = current
                        .iter()
                        .flat_map(|&module| self.submodules(module, segment))
                        .collect();
                    next.sort_unstable();
                    next.dedup();
                    current = next;
                }
                for module in current {
                    self.collect_definitions(module, last, &mut HashSet::new(), &mut found);
                }
            }
        }
        found.sort_unstable();
        found.dedup();
        found
    }

    fn collect_definitions(
        &self,
        module: ModuleId,
        name: &str,
        seen: &mut HashSet<(ModuleId, String)>,
        found: &mut Vec<(ModuleId, String)>,
    ) {
        if !seen.insert((module, name.to_string())) {
            return;
        }
        let member = self.modules[module].member;
        if self.defined[module].contains(name) {
            found.push((module, name.to_string()));
        } else if !self.bound[module].contains(name) {
            for star in &self.stars[module] {
                for target in self.candidates(star, member) {
                    self.collect_definitions(target, name, seen, found);
                }
            }
        }
        for (from, imported) in self.from_imports[module].get(name).into_iter().flatten() {
            for target in self.candidates(from, member) {
                self.collect_definitions(target, imported, seen, found);
            }
        }
    }

    /// The names `module` binds with `from ... import name` statements.
    pub(super) fn imported_names(&self, module: ModuleId) -> impl Iterator<Item = &String> {
        self.from_imports[module].keys()
    }

    /// Where the name imported by `from <level><from> import <name>` in `module` may be
    /// defined, following imports and re-exports within the workspace.
    pub(super) fn imported(
        &self,
        module: ModuleId,
        level: u32,
        from: Option<&str>,
        name: &str,
    ) -> Vec<(ModuleId, String)> {
        let importer = &self.modules[module];
        let Some(from) = resolve_from_module(&importer.name, importer.is_package, level, from)
        else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for target in self.candidates(&from, importer.member) {
            self.collect_definitions(target, name, &mut HashSet::new(), &mut found);
        }
        found.sort_unstable();
        found.dedup();
        found
    }

    /// The dotted names `name.path` of `module` may have outside of the workspace, such as
    /// `httpx.Client`, following imports and re-exports.
    pub(super) fn qualified_names(
        &self,
        module: ModuleId,
        name: &str,
        path: &[String],
    ) -> Vec<String> {
        let mut found = Vec::new();
        self.collect_qualified(module, name, &mut HashSet::new(), &mut found);
        for qualified in &mut found {
            for segment in path {
                qualified.push('.');
                qualified.push_str(segment);
            }
        }
        found
    }

    fn collect_qualified(
        &self,
        module: ModuleId,
        name: &str,
        seen: &mut HashSet<(ModuleId, String)>,
        found: &mut Vec<String>,
    ) {
        if !seen.insert((module, name.to_string())) {
            return;
        }
        let member = self.modules[module].member;
        found.extend(
            self.plain_imports[module]
                .get(name)
                .into_iter()
                .flatten()
                .cloned(),
        );
        for (from, imported) in self.from_imports[module].get(name).into_iter().flatten() {
            found.push(format!("{from}.{imported}"));
            for target in self.candidates(from, member) {
                self.collect_qualified(target, imported, seen, found);
            }
        }
        if !self.bound[module].contains(name) {
            for star in &self.stars[module] {
                for target in self.candidates(star, member) {
                    self.collect_qualified(target, name, seen, found);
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
        if file.path == self.workspace.root.join("uv.lock") {
            self.changed_packages(file, seeds);
            return;
        }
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

    /// Add the packages changed by the edits to `uv.lock` to `seeds`, and make the code
    /// importing them, or packages depending on them, depend on them.
    ///
    /// The modules of a package are told by the metadata of the packages installed in the
    /// virtual environment of the workspace, `.venv` or the one that is active. Without it
    /// they are guessed from the name of the package, and a package nothing seems to import
    /// affects all code of the workspace members requiring it.
    fn changed_packages(&mut self, file: &ChangedFile, seeds: &mut Vec<NodeId>) {
        let root = self.workspace.root.clone();
        let lock = std::fs::read_to_string(&file.path)
            .ok()
            .and_then(|text| Lock::parse(&text));
        let Some(lock) = lock else {
            // Without a lock that can be read, any package may have changed.
            let package = self.node(NodeKey::Package("*".to_string()));
            let importers: Vec<_> = self
                .external_imports
                .iter()
                .map(|(node, _)| *node)
                .collect();
            let runner = self.node(NodeKey::TestRunner);
            for importer in importers.into_iter().chain([runner]) {
                self.edge(importer, package);
            }
            seeds.push(package);
            return;
        };
        let venv = Some(root.join(".venv"))
            .filter(|venv| venv.is_dir())
            .or_else(|| std::env::var_os("VIRTUAL_ENV").map(PathBuf::from));
        let installed = venv.and_then(|venv| Installed::read(&venv));

        let affected = match lock.changed(file.changes.as_ref()) {
            Some(changed) => lock.dependents(&changed),
            None => lock
                .packages
                .iter()
                .map(|package| (package.name.clone(), None))
                .collect(),
        };
        for (name, dependency) in &affected {
            let locked = lock.packages.iter().find(|package| package.name == *name);
            if let Some(directory) = locked.and_then(|package| package.member.as_ref()) {
                // A member of the workspace, whose code is followed itself. When its own
                // entry changed, so did what it requires, as when its `pyproject.toml` does.
                let path = root.join(directory);
                let members = &self.workspace.members;
                let member = members.iter().position(|member| member.path == path);
                for module in 0..self.modules.len() {
                    if dependency.is_none() && Some(self.modules[module].member) == member {
                        seeds.push(self.node(NodeKey::Body(module)));
                    }
                }
                continue;
            }
            let package = self.node(NodeKey::Package(name.clone()));
            match dependency {
                Some(dependency) => {
                    let to = self.node(NodeKey::Package(dependency.clone()));
                    self.edge(package, to);
                }
                None => seeds.push(package),
            }

            let known = installed
                .as_ref()
                .and_then(|installed| installed.modules(name));
            let modules = known.map_or_else(|| lock::modules_by_name(name), <[String]>::to_vec);
            let mut importers: Vec<NodeId> = self
                .external_imports
                .iter()
                .filter(|(_, imported)| lock::imports_any(imported, &modules))
                .map(|(node, _)| *node)
                .collect();
            if importers.is_empty() && known.is_none() {
                // The package may be imported by a name that is not known.
                for module in 0..self.modules.len() {
                    let member = &self.workspace.members[self.modules[module].member];
                    if member.requirements.contains(name) {
                        importers.push(self.node(NodeKey::Body(module)));
                    }
                }
            }
            let is_runner = match (&installed, known) {
                (Some(installed), Some(_)) => installed.is_test_runner(name),
                _ => lock::is_test_runner_name(name),
            };
            if is_runner {
                importers.push(self.node(NodeKey::TestRunner));
            }
            for importer in importers {
                self.edge(importer, package);
            }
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
            let tests = self.tests(self.modules[module].member, path);
            let name = &self.modules[module].name;
            let is_package = self.modules[module].is_package;
            let parsed = parse_unchecked_source(&removal.text, PySourceType::from(path));
            let removed = UnitExtractor::extract(
                name,
                is_package,
                tests.as_ref(),
                &removal.text,
                &parsed.syntax().body,
            );
            removed_units.extend(removed.units);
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

    /// The module a node is part of.
    fn module_of(&self, node: NodeId) -> Option<ModuleId> {
        match &self.keys[node] {
            NodeKey::Symbol(module, _)
            | NodeKey::Body(module)
            | NodeKey::Whole(module)
            | NodeKey::Import(module)
            | NodeKey::TestSetup(module)
            | NodeKey::AppRoutes(module, _)
            | NodeKey::ClientMethod(module, _)
            | NodeKey::RouterDependencies(module, _)
            | NodeKey::IncludeDependencies(module, _) => Some(*module),
            NodeKey::AllRoutes
            | NodeKey::UnknownAppRoutes
            | NodeKey::ApiHooks
            | NodeKey::RouteTable
            | NodeKey::Package(_)
            | NodeKey::TestRunner => None,
        }
    }

    pub(super) fn describe(&self, node: NodeId) -> Option<String> {
        match &self.keys[node] {
            NodeKey::Symbol(module, name) => Some(format!("{}:{name}", self.modules[*module].name)),
            NodeKey::Body(module) => Some(self.modules[*module].name.clone()),
            NodeKey::Package(name) => Some(format!("uv.lock:{name}")),
            NodeKey::TestRunner
            | NodeKey::Whole(_)
            | NodeKey::Import(_)
            | NodeKey::TestSetup(_)
            | NodeKey::AllRoutes
            | NodeKey::UnknownAppRoutes
            | NodeKey::AppRoutes(..)
            | NodeKey::ClientMethod(..)
            | NodeKey::ApiHooks
            | NodeKey::RouterDependencies(..)
            | NodeKey::IncludeDependencies(..)
            | NodeKey::RouteTable => None,
        }
    }

    /// A description of a node for explaining how something is affected. Unlike
    /// [`Graph::describe`], this covers the nodes that stand for more than one symbol.
    pub(super) fn explain(&self, node: NodeId) -> String {
        let module = |module: &ModuleId| self.modules[*module].name.as_str();
        match &self.keys[node] {
            NodeKey::Symbol(..) | NodeKey::Body(_) | NodeKey::Package(_) => {
                self.describe(node).unwrap_or_default()
            }
            NodeKey::TestRunner => "<pytest and its plugins>".to_string(),
            NodeKey::Whole(id) => format!("<everything in {}>", module(id)),
            NodeKey::Import(id) => format!("<importing {}>", module(id)),
            NodeKey::TestSetup(id) => format!("<setup of tests in {}>", module(id)),
            NodeKey::AllRoutes => "<all routes>".to_string(),
            NodeKey::UnknownAppRoutes => {
                "<all routes of applications that are not known>".to_string()
            }
            NodeKey::AppRoutes(id, name) => format!("<all routes of {}:{name}>", module(id)),
            NodeKey::ClientMethod(id, method) => format!("{}:{method}", module(id)),
            NodeKey::ApiHooks => "<middleware and event handlers>".to_string(),
            NodeKey::RouterDependencies(id, name) => {
                format!("<dependencies of {}:{name}>", module(id))
            }
            NodeKey::IncludeDependencies(id, _) => {
                format!("<dependencies of a router included in {}>", module(id))
            }
            NodeKey::RouteTable => "<routes modified or removed>".to_string(),
        }
    }

    /// The nodes depending on each node.
    fn dependents(&self) -> Vec<Vec<NodeId>> {
        let mut dependents = vec![Vec::new(); self.keys.len()];
        for (node, dependencies) in self.dependencies.iter().enumerate() {
            for &dependency in dependencies {
                dependents[dependency].push(node);
            }
        }
        dependents
    }

    /// Whether any of `nodes` is a method that is only reached by accessing an attribute with
    /// its name. When none of the nodes reached by a change is, [`Graph::taint`] is exact.
    pub(super) fn has_methods(&self, taint: &Taint) -> bool {
        self.methods
            .attribute
            .keys()
            .any(|&method| taint.tainted[method])
    }

    /// The methods `node` may reach by the attributes it accesses, whatever their classes.
    fn accessed_methods(&self, node: NodeId) -> Vec<NodeId> {
        let methods = &self.methods.by_attribute;
        if self.accesses_any.contains(&node) {
            return self.methods.attribute.keys().copied().collect();
        }
        let of_classes = self
            .methods
            .accessed_classes
            .get(&node)
            .into_iter()
            .flatten()
            .filter_map(|class| self.methods.of_class.get(class))
            .flatten()
            .map(|&(_, method)| method);
        self.accessed[node]
            .iter()
            .filter_map(|attribute| methods.get(attribute))
            .flatten()
            .map(|&(_, method)| method)
            .chain(of_classes)
            .collect()
    }

    /// Find which of the sets of nodes in `roots` reach each node, starting from the nodes of
    /// each set together. A method is reached from roots reaching both its class and an
    /// access of an attribute with its name.
    pub(super) fn reach(&self, roots: &[Vec<NodeId>]) -> Reach {
        let words = roots.len().div_ceil(64).max(1);
        let mut bits = vec![0u64; self.keys.len() * words];
        // The roots reaching an access of each attribute, and of attributes that are not
        // known.
        let mut accessing: HashMap<AttributeId, Vec<u64>> = HashMap::new();
        let mut accessing_any = vec![0u64; words];
        // The roots reaching an access of the attributes of each class that are not known.
        let mut accessing_class: HashMap<NodeId, Vec<u64>> = HashMap::new();
        let mut queue = VecDeque::new();
        let mut is_queued = vec![false; self.keys.len()];
        for (root, nodes) in roots.iter().enumerate() {
            for &node in nodes {
                bits[node * words + root / 64] |= 1 << (root % 64);
                if !is_queued[node] {
                    is_queued[node] = true;
                    queue.push_back(node);
                }
            }
        }

        let mut current = vec![0u64; words];
        let mut reaching = vec![0u64; words];
        // Methods to look at again, as their class or an access of their attribute was
        // reached by more roots.
        let mut pending: Vec<(NodeId, NodeId, AttributeId)> = Vec::new();
        while let Some(node) = queue.pop_front() {
            is_queued[node] = false;
            current.copy_from_slice(&bits[node * words..(node + 1) * words]);
            for &dependency in &self.dependencies[node] {
                if add_bits(&mut bits, dependency * words, &current) && !is_queued[dependency] {
                    is_queued[dependency] = true;
                    queue.push_back(dependency);
                }
            }
            for &(attribute, method) in self.methods.of_class.get(&node).into_iter().flatten() {
                pending.push((node, method, attribute));
            }
            for &attribute in &self.accessed[node] {
                let Some(methods) = self.methods.by_attribute.get(&attribute) else {
                    continue;
                };
                let accessing = accessing
                    .entry(attribute)
                    .or_insert_with(|| vec![0u64; words]);
                if add_bits(accessing, 0, &current) {
                    pending.extend(
                        methods
                            .iter()
                            .map(|&(class, method)| (class, method, attribute)),
                    );
                }
            }
            for &class in self
                .methods
                .accessed_classes
                .get(&node)
                .into_iter()
                .flatten()
            {
                let accessing = accessing_class
                    .entry(class)
                    .or_insert_with(|| vec![0u64; words]);
                if add_bits(accessing, 0, &current) {
                    let methods = self.methods.of_class.get(&class).into_iter().flatten();
                    pending.extend(methods.map(|&(attribute, method)| (class, method, attribute)));
                }
            }
            if self.accesses_any.contains(&node) && add_bits(&mut accessing_any, 0, &current) {
                for (&attribute, methods) in &self.methods.by_attribute {
                    pending.extend(
                        methods
                            .iter()
                            .map(|&(class, method)| (class, method, attribute)),
                    );
                }
            }
            for (class, method, attribute) in pending.drain(..) {
                let accessing = accessing.get(&attribute);
                let accessing_class = accessing_class.get(&class);
                for word in 0..words {
                    let named = accessing.map_or(0, |accessing| accessing[word]);
                    let of_class = accessing_class.map_or(0, |accessing| accessing[word]);
                    reaching[word] =
                        bits[class * words + word] & (named | of_class | accessing_any[word]);
                }
                if add_bits(&mut bits, method * words, &reaching) && !is_queued[method] {
                    is_queued[method] = true;
                    queue.push_back(method);
                }
            }
        }

        let mut accessors: HashMap<AttributeId, Vec<NodeId>> = HashMap::new();
        for (node, accessed) in self.accessed.iter().enumerate() {
            for &attribute in accessed {
                if self.methods.by_attribute.contains_key(&attribute) {
                    accessors.entry(attribute).or_default().push(node);
                }
            }
        }
        Reach {
            words,
            bits,
            dependents: self.dependents(),
            accessors,
        }
    }

    /// Propagate changes from the changed nodes to the nodes depending on them among those
    /// the roots numbered `root` reach, stopping at `target` when it is given.
    pub(super) fn taint_within(
        &self,
        reach: &Reach,
        root: usize,
        seeds: &[NodeId],
        target: Option<NodeId>,
    ) -> Taint {
        let mut tainted = vec![false; self.keys.len()];
        let mut via = vec![None; self.keys.len()];
        let mut queue = VecDeque::new();
        for &seed in seeds {
            if !tainted[seed] && reach.has(seed, root) {
                tainted[seed] = true;
                queue.push_back(seed);
            }
        }
        while let Some(node) = queue.pop_front() {
            if Some(node) == target {
                break;
            }
            // A method is depended on by the code accessing an attribute with its name.
            let attribute = self.methods.attribute.get(&node);
            let accessors = attribute
                .and_then(|attribute| reach.accessors.get(attribute))
                .into_iter()
                .flatten();
            let any = self.accesses_any.iter().filter(|_| attribute.is_some());
            let of_class = self
                .methods
                .class
                .get(&node)
                .and_then(|class| self.methods.class_accessors.get(class))
                .into_iter()
                .flatten();
            let dependents = reach.dependents[node].iter();
            for &dependent in dependents.chain(accessors).chain(of_class).chain(any) {
                if !tainted[dependent] && reach.has(dependent, root) {
                    tainted[dependent] = true;
                    via[dependent] = Some(node);
                    queue.push_back(dependent);
                }
            }
        }
        Taint { tainted, via }
    }

    /// Propagate changes from the changed nodes to everything depending on them. This marks the
    /// same nodes as following the dependencies of every node to a changed node, taking all
    /// code reaching a class to depend on all of its methods. That is more than the code
    /// reaching a method: [`Graph::reach`] tells which code does.
    pub(super) fn taint(&self, seeds: &[NodeId]) -> Taint {
        let mut dependents = self.dependents();
        for (&class, methods) in &self.methods.of_class {
            for &(_, method) in methods {
                dependents[method].push(class);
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
        self.affected_by_imports_in(changed_files, &[])
    }

    /// Like [`Workspace::affected_by_imports`], only looking at the files in `paths`, which
    /// are absolute paths of files and directories: a package is affected when one of its
    /// files in `paths` changed, or when its code in `paths` references a changed symbol. All
    /// files are looked at when `paths` is empty.
    pub fn affected_by_imports_in(
        &self,
        changed_files: &[ChangedFile],
        paths: &[PathBuf],
    ) -> AffectedPackages {
        let is_selected = |path: &Path| is_in_paths(path, paths);
        let mut graph = Graph::new(self, changed_files);

        let mut changed_members = vec![false; self.members.len()];
        let mut unowned_files = BTreeSet::new();
        let mut seeds = Vec::new();
        for file in changed_files {
            match self.owner(&file.path) {
                Some(member) => changed_members[member] |= is_selected(&file.path),
                None => {
                    unowned_files.insert(file.path.clone());
                }
            }
            graph.changed_nodes(file, &mut seeds);
        }

        let taint = graph.taint(&seeds);

        // The nodes of each member that are looked at.
        let mut nodes = vec![Vec::new(); self.members.len()];
        for node in 0..graph.dependencies.len() {
            if let Some(module) = graph.module_of(node) {
                let module = &graph.modules[module];
                if is_selected(&module.path) {
                    nodes[module.member].push(node);
                }
            }
        }
        // A change reaching a method only affects the members that reach the class of the
        // method and an access of an attribute with its name, from their own code together.
        let reach = graph.has_methods(&taint).then(|| graph.reach(&nodes));

        let mut affected = changed_members.clone();
        let mut affected_by = vec![BTreeSet::new(); self.members.len()];
        for (member, nodes) in nodes.iter().enumerate() {
            let within = reach
                .as_ref()
                .map(|reach| graph.taint_within(reach, member, &seeds, None));
            let tainted = &within.as_ref().unwrap_or(&taint).tainted;
            for &node in nodes {
                if tainted[node] {
                    affected[member] = true;
                }
                let methods = within.iter().flat_map(|_| graph.accessed_methods(node));
                for dependency in graph.dependencies[node].iter().copied().chain(methods) {
                    if tainted[dependency]
                        && let Some(dependency_module) = graph.module_of(dependency)
                        && graph.modules[dependency_module].member != member
                    {
                        let dependency_member = graph.modules[dependency_module].member;
                        affected_by[member].insert(self.members[dependency_member].name.clone());
                    }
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
