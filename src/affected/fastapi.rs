//! Follow the API requests made by tests to the FastAPI route handlers serving them.
//!
//! Nothing references a route handler by name: a test reaches it by sending a request through
//! an HTTP client. This adds those dependencies to the import graph in three steps:
//!
//! - *Routes* are functions decorated with `@router.get("/path")` and alike. Their full paths
//!   are put together from the prefixes of the router and of the `include_router` calls
//!   leading from an application to it.
//! - *Clients* are instances of the clients of httpx, the `TestClient` of Starlette and
//!   FastAPI, and their subclasses in the workspace. A name holds a client when
//!   it is assigned one, is a parameter filled in by a fixture providing one, is annotated as
//!   one, or is passed one by a caller.
//! - *Requests* are calls like `client.get("/items/1")` on such a name. A request depends on
//!   the handlers of the routes its method and URL match.
//!
//! Whenever a request cannot be told, because the URL is computed or the client is handed to
//! code that is not followed, the code depends on the handlers of all routes instead.

use std::collections::{BTreeSet, HashMap, HashSet};

use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{
    Arguments, Expr, ExprCall, ExprContext, ExprList, ExprSubscript, ExprTuple, FStringPartRef,
    InterpolatedStringElement, Operator, Stmt, StmtClassDef, StmtFunctionDef,
};

use ruff_source_file::LineIndex;
use ruff_text_size::{Ranged, TextRange, TextSize};

use super::imports::{Graph, ModuleId, NodeKey, attribute_path};
use super::pytest::Collection;
use super::{ChangedFile, pytest};

/// A dotted name, `name.a.b`, as the name and its attributes.
type DottedName = (String, Vec<String>);

/// The decorators registering a route for a single HTTP method.
const ROUTE_METHODS: [&str; 8] = [
    "delete", "get", "head", "options", "patch", "post", "put", "trace",
];

/// Whether `name` is a method of a client that sends a request.
fn is_request_method(name: &str) -> bool {
    ROUTE_METHODS.contains(&name)
        || matches!(name, "request" | "send" | "stream" | "websocket_connect")
}

/// The decorators registering code that may run for any request.
const HOOK_DECORATORS: [&str; 3] = ["exception_handler", "middleware", "on_event"];

/// Methods of clients that do not send a request. Other methods that are not known may be
/// added by a subclass to send requests of its own.
const QUIET_CLIENT_METHODS: [&str; 5] = [
    "aclose",
    "build_request",
    "close",
    "__enter__",
    "__aenter__",
];

/// Functions a client can be passed to without them using it.
const QUIET_FUNCTIONS: [&str; 6] = ["bool", "id", "isinstance", "print", "repr", "type"];

/// Hosts in absolute URLs that stand for the application under test.
const TEST_HOSTS: [&str; 5] = [
    "127.0.0.1",
    "localhost",
    "test",
    "testserver",
    "testserver.local",
];

/// A piece of a string put together from literals and other values.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    Literal(String),
    /// A name that may be a string constant of some module.
    Name(DottedName),
    /// A parameter of the function the string is put together in.
    Parameter(String),
    /// The result of calling a function, which may return a string put together from its
    /// arguments.
    Call {
        callee: DottedName,
        arguments: Vec<(Slot, Vec<Part>)>,
    },
    /// One of a number of strings, as the variable of a loop over a list of strings is.
    OneOf(Vec<Vec<Part>>),
    /// The rest of a string that is known to start with what is before, whatever follows.
    Rest,
    /// A value that is not known.
    Wildcard,
}

/// The strings `parts` may be, with one of the strings chosen for each [`Part::OneOf`].
fn alternatives(parts: &[Part]) -> Vec<Vec<Part>> {
    let mut all = vec![Vec::new()];
    for part in parts {
        match part {
            // Too many combinations are not told apart.
            Part::OneOf(options) if all.len() * options.len() <= 64 => {
                let options: Vec<_> = options
                    .iter()
                    .flat_map(|parts| alternatives(parts))
                    .collect();
                all = all
                    .iter()
                    .flat_map(|start| {
                        options
                            .iter()
                            .map(move |option| [&start[..], option].concat())
                    })
                    .collect();
            }
            Part::OneOf(_) => all.iter_mut().for_each(|all| all.push(Part::Wildcard)),
            part => all.iter_mut().for_each(|all| all.push(part.clone())),
        }
    }
    all
}

/// The URL of a request.
#[derive(Debug)]
enum Url {
    Parts(Vec<Part>),
    /// The URL of the route with a name, from `url_path_for("name")`.
    RouteName(String),
}

/// A `FastAPI(...)` or `APIRouter(...)`.
#[derive(Debug, Clone)]
struct Router {
    is_app: bool,
    /// The prefix of the paths of its routes.
    prefix: Vec<Part>,
    /// The names in its `dependencies`, which apply to all routes beneath it.
    dependencies: Vec<DottedName>,
}

/// A name at the top level of a module assigned the result of a call, which is a router when
/// the class called is one.
#[derive(Debug)]
struct RouterCandidate {
    class: DottedName,
    /// Whether the class is `FastAPI`, and otherwise `APIRouter`, by its name. `None` for
    /// other classes, which may derive from those.
    is_app: Option<bool>,
    prefix: Vec<Part>,
    dependencies: Vec<DottedName>,
}

/// The function handling the requests of a route.
#[derive(Debug)]
enum Handler {
    /// A symbol of the module registering the route.
    Symbol(String),
    /// A function passed to `add_api_route` and alike.
    Reference(DottedName),
}

#[derive(Debug)]
struct Route {
    handler: Handler,
    /// The symbol of the module registering the route, or `None` for the body of the module.
    owner: Option<String>,
    /// The router the route is registered with, when it has a name.
    router: Option<DottedName>,
    /// Whether the router is created in the function registering the route. Its routes are
    /// served by an application that is only reached through that function.
    is_local: bool,
    /// The HTTP methods of the route, or `None` when they are not literals.
    methods: Option<Vec<String>>,
    /// The path of the route within its router, or `None` when it is not a literal.
    path: Option<String>,
    name: String,
}

/// What a router is included into.
#[derive(Debug)]
enum Parent {
    /// A router defined at the top level of some module.
    Global(DottedName),
    /// A router created in the function including the router.
    Local(Router),
    Unknown,
}

/// `parent.include_router(child, prefix=...)` or `parent.mount(prefix, child)`.
#[derive(Debug)]
struct Include {
    parent: Parent,
    child: DottedName,
    prefix: Vec<Part>,
    /// The names in its `dependencies`, which apply to all routes of the router.
    dependencies: Vec<DottedName>,
    /// The symbol of the module the call is part of, or `None` for the body of the module.
    owner: Option<String>,
}

/// A call that may create a client.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Source {
    callee: DottedName,
    /// Whether requests of a client created by the call are relative to the root of the
    /// application, which they are not when `base_url` has a path of its own.
    rooted: bool,
    /// Whether the arguments show that the client sends its requests to an application in
    /// the process instead of over the network: an `app` or `transport` argument, or a
    /// `base_url` on a test host.
    in_process: bool,
    /// The application the client sends its requests to, when it is given by name.
    app: Option<DottedName>,
    /// The arguments that may be clients, which a function may return.
    arguments: Vec<(Slot, ClientExpr)>,
}

/// An expression that may evaluate to a client.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ClientExpr {
    Name(String),
    /// A call of a function or class, or of a method of a name: `TestClient(app)` or
    /// `client.with_token(token)`.
    Call(Source),
    /// A call of a method of what another expression evaluates to:
    /// `create_client().with_token(token)`.
    Method(Box<ClientExpr>, String),
    /// A tuple, with the elements that may be clients: `(client, token)`.
    Tuple(Vec<Option<ClientExpr>>),
    /// The element at an index of the tuple another expression evaluates to: `pair[0]`, or
    /// `client` of `client, token = pair`.
    Item(Box<ClientExpr>, usize),
}

/// The strings passed as arguments of a call.
type PassedStrings = Vec<(Slot, Vec<Part>)>;

/// The argument of a call a value is passed as.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Slot {
    Position(usize),
    Keyword(String),
}

/// A use of an expression that may be a client, other than sending a request with it.
#[derive(Debug)]
enum Use {
    /// Passed to a call of `callee`.
    Argument { callee: DottedName, slot: Slot },
    /// Anything that may let other code use the value.
    Escape,
}

/// `receiver.get(url)` and alike.
#[derive(Debug)]
struct Request {
    receiver: ClientExpr,
    /// The method of the client that is called, like `get` or `request`.
    attribute: String,
    /// The HTTP method, or `None` when it is not a literal.
    method: Option<String>,
    url: Url,
}

/// A function, or the statements at the top level of a module, searched for clients.
#[derive(Debug, Default)]
struct Scope {
    /// The symbol of the module the code is part of, or `None` for the body of the module.
    symbol: Option<String>,
    /// The name of the function, when it is defined at the top level of the module.
    function: Option<String>,
    /// For methods: the class they belong to.
    method_of: Option<Method>,
    /// Whether pytest fills in the parameters with fixtures.
    injected: bool,
    /// The parameters given values by `parametrize` instead.
    parametrized: Vec<String>,
    /// Those given a fixture by it, as `lf("name")`: the parameter and the fixture.
    lazy_fixtures: Vec<(String, String)>,
    /// The calls of functions of the module and of what it imports, with the strings passed
    /// as arguments, or `None` when it is not known which arguments are passed.
    calls: Vec<(DottedName, Option<PassedStrings>)>,
    /// The parameters and the names in their annotations.
    parameters: Vec<(String, Vec<DottedName>)>,
    return_annotation: Vec<DottedName>,
    /// All names assigned in the scope, which hide the names of the module.
    locals: HashSet<String>,
    /// Names assigned an expression that may be a client.
    sources: Vec<(String, ClientExpr)>,
    requests: Vec<Request>,
    uses: Vec<(ClientExpr, Use)>,
    /// Methods called on expressions that may be clients, other than to send a request.
    method_calls: Vec<(ClientExpr, String)>,
    returns: Vec<ClientExpr>,
    /// Expressions that may be clients and are not assigned to a name.
    unbound: Vec<ClientExpr>,
    /// The elements of tuples that may be clients. The tuples they may be themselves are not
    /// followed.
    elements: Vec<ClientExpr>,
    /// The names imported inside the function, as the level and module of the import and the
    /// name imported.
    imports: HashMap<String, (u32, Option<String>, String)>,
    /// The strings returned by the function.
    string_returns: Vec<Vec<Part>>,
    /// Whether the function returns anything else.
    returns_other: bool,
}

impl Scope {
    /// The string the function returns, when that is all it returns.
    fn string_return(&self) -> Option<&[Part]> {
        match self.string_returns.as_slice() {
            [returned] if !self.returns_other => Some(returned),
            _ => None,
        }
    }
}

/// A method of a class at the top level of a module.
#[derive(Debug)]
struct Method {
    class: String,
    name: String,
    /// The name of the first parameter, the instance the method is called on.
    instance: String,
}

/// A class at the top level of a module.
#[derive(Debug, Default)]
struct Class {
    bases: Vec<DottedName>,
    /// Its methods and the names in their return annotations.
    methods: Vec<(String, Vec<DottedName>)>,
    /// Whether it is created with a parameter named `app`.
    takes_app: bool,
}

/// The routes, routers and client usage of a module.
#[derive(Debug, Default)]
pub(super) struct ApiInfo {
    /// Names at the top level of the module that may be routers.
    routers: HashMap<String, RouterCandidate>,
    routes: Vec<Route>,
    /// The symbols holding middleware, exception handlers and event handlers.
    hooks: Vec<String>,
    includes: Vec<Include>,
    /// String constants at the top level of the module.
    constants: HashMap<String, Vec<Part>>,
    /// Lists of strings at the top level of the module that are only looped over.
    string_lists: HashMap<String, Vec<Vec<Part>>>,
    /// The functions defined at the top level of the module.
    function_names: HashSet<String>,
    /// Names of the module used in another way than being called, as in `retry(send)`.
    values: HashSet<DottedName>,
    /// The classes at the top level of the module.
    classes: HashMap<String, Class>,
    /// Names bound at the top level of the module that may hold a client.
    names: HashSet<String>,
    /// The scopes of the functions defined at the top level of the module.
    functions: HashMap<String, usize>,
    scopes: Vec<Scope>,
    /// Where routes are registered: route decorators, routers and calls including routers.
    registered: Vec<TextRange>,
    /// The first and last line of each of those.
    registrations: Vec<(u32, u32)>,
}

fn string_literal(expr: &Expr) -> Option<String> {
    match expr {
        Expr::StringLiteral(string) => Some(string.value.to_str().to_string()),
        _ => None,
    }
}

/// The index of `subscript` when it is a literal, as in `pair[0]`.
fn literal_index(subscript: &ExprSubscript) -> Option<usize> {
    match &*subscript.slice {
        Expr::NumberLiteral(number) => number.value.as_int()?.as_usize(),
        _ => None,
    }
}

fn strip_await(expr: &Expr) -> &Expr {
    match expr {
        Expr::Await(awaited) => &awaited.value,
        other => other,
    }
}

/// The names of the classes a function returns instances of by its return annotation, also
/// through a generator or as an optional value: `TestClient` for `Iterator[TestClient]` and
/// `TestClient | None`, but not for `tuple[TestClient, str]`.
fn returned_class_names(annotation: Option<&Expr>) -> Vec<DottedName> {
    fn collect(annotation: &Expr, names: &mut Vec<DottedName>) {
        match annotation {
            Expr::BinOp(union) if union.op == Operator::BitOr => {
                collect(&union.left, names);
                collect(&union.right, names);
            }
            Expr::Subscript(subscript) => {
                let Some((name, path)) = attribute_path(&subscript.value) else {
                    return;
                };
                let arguments = match &*subscript.slice {
                    Expr::Tuple(tuple) => tuple.elts.as_slice(),
                    argument => std::slice::from_ref(argument),
                };
                let yielded = match path.last().unwrap_or(&name).as_str() {
                    "Annotated" | "AsyncGenerator" | "AsyncIterable" | "AsyncIterator"
                    | "Awaitable" | "Generator" | "Iterable" | "Iterator" | "Optional" => {
                        arguments.first()
                    }
                    "Coroutine" => arguments.last(),
                    "Union" => {
                        for argument in arguments {
                            collect(argument, names);
                        }
                        None
                    }
                    _ => None,
                };
                if let Some(yielded) = yielded {
                    collect(yielded, names);
                }
            }
            Expr::StringLiteral(string) => {
                // A forward reference, which may be a union.
                for class in string.value.to_str().split('|') {
                    let mut segments = class.trim().split('.').map(str::to_string);
                    if let Some(name) = segments.next() {
                        names.push((name, segments.collect()));
                    }
                }
            }
            other => names.extend(attribute_path(other)),
        }
    }
    let mut names = Vec::new();
    if let Some(annotation) = annotation {
        collect(annotation, &mut names);
    }
    names
}

/// The names in a type annotation, such as `TestClient` in `Iterator[TestClient]`.
fn annotation_names(annotation: Option<&Expr>) -> Vec<DottedName> {
    struct Names(Vec<DottedName>);
    impl<'ast> Visitor<'ast> for Names {
        fn visit_expr(&mut self, expr: &'ast Expr) {
            if let Some(name) = attribute_path(expr) {
                self.0.push(name);
            } else if let Expr::StringLiteral(string) = expr {
                // A forward reference, which is followed when it is a plain name.
                let mut segments = string.value.to_str().split('.').map(str::to_string);
                if let Some(name) = segments.next() {
                    self.0.push((name, segments.collect()));
                }
            } else {
                visitor::walk_expr(self, expr);
            }
        }
    }
    let mut names = Names(Vec::new());
    if let Some(annotation) = annotation {
        names.visit_expr(annotation);
    }
    names.0
}

/// The names a string expression may use.
#[derive(Clone, Copy)]
struct StringNames<'a> {
    /// The strings assigned to local names.
    strings: &'a HashMap<String, Vec<Part>>,
    /// The parameters of the function the expression is in.
    parameters: &'a HashSet<String>,
    /// All local names, which are not constants of the module.
    locals: &'a HashSet<String>,
    /// The lists of strings held by local names, and by names of the module.
    lists: &'a HashMap<String, Vec<Vec<Part>>>,
    module_lists: &'a HashMap<String, Vec<Vec<Part>>>,
    /// What asserts tell about the strings names and attributes hold.
    asserted: &'a HashMap<DottedName, Vec<Vec<Part>>>,
}

/// The pieces of a string expression at the top level of a module.
fn constant_parts(expr: &Expr) -> Vec<Part> {
    string_parts(
        expr,
        StringNames {
            strings: &HashMap::new(),
            parameters: &HashSet::new(),
            locals: &HashSet::new(),
            lists: &HashMap::new(),
            module_lists: &HashMap::new(),
            asserted: &HashMap::new(),
        },
    )
}

/// The pieces of a string expression.
fn string_parts(expr: &Expr, names: StringNames) -> Vec<Part> {
    // An assert tells what the name or attribute holds.
    if let Some(strings) = attribute_path(expr).and_then(|name| names.asserted.get(&name)) {
        return match strings.as_slice() {
            [string] => string.clone(),
            strings => vec![Part::OneOf(strings.to_vec())],
        };
    }
    match expr {
        Expr::StringLiteral(string) => vec![Part::Literal(string.value.to_str().to_string())],
        Expr::FString(fstring) => {
            let mut parts = Vec::new();
            for part in fstring.value.iter() {
                match part {
                    FStringPartRef::Literal(literal) => {
                        parts.push(Part::Literal(literal.value.to_string()));
                    }
                    FStringPartRef::FString(fstring) => {
                        for element in &fstring.elements {
                            match element {
                                InterpolatedStringElement::Literal(literal) => {
                                    parts.push(Part::Literal(literal.value.to_string()));
                                }
                                InterpolatedStringElement::Interpolation(interpolation) => {
                                    parts.extend(string_parts(&interpolation.expression, names));
                                }
                            }
                        }
                    }
                }
            }
            parts
        }
        Expr::BinOp(binary) if binary.op == Operator::Add => {
            let mut parts = string_parts(&binary.left, names);
            parts.extend(string_parts(&binary.right, names));
            parts
        }
        Expr::Await(awaited) => string_parts(&awaited.value, names),
        // `"/a" if condition else "/b"` is either of the strings.
        Expr::If(conditional) => vec![Part::OneOf(vec![
            string_parts(&conditional.body, names),
            string_parts(&conditional.orelse, names),
        ])],
        Expr::Name(name) => {
            let name = name.id.as_str();
            match names.strings.get(name) {
                Some(parts) => parts.clone(),
                None if names.parameters.contains(name) => {
                    vec![Part::Parameter(name.to_string())]
                }
                None if names.locals.contains(name) => vec![Part::Wildcard],
                None => vec![Part::Name((name.to_string(), Vec::new()))],
            }
        }
        Expr::Attribute(_) => match attribute_path(expr) {
            Some((name, _)) if names.locals.contains(&name) => vec![Part::Wildcard],
            Some(name) => vec![Part::Name(name)],
            None => vec![Part::Wildcard],
        },
        Expr::Call(call) => match &*call.func {
            // `"/items/{}".format(item_id)`
            Expr::Attribute(attribute) if attribute.attr.as_str() == "format" => {
                string_parts(&attribute.value, names)
                    .into_iter()
                    .flat_map(|part| match part {
                        Part::Literal(literal) => format_placeholders(&literal),
                        other => vec![other],
                    })
                    .collect()
            }
            // A function that may put a string together from its arguments.
            callee => match attribute_path(callee) {
                Some(callee) if !names.locals.contains(&callee.0) => {
                    let positional = call
                        .arguments
                        .args
                        .iter()
                        .enumerate()
                        .map(|(position, argument)| (Slot::Position(position), argument));
                    let keywords = call.arguments.keywords.iter().filter_map(|keyword| {
                        let name = keyword.arg.as_ref()?.id.to_string();
                        Some((Slot::Keyword(name), &keyword.value))
                    });
                    vec![Part::Call {
                        callee,
                        arguments: positional
                            .chain(keywords)
                            .map(|(slot, argument)| (slot, string_parts(argument, names)))
                            .collect(),
                    }]
                }
                _ => vec![Part::Wildcard],
            },
        },
        // `paths[0]` is that string of a list of strings, and `paths[index]` any of them.
        Expr::Subscript(subscript) => {
            let elements = match &*subscript.value {
                Expr::Name(list) => {
                    let list = list.id.as_str();
                    let of_module = (!names.locals.contains(list))
                        .then(|| names.module_lists.get(list))
                        .flatten();
                    names.lists.get(list).or(of_module)
                }
                _ => None,
            };
            match (elements, literal_index(subscript)) {
                (Some(elements), Some(index)) => {
                    elements.get(index).cloned().unwrap_or(vec![Part::Wildcard])
                }
                (Some(elements), None) => vec![Part::OneOf(elements.clone())],
                (None, _) => vec![Part::Wildcard],
            }
        }
        _ => vec![Part::Wildcard],
    }
}

/// Replace the `{...}` placeholders of a format string with wildcards.
fn format_placeholders(literal: &str) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut rest = literal;
    while let Some(start) = rest.find('{') {
        let Some(length) = rest[start..].find('}') else {
            break;
        };
        parts.push(Part::Literal(rest[..start].to_string()));
        parts.push(Part::Wildcard);
        rest = &rest[start + length + 1..];
    }
    parts.push(Part::Literal(rest.to_string()));
    parts
}

/// Whether a string expression can be put together from literals and names.
fn is_string_expr(expr: &Expr) -> bool {
    match expr {
        Expr::StringLiteral(_) | Expr::FString(_) => true,
        Expr::BinOp(binary) => {
            binary.op == Operator::Add
                && (is_string_expr(&binary.left) || is_string_expr(&binary.right))
        }
        Expr::If(conditional) => {
            is_string_expr(&conditional.body) || is_string_expr(&conditional.orelse)
        }
        _ => false,
    }
}

/// Whether requests of a client created with `arguments` are relative to the root of the
/// application: there is no `base_url`, or it is a literal URL without a path.
fn is_rooted(arguments: &Arguments) -> bool {
    let Some(base_url) = arguments.find_keyword("base_url") else {
        return true;
    };
    string_literal(&base_url.value).is_some_and(|url| {
        let rest = url.split_once("://").map_or(url.as_str(), |(_, rest)| rest);
        rest.split_once('/')
            .is_none_or(|(_, path)| path.trim_matches('/').is_empty())
    })
}

/// The names referenced by an expression.
fn referenced_names(expr: &Expr) -> Vec<DottedName> {
    struct Names(Vec<DottedName>);
    impl<'ast> Visitor<'ast> for Names {
        fn visit_expr(&mut self, expr: &'ast Expr) {
            match attribute_path(expr) {
                Some(name) => self.0.push(name),
                None => visitor::walk_expr(self, expr),
            }
        }
    }
    let mut names = Names(Vec::new());
    names.visit_expr(expr);
    names.0
}

/// Whether `call` is `FastAPI(...)`, and otherwise whether it is `APIRouter(...)`.
fn router_class(call: &ExprCall) -> Option<bool> {
    let (name, path) = attribute_path(&call.func)?;
    match path.last().unwrap_or(&name).as_str() {
        "FastAPI" => Some(true),
        "APIRouter" => Some(false),
        _ => None,
    }
}

/// The `dependencies` of a `FastAPI(...)` or `APIRouter(...)` call. For routers at the top
/// level of a module, these are dependencies of the routes beneath the router instead of the
/// router itself.
pub(super) fn router_dependencies(call: &ExprCall) -> Option<&Expr> {
    router_class(call)?;
    Some(&call.arguments.find_keyword("dependencies")?.value)
}

/// The arguments of `parent.include_router(child, ...)` or `parent.mount(path, child)`.
pub(super) struct IncludeArguments<'a> {
    /// The router included, which what includes it does not depend on: the routes of the
    /// router do.
    pub(super) child: &'a Expr,
    prefix: Option<&'a Expr>,
    /// The `dependencies`, which are dependencies of the routes of the router instead of the
    /// code including it.
    pub(super) dependencies: Option<&'a Expr>,
}

pub(super) fn include_arguments(call: &ExprCall) -> Option<IncludeArguments<'_>> {
    let Expr::Attribute(attribute) = &*call.func else {
        return None;
    };
    let arguments = &call.arguments;
    let include = match attribute.attr.as_str() {
        "include_router" => IncludeArguments {
            child: arguments.find_argument_value("router", 0)?,
            prefix: arguments.find_argument_value("prefix", 1),
            dependencies: arguments
                .find_keyword("dependencies")
                .map(|dependencies| &dependencies.value),
        },
        "mount" => IncludeArguments {
            child: arguments.find_argument_value("app", 1)?,
            prefix: arguments.find_argument_value("path", 0),
            dependencies: None,
        },
        _ => return None,
    };
    // Only routers that have a name can be followed to their routes.
    attribute_path(include.child)?;
    Some(include)
}

/// The function `call` registers as the handler of a route, if it is a call like
/// `router.add_api_route(path, endpoint)`. What registers the route does not depend on the
/// handler: requests for the route do.
pub(super) fn added_route_endpoint(call: &ExprCall) -> Option<&Expr> {
    let Expr::Attribute(attribute) = &*call.func else {
        return None;
    };
    if !matches!(
        attribute.attr.as_str(),
        "add_api_route" | "add_route" | "add_api_websocket_route" | "add_websocket_route"
    ) {
        return None;
    }
    let arguments = &call.arguments;
    let endpoint = arguments
        .find_argument_value("endpoint", 1)
        .or_else(|| arguments.find_keyword("route").map(|route| &route.value))?;
    // Only functions that have a name can be followed.
    attribute_path(endpoint)?;
    Some(endpoint)
}

/// The HTTP methods given by a `methods=[...]` argument, defaulting to `GET`, or `None` when
/// they are not literals.
fn methods_argument(arguments: &Arguments) -> Option<Vec<String>> {
    match arguments.find_keyword("methods") {
        None => Some(vec!["GET".to_string()]),
        Some(methods) => match &methods.value {
            Expr::List(list) => list
                .elts
                .iter()
                .map(|method| string_literal(method).map(|method| method.to_uppercase()))
                .collect(),
            _ => None,
        },
    }
}

/// The router created by `call`, if it is `FastAPI(...)` or `APIRouter(...)`. `hidden` are the
/// local names, which are not constants of the module.
fn router_from_call(call: &ExprCall, hidden: &HashSet<String>) -> Option<Router> {
    let is_app = router_class(call)?;
    // Applications have no prefix; `root_path` only affects generated URLs.
    let prefix = call
        .arguments
        .find_keyword("prefix")
        .filter(|_| !is_app)
        .map(|prefix| {
            string_parts(
                &prefix.value,
                StringNames {
                    strings: &HashMap::new(),
                    parameters: &HashSet::new(),
                    locals: hidden,
                    lists: &HashMap::new(),
                    module_lists: &HashMap::new(),
                    asserted: &HashMap::new(),
                },
            )
        })
        .unwrap_or_default();
    Some(Router {
        is_app,
        prefix,
        dependencies: router_dependencies(call)
            .map(referenced_names)
            .unwrap_or_default(),
    })
}

/// Whether a transport sends requests over the network, or answers them itself.
fn is_network_transport(transport: &Expr) -> bool {
    let Expr::Call(call) = transport else {
        return false;
    };
    attribute_path(&call.func).is_some_and(|(name, path)| {
        matches!(
            path.last().unwrap_or(&name).as_str(),
            "AsyncHTTPTransport" | "HTTPTransport" | "MockTransport"
        )
    })
}

/// The call `call` of `callee`, as something that may create a client.
fn source(call: &ExprCall, callee: DottedName) -> Source {
    let arguments = &call.arguments;
    let app = arguments.find_keyword("app").map(|app| &app.value);
    let transport = arguments
        .find_keyword("transport")
        .map(|transport| &transport.value);
    let on_test_host = arguments
        .find_keyword("base_url")
        .and_then(|base_url| string_literal(&base_url.value))
        .is_some_and(|url| {
            let rest = url.split_once("://").map_or(url.as_str(), |(_, rest)| rest);
            let host = rest.split(['/', ':']).next().unwrap_or(rest);
            TEST_HOSTS.contains(&host)
        });
    // The application is given as `app`, to the transport, or as the first argument.
    let transport_app = match transport {
        Some(Expr::Call(transport)) => transport.arguments.find_argument_value("app", 0),
        _ => None,
    };
    Source {
        callee,
        rooted: is_rooted(arguments),
        in_process: app.is_some()
            || transport.is_some_and(|transport| !is_network_transport(transport))
            || on_test_host,
        app: app
            .or(transport_app)
            .or_else(|| arguments.find_positional(0))
            .and_then(attribute_path),
        arguments: Vec::new(),
    }
}

/// Collects all names assigned in a function, including its parameters.
#[derive(Default)]
struct AssignedNames(HashSet<String>);

impl<'ast> Visitor<'ast> for AssignedNames {
    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        match stmt {
            Stmt::FunctionDef(function) => self.function(function),
            Stmt::Import(import) => {
                self.0.extend(import.names.iter().map(|alias| {
                    let name = alias.asname.as_ref().unwrap_or(&alias.name).id.as_str();
                    name.split('.').next().unwrap_or(name).to_string()
                }));
            }
            Stmt::ImportFrom(import) => {
                self.0.extend(
                    import
                        .names
                        .iter()
                        .map(|alias| alias.asname.as_ref().unwrap_or(&alias.name).id.to_string()),
                );
            }
            _ => {}
        }
        visitor::walk_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        if let Expr::Name(name) = expr
            && name.ctx != ExprContext::Load
        {
            self.0.insert(name.id.to_string());
        }
        visitor::walk_expr(self, expr);
    }
}

impl AssignedNames {
    fn function(&mut self, function: &StmtFunctionDef) {
        let parameters = &function.parameters;
        self.0.extend(
            parameters
                .posonlyargs
                .iter()
                .chain(&parameters.args)
                .chain(&parameters.kwonlyargs)
                .map(|parameter| &parameter.parameter)
                .chain(parameters.vararg.as_deref())
                .chain(parameters.kwarg.as_deref())
                .map(|parameter| parameter.name.id.to_string()),
        );
    }
}

/// Finds the names that are assigned once and otherwise only looped over, like `paths` in
/// `paths = ["/a", "/b"]` followed by `for path in paths:`. Such a name holds what it is
/// assigned wherever it is looped over.
#[derive(Default)]
struct LoopedNames {
    assignments: HashMap<String, usize>,
    used: HashSet<String>,
}

impl<'ast> Visitor<'ast> for LoopedNames {
    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        match stmt {
            Stmt::For(for_stmt) if for_stmt.iter.is_name_expr() => {
                self.visit_expr(&for_stmt.target);
                self.visit_body(&for_stmt.body);
                self.visit_body(&for_stmt.orelse);
            }
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_comprehension(&mut self, comprehension: &'ast ruff_python_ast::Comprehension) {
        if !comprehension.iter.is_name_expr() {
            self.visit_expr(&comprehension.iter);
        }
        self.visit_expr(&comprehension.target);
        for condition in &comprehension.ifs {
            self.visit_expr(condition);
        }
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        match expr {
            Expr::Name(name) => match name.ctx {
                ExprContext::Load => {
                    self.used.insert(name.id.to_string());
                }
                _ => *self.assignments.entry(name.id.to_string()).or_default() += 1,
            },
            // Reading an element, as in `paths[0]`, leaves what the name holds as it is.
            Expr::Subscript(subscript)
                if subscript.ctx == ExprContext::Load && subscript.value.is_name_expr() =>
            {
                return self.visit_expr(&subscript.slice);
            }
            // So does `len(paths)`.
            Expr::Call(call) => {
                let is_len = matches!(&*call.func, Expr::Name(name) if name.id.as_str() == "len");
                if let (true, [Expr::Name(_)]) = (is_len, &*call.arguments.args) {
                    return;
                }
            }
            _ => {}
        }
        visitor::walk_expr(self, expr);
    }
}

impl LoopedNames {
    fn of(body: &[Stmt]) -> HashSet<String> {
        let mut names = Self::default();
        names.visit_body(body);
        let used = names.used;
        names
            .assignments
            .into_iter()
            .filter(|(name, assignments)| *assignments == 1 && !used.contains(name))
            .map(|(name, _)| name)
            .collect()
    }
}

/// Finds what the asserts of a function tell about the strings its names and attributes
/// hold: `assert path.startswith("/items")`, `assert path == "/items"` and
/// `assert path in ("/items", "/health")`. A test passes only when its asserts hold, so the
/// strings are what the asserts say wherever the test passes.
///
/// Only asserts that are reached whenever the function runs to its end are read: those at
/// its top level and in `with` blocks, and not those in branches, loops or nested functions.
#[derive(Default)]
struct Asserted {
    strings: HashMap<DottedName, Vec<Vec<Part>>>,
    assignments: HashMap<String, usize>,
    /// How many branches, loops and definitions the statement being read is in.
    nesting: usize,
}

impl<'ast> Visitor<'ast> for Asserted {
    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        match stmt {
            Stmt::Assert(assert) if self.nesting == 0 => {
                if let Some((name, strings)) = Self::read(&assert.test) {
                    self.strings.entry(name).or_insert(strings);
                }
                visitor::walk_stmt(self, stmt);
            }
            Stmt::Assert(_) | Stmt::With(_) => visitor::walk_stmt(self, stmt),
            Stmt::If(_)
            | Stmt::For(_)
            | Stmt::While(_)
            | Stmt::Try(_)
            | Stmt::Match(_)
            | Stmt::FunctionDef(_)
            | Stmt::ClassDef(_) => {
                self.nesting += 1;
                visitor::walk_stmt(self, stmt);
                self.nesting -= 1;
            }
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        if let Expr::Name(name) = expr
            && name.ctx != ExprContext::Load
        {
            *self.assignments.entry(name.id.to_string()).or_default() += 1;
        }
        visitor::walk_expr(self, expr);
    }
}

impl Asserted {
    /// The name or attribute `test` is about, and the strings it tells it may be.
    fn read(test: &Expr) -> Option<(DottedName, Vec<Vec<Part>>)> {
        let literals = |expr: &Expr| -> Option<Vec<String>> {
            match expr {
                Expr::Tuple(ExprTuple { elts, .. }) | Expr::List(ExprList { elts, .. }) => {
                    elts.iter().map(string_literal).collect()
                }
                Expr::Set(set) => set.elts.iter().map(string_literal).collect(),
                expr => Some(vec![string_literal(expr)?]),
            }
        };
        match test {
            // `path.startswith("/items")`, also with a tuple of strings.
            Expr::Call(call) => {
                let Expr::Attribute(method) = &*call.func else {
                    return None;
                };
                let [start] = &*call.arguments.args else {
                    return None;
                };
                if method.attr.as_str() != "startswith" || !call.arguments.keywords.is_empty() {
                    return None;
                }
                let strings = literals(start)?
                    .into_iter()
                    .map(|start| vec![Part::Literal(start), Part::Rest])
                    .collect();
                Some((attribute_path(&method.value)?, strings))
            }
            Expr::Compare(compare) => {
                let ([operator], [left, right]) = (&*compare.ops, &*compare.operands) else {
                    return None;
                };
                let literal = |string: String| vec![Part::Literal(string)];
                match operator {
                    // `path == "/items"`, either way around.
                    ruff_python_ast::CmpOp::Eq => {
                        let (name, string) = match (string_literal(left), string_literal(right)) {
                            (None, Some(string)) => (left, string),
                            (Some(string), None) => (right, string),
                            _ => return None,
                        };
                        Some((attribute_path(name)?, vec![literal(string)]))
                    }
                    // `path in ("/items", "/health")`
                    ruff_python_ast::CmpOp::In if !right.is_string_literal_expr() => {
                        let strings = literals(right)?.into_iter().map(literal).collect();
                        Some((attribute_path(left)?, strings))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// What the asserts in `body` tell. Names assigned more than once are left out, as an
    /// assert only tells what they hold where it is.
    fn of(body: &[Stmt]) -> HashMap<DottedName, Vec<Vec<Part>>> {
        let mut asserted = Self::default();
        asserted.visit_body(body);
        let assignments = asserted.assignments;
        asserted
            .strings
            .retain(|(name, _), _| assignments.get(name).is_none_or(|count| *count <= 1));
        asserted.strings
    }
}

/// Searches the code of a scope for routes, clients and requests.
struct Scanner<'i> {
    info: &'i mut ApiInfo,
    scope: Scope,
    /// Local names that may hold a client.
    candidates: HashSet<String>,
    /// Strings assigned to local names.
    strings: HashMap<String, Vec<Part>>,
    /// The names of the scope that are assigned once and otherwise only looped over.
    looped: HashSet<String>,
    /// Lists of strings assigned to those names.
    string_lists: HashMap<String, Vec<Vec<Part>>>,
    /// What asserts tell about the strings names and attributes of the scope hold.
    asserted: HashMap<DottedName, Vec<Vec<Part>>>,
    /// Dictionaries of methods sending requests assigned to those names, like
    /// `{"get": client.get, "post": client.post}`: the key, client and method of each.
    senders: HashMap<String, Vec<(String, ClientExpr, String)>>,
    /// Routers created in the scope.
    routers: HashMap<String, Router>,
    /// Whether the scope is the body of a class, where assigned names become attributes that
    /// are not followed.
    is_class_body: bool,
    /// The names of the parameters of the function.
    parameters: HashSet<String>,
    /// How many function definitions inside the scope the code being read is in.
    depth: usize,
}

impl Scanner<'_> {
    /// The pieces of a string expression of the scope.
    fn string_parts(&self, expr: &Expr) -> Vec<Part> {
        string_parts(
            expr,
            StringNames {
                strings: &self.strings,
                parameters: &self.parameters,
                locals: &self.scope.locals,
                lists: &self.string_lists,
                module_lists: &self.info.string_lists,
                asserted: &self.asserted,
            },
        )
    }

    /// Whether `name` may hold a client: a local name that is a parameter or assigned
    /// something that may be one, or a name of the module.
    fn is_candidate(&self, name: &str) -> bool {
        self.candidates.contains(name)
            || (!self.scope.locals.contains(name) && self.info.names.contains(name))
    }

    /// Whether `name` is a function of the module or a name it imports, and not hidden by a
    /// local name.
    fn is_of_module(&self, name: &str) -> bool {
        !self.scope.locals.contains(name)
            && (self.info.function_names.contains(name) || self.info.names.contains(name))
    }

    /// Record that `expr` is used as a value when it is a name of the module, as a function
    /// passed to other code is.
    fn note_value(&mut self, expr: &Expr) {
        if let Some((name, path)) = attribute_path(expr)
            && self.is_of_module(&name)
        {
            self.info.values.insert((name, path));
        }
    }

    /// Whether `name` is the instance a method is called on.
    fn is_self(&self, name: &str) -> bool {
        self.scope
            .method_of
            .as_ref()
            .is_some_and(|method| method.instance == name)
    }

    fn is_module(&self) -> bool {
        self.scope.symbol.is_none()
    }

    /// Register the routes and hooks `function` is decorated as.
    fn register(&mut self, function: &StmtFunctionDef) {
        // Code at the top level of a module runs when it is imported, which the tests
        // sending requests depend on anyway.
        let Some(symbol) = self.scope.symbol.clone() else {
            return;
        };
        for decorator in &function.decorator_list {
            let Expr::Call(call) = &decorator.expression else {
                continue;
            };
            let Expr::Attribute(attribute) = &*call.func else {
                continue;
            };
            let router = attribute_path(&attribute.value);
            // The routes of a router created in this function are served by an application
            // that is only reached through the function, which holds their handlers too.
            if router
                .as_ref()
                .is_some_and(|(name, _)| self.scope.locals.contains(name))
            {
                continue;
            }
            let kind = attribute.attr.as_str();
            if HOOK_DECORATORS.contains(&kind) {
                self.info.hooks.push(symbol.clone());
                continue;
            }
            let methods = if ROUTE_METHODS.contains(&kind) {
                Some(vec![kind.to_uppercase()])
            } else if kind == "websocket" {
                Some(vec!["WEBSOCKET".to_string()])
            } else if kind == "api_route" || kind == "route" {
                methods_argument(&call.arguments)
            } else {
                continue;
            };
            self.info.registered.push(decorator.range());
            self.info.routes.push(Route {
                handler: Handler::Symbol(symbol.clone()),
                owner: Some(symbol.clone()),
                router,
                is_local: false,
                methods,
                path: call
                    .arguments
                    .find_argument_value("path", 0)
                    .and_then(string_literal),
                name: call
                    .arguments
                    .find_keyword("name")
                    .and_then(|name| string_literal(&name.value))
                    .unwrap_or_else(|| function.name.id.to_string()),
            });
        }
    }

    /// The route registered by `call`, if it is `router.add_api_route(path, endpoint)` or
    /// alike.
    fn added_route(&self, call: &ExprCall) -> Option<Route> {
        let handler = attribute_path(added_route_endpoint(call)?)?;
        let Expr::Attribute(attribute) = &*call.func else {
            return None;
        };
        let arguments = &call.arguments;
        let methods = if attribute.attr.as_str().contains("websocket") {
            Some(vec!["WEBSOCKET".to_string()])
        } else {
            methods_argument(arguments)
        };
        let router = attribute_path(&attribute.value);
        Some(Route {
            owner: self.scope.symbol.clone(),
            is_local: router
                .as_ref()
                .is_some_and(|(name, _)| self.scope.locals.contains(name)),
            router,
            methods,
            path: arguments
                .find_argument_value("path", 0)
                .and_then(string_literal),
            name: arguments
                .find_keyword("name")
                .and_then(|name| string_literal(&name.value))
                .unwrap_or_else(|| handler.1.last().unwrap_or(&handler.0).clone()),
            handler: Handler::Reference(handler),
        })
    }

    /// The request sent by calling `method` of `receiver`, if it is a method like `get`.
    fn request(&self, receiver: ClientExpr, method: &str, call: &ExprCall) -> Option<Request> {
        let arguments = &call.arguments;
        let attribute = method.to_string();
        let (method, url) = match method {
            method if ROUTE_METHODS.contains(&method) => (
                Some(method.to_uppercase()),
                arguments.find_argument_value("url", 0),
            ),
            "request" | "stream" => (
                arguments
                    .find_argument_value("method", 0)
                    .and_then(string_literal)
                    .map(|method| method.to_uppercase()),
                arguments.find_argument_value("url", 1),
            ),
            "websocket_connect" | "aconnect_ws" | "connect_ws" => (
                Some("WEBSOCKET".to_string()),
                arguments.find_argument_value("url", 0),
            ),
            _ => return None,
        };
        let url = match url {
            None => Url::Parts(vec![Part::Wildcard]),
            Some(Expr::Call(call)) if matches!(&*call.func, Expr::Attribute(attribute) if attribute.attr.as_str() == "url_path_for") => {
                match call.arguments.find_positional(0).and_then(string_literal) {
                    Some(name) => Url::RouteName(name),
                    None => Url::Parts(vec![Part::Wildcard]),
                }
            }
            Some(url) => Url::Parts(self.string_parts(url)),
        };
        Some(Request {
            receiver,
            attribute,
            method,
            url,
        })
    }

    /// The router included by `call`, if it is `parent.include_router(child)` or
    /// `parent.mount(path, child)`.
    fn include(&self, call: &ExprCall) -> Option<Include> {
        let arguments = include_arguments(call)?;
        let Expr::Attribute(attribute) = &*call.func else {
            return None;
        };
        let parent = match attribute_path(&attribute.value) {
            Some((name, path)) if path.is_empty() && self.routers.contains_key(&name) => {
                Parent::Local(self.routers[&name].clone())
            }
            Some((name, _)) if self.scope.locals.contains(&name) => Parent::Unknown,
            Some(name) => Parent::Global(name),
            None => Parent::Unknown,
        };
        Some(Include {
            parent,
            child: attribute_path(arguments.child)?,
            prefix: arguments
                .prefix
                .map(|prefix| self.string_parts(prefix))
                .unwrap_or_default(),
            dependencies: arguments
                .dependencies
                .map(referenced_names)
                .unwrap_or_default(),
            owner: self.scope.symbol.clone(),
        })
    }

    /// Handle a call, returning the expression it is when its result may be a client. What
    /// becomes of the result is up to the caller.
    fn call(&mut self, call: &ExprCall) -> Option<ClientExpr> {
        if let Some(include) = self.include(call) {
            self.info.registered.push(call.range());
            self.info.includes.push(include);
        }
        if let Some(route) = self.added_route(call) {
            self.info.registered.push(call.range());
            self.info.routes.push(route);
        }

        if let Some(requests) = self
            .requests_by_key(call)
            .or_else(|| self.requests_by_name(call))
        {
            self.scope.requests.extend(requests);
            self.visit_arguments(&call.arguments);
            return None;
        }

        // A function or class, or a method of a name: `function(...)`, `module.function(...)`
        // or `client.method(...)`.
        if let Some(callee) = attribute_path(&call.func) {
            // `cast(Type, value)` is the value, and so is `await asyncio.wait_for(value, ...)`.
            let transparent = match callee.1.last().unwrap_or(&callee.0).as_str() {
                "cast" if callee.1.len() <= 1 => call.arguments.find_positional(1),
                "wait_for" if callee.1.len() <= 1 => call.arguments.find_positional(0),
                _ => None,
            };
            if let Some(value) = transparent {
                return match strip_await(value) {
                    Expr::Name(name) if self.is_candidate(name.id.as_str()) => {
                        Some(ClientExpr::Name(name.id.to_string()))
                    }
                    Expr::Call(inner) => self.call(inner),
                    other => {
                        self.visit_expr(other);
                        None
                    }
                };
            }
            if let Some(method) = callee.1.last() {
                // A client kept in an attribute of a client stands for the client itself.
                let on_name = callee.1.len() == 1 && self.is_candidate(&callee.0);
                let on_attribute = callee.1.len() == 2 && self.is_self(&callee.0);
                if on_name || on_attribute {
                    let receiver = ClientExpr::Name(callee.0.clone());
                    if let Some(request) = self.request(receiver.clone(), method, call) {
                        self.scope.requests.push(request);
                        self.visit_arguments(&call.arguments);
                        return None;
                    }
                    if on_name {
                        self.scope.method_calls.push((receiver, method.clone()));
                    }
                }
            }
            return Some(self.function_call(call, callee));
        }

        // A method of what another expression evaluates to: `create().method(...)`.
        let receiver = match &*call.func {
            Expr::Attribute(attribute) => match strip_await(&attribute.value) {
                Expr::Call(inner) => self.call(inner).map(|receiver| (receiver, &attribute.attr)),
                Expr::Subscript(_) => self
                    .value(&attribute.value)
                    .map(|receiver| (receiver, &attribute.attr)),
                other => {
                    self.visit_expr(other);
                    None
                }
            },
            other => {
                self.visit_expr(other);
                None
            }
        };
        let Some((receiver, method)) = receiver else {
            self.visit_arguments(&call.arguments);
            return None;
        };
        if let Some(request) = self.request(receiver.clone(), method.as_str(), call) {
            self.scope.requests.push(request);
            self.visit_arguments(&call.arguments);
            return None;
        }
        self.scope
            .method_calls
            .push((receiver.clone(), method.id.to_string()));
        self.visit_arguments(&call.arguments);
        Some(ClientExpr::Method(
            Box::new(receiver),
            method.id.to_string(),
        ))
    }

    /// Handle the arguments of a call of `callee`, returning the call as an expression.
    fn function_call(&mut self, call: &ExprCall, callee: DottedName) -> ClientExpr {
        // The strings passed to a function, which may send a request to one of them.
        if self.is_of_module(&callee.0) {
            let arguments = &call.arguments;
            let is_known = !arguments.args.iter().any(Expr::is_starred_expr)
                && arguments
                    .keywords
                    .iter()
                    .all(|keyword| keyword.arg.is_some());
            let positional = arguments.args.iter().enumerate();
            let positional = positional.map(|(position, value)| (Slot::Position(position), value));
            let keywords = arguments.keywords.iter().filter_map(|keyword| {
                Some((
                    Slot::Keyword(keyword.arg.as_ref()?.to_string()),
                    &keyword.value,
                ))
            });
            let strings = positional
                .chain(keywords)
                .map(|(slot, value)| (slot, self.string_parts(value)))
                .filter(|(_, parts)| *parts != [Part::Wildcard])
                .collect();
            self.scope
                .calls
                .push((callee.clone(), is_known.then_some(strings)));
        }
        if callee.1.is_empty() && QUIET_FUNCTIONS.contains(&callee.0.as_str()) {
            for argument in &call.arguments.args {
                if !matches!(argument, Expr::Name(_)) {
                    self.visit_expr(argument);
                }
            }
            return ClientExpr::Call(source(call, callee));
        }
        // `aconnect_ws(url, client)` of httpx-ws opens a WebSocket with the client.
        if matches!(
            callee.1.last().unwrap_or(&callee.0).as_str(),
            "aconnect_ws" | "connect_ws"
        ) && let Some(client) = call.arguments.find_argument_value("client", 1)
        {
            let receiver = match strip_await(client) {
                Expr::Name(name) if self.is_candidate(name.id.as_str()) => {
                    Some(ClientExpr::Name(name.id.to_string()))
                }
                Expr::Call(inner) => self.call(inner),
                _ => None,
            };
            if let Some(receiver) = receiver {
                let url = call.arguments.find_argument_value("url", 0);
                self.scope.requests.push(Request {
                    receiver,
                    attribute: "websocket_connect".to_string(),
                    method: Some("WEBSOCKET".to_string()),
                    url: Url::Parts(url.map_or(vec![Part::Wildcard], |url| self.string_parts(url))),
                });
                return ClientExpr::Call(source(call, callee));
            }
        }
        // Clients passed to a function are followed into it.
        let mut arguments = Vec::new();
        for (position, argument) in call.arguments.args.iter().enumerate() {
            let slot = Slot::Position(position);
            arguments.extend(
                self.argument(argument, &callee, slot.clone())
                    .map(|expr| (slot, expr)),
            );
        }
        for keyword in &call.arguments.keywords {
            match &keyword.arg {
                Some(name) => {
                    let slot = Slot::Keyword(name.id.to_string());
                    arguments.extend(
                        self.argument(&keyword.value, &callee, slot.clone())
                            .map(|expr| (slot, expr)),
                    );
                }
                None => self.visit_expr(&keyword.value),
            }
        }
        ClientExpr::Call(Source {
            arguments,
            ..source(call, callee)
        })
    }

    /// Handle an argument of a call of `callee`, returning the expression it is when it may
    /// be a client.
    fn argument(&mut self, argument: &Expr, callee: &DottedName, slot: Slot) -> Option<ClientExpr> {
        let expr = self.value(argument)?;
        let callee = callee.clone();
        self.scope
            .uses
            .push((expr.clone(), Use::Argument { callee, slot }));
        Some(expr)
    }

    /// The expression `value` is when it may be a client or a tuple with clients: a name, a
    /// call, a tuple or an element of one. Anything else is searched for clients it uses.
    fn value(&mut self, value: &Expr) -> Option<ClientExpr> {
        self.note_value(strip_await(value));
        match strip_await(value) {
            Expr::Name(name) if self.is_candidate(name.id.as_str()) => {
                Some(ClientExpr::Name(name.id.to_string()))
            }
            Expr::Call(call) => self.call(call),
            Expr::Tuple(tuple) => self.tuple(&tuple.elts),
            Expr::Subscript(subscript) if literal_index(subscript).is_some() => {
                let index = literal_index(subscript)?;
                let tuple = match strip_await(&subscript.value) {
                    Expr::Name(name) if self.is_candidate(name.id.as_str()) => {
                        Some(ClientExpr::Name(name.id.to_string()))
                    }
                    Expr::Call(call) => self.call(call),
                    other => {
                        self.visit_expr(other);
                        None
                    }
                }?;
                Some(ClientExpr::Item(Box::new(tuple), index))
            }
            other => {
                self.visit_expr(other);
                None
            }
        }
    }

    /// The tuple of `elements`, when any of them may be a client.
    fn tuple(&mut self, elements: &[Expr]) -> Option<ClientExpr> {
        // `(first, *others)` has its elements at indexes that are not known.
        if elements.iter().any(Expr::is_starred_expr) {
            for element in elements {
                self.visit_expr(element);
            }
            return None;
        }
        let elements: Vec<_> = elements
            .iter()
            .map(|element| match strip_await(element) {
                Expr::Name(name) if self.is_candidate(name.id.as_str()) => {
                    Some(ClientExpr::Name(name.id.to_string()))
                }
                Expr::Call(call) => self.call(call),
                other => {
                    self.visit_expr(other);
                    None
                }
            })
            .collect();
        self.scope
            .elements
            .extend(elements.iter().flatten().cloned());
        elements
            .iter()
            .any(Option::is_some)
            .then_some(ClientExpr::Tuple(elements))
    }

    /// Handle `first, second = value`.
    fn unpack(&mut self, targets: &[Expr], value: &Expr) {
        let names = targets
            .iter()
            .filter_map(|target| target.as_name_expr())
            .map(|name| name.id.as_str());
        match strip_await(value) {
            Expr::Tuple(tuple)
                if tuple.elts.len() == targets.len()
                    && !tuple.elts.iter().any(Expr::is_starred_expr) =>
            {
                for (name, value) in names.zip(&tuple.elts) {
                    self.bind(name, value);
                }
            }
            _ => {
                if let Some(expr) = self.value(value) {
                    for (index, name) in names.enumerate() {
                        self.assign(name, ClientExpr::Item(Box::new(expr.clone()), index));
                    }
                }
            }
        }
    }

    /// The methods in `value`, when it is a dictionary of methods of clients sending
    /// requests with strings as keys.
    fn sender_dict(&self, value: &Expr) -> Option<Vec<(String, ClientExpr, String)>> {
        let Expr::Dict(dict) = value else {
            return None;
        };
        let senders: Option<Vec<_>> = dict
            .items
            .iter()
            .map(|item| {
                let key = string_literal(item.key.as_ref()?)?;
                let (client, path) = attribute_path(&item.value)?;
                let [method] = path.as_slice() else {
                    return None;
                };
                (self.is_candidate(&client) && is_request_method(method))
                    .then(|| (key, ClientExpr::Name(client), method.clone()))
            })
            .collect();
        senders.filter(|senders| !senders.is_empty())
    }

    /// The requests sent by `send[method](url)`, when `send` is a dictionary of methods of
    /// clients. They are those of the keys `method` may be, or of all keys when it is not
    /// known.
    fn requests_by_key(&self, call: &ExprCall) -> Option<Vec<Request>> {
        let Expr::Subscript(subscript) = &*call.func else {
            return None;
        };
        let Expr::Name(dict) = &*subscript.value else {
            return None;
        };
        let senders = self.senders.get(dict.id.as_str())?;
        let keys: Option<Vec<String>> = alternatives(&self.string_parts(&subscript.slice))
            .into_iter()
            .map(|key| match <[Part; 1]>::try_from(key) {
                Ok([Part::Literal(key)]) => Some(key),
                _ => None,
            })
            .collect();
        senders
            .iter()
            .filter(|(key, _, _)| keys.as_ref().is_none_or(|keys| keys.contains(key)))
            .map(|(_, client, method)| self.request(client.clone(), method, call))
            .collect()
    }

    /// The requests sent by `getattr(client, method)(url)`, when `method` is one of a number
    /// of names that are known, such as the values a test is parametrized with, and each of
    /// them is a method sending a request.
    fn requests_by_name(&self, call: &ExprCall) -> Option<Vec<Request>> {
        let Expr::Call(getter) = &*call.func else {
            return None;
        };
        let is_getattr = attribute_path(&getter.func)
            .is_some_and(|(name, path)| name == "getattr" && path.is_empty());
        let [Expr::Name(client), method] = &*getter.arguments.args else {
            return None;
        };
        if !is_getattr || !getter.arguments.keywords.is_empty() {
            return None;
        }
        let receiver = ClientExpr::Name(client.id.to_string());
        alternatives(&self.string_parts(method))
            .iter()
            .map(|method| match method.as_slice() {
                [Part::Literal(method)] => self.request(receiver.clone(), method, call),
                _ => None,
            })
            .collect()
    }

    /// Assign the parameters of a test the values a decorator gives them, when it is one
    /// like `@pytest.mark.parametrize(("method", "path"), [("get", "/a"), ("post", "/b")])`.
    /// Returns whether the decorator is one.
    fn parametrize(&mut self, decorator: &Expr) -> bool {
        let Some(names) = pytest::parametrized(decorator) else {
            return false;
        };
        let Expr::Call(call) = decorator else {
            return false;
        };
        self.scope.parametrized.extend(names.iter().cloned());
        let sets = match call.arguments.find_argument_value("argvalues", 1) {
            Some(Expr::Tuple(ExprTuple { elts, .. }) | Expr::List(ExprList { elts, .. })) => {
                elts.as_slice()
            }
            // Values that are not written out are not known.
            other => {
                for name in &names {
                    self.assign_string(name, vec![Part::Wildcard]);
                }
                if let Some(values) = other {
                    self.visit_expr(values);
                }
                return true;
            }
        };
        for set in sets {
            // The values of a set: the set itself for a single parameter, or the elements of
            // a tuple, also when written as `pytest.param(...)`.
            let param = match set {
                Expr::Call(param) => attribute_path(&param.func)
                    .filter(|(name, path)| path.last().unwrap_or(name) == "param")
                    .map(|_| &*param.arguments.args),
                _ => None,
            };
            let values: Option<&[Expr]> = match (param, set) {
                (Some(values), _) => Some(values),
                (None, Expr::Tuple(ExprTuple { elts, .. }) | Expr::List(ExprList { elts, .. }))
                    if names.len() > 1 =>
                {
                    Some(elts.as_slice())
                }
                (None, value) if names.len() == 1 => Some(std::slice::from_ref(value)),
                _ => None,
            };
            match values.filter(|values| values.len() >= names.len()) {
                Some(values) => {
                    for (name, value) in names.iter().zip(values) {
                        // `lf("client")` is filled in with the fixture of that name.
                        match pytest::lazy_fixture(value) {
                            Some(fixture) => {
                                self.scope.lazy_fixtures.push((name.clone(), fixture));
                                self.assign_string(name, vec![Part::Wildcard]);
                            }
                            None => self.bind(name, value),
                        }
                    }
                }
                None => {
                    for name in &names {
                        self.assign_string(name, vec![Part::Wildcard]);
                    }
                    self.visit_expr(set);
                }
            }
        }
        true
    }

    /// The strings in `value`, when it is a list, tuple or set of strings written out. Some
    /// of them may be names of the module or attributes, like `BASE` and `urls.BASE`, as
    /// long as one is written out.
    fn string_list(&self, value: &Expr) -> Option<Vec<Vec<Part>>> {
        let elements = match value {
            Expr::List(list) => &list.elts,
            Expr::Tuple(tuple) => &tuple.elts,
            Expr::Set(set) => &set.elts,
            _ => return None,
        };
        let is_string = |element: &Expr| {
            is_string_expr(element)
                || attribute_path(element).is_some_and(|(name, _)| !self.candidates.contains(&name))
        };
        (elements.iter().any(is_string_expr) && elements.iter().all(is_string)).then(|| {
            elements
                .iter()
                .map(|element| self.string_parts(element))
                .collect()
        })
    }

    /// Record that `name` is assigned the string made of `parts`. A name assigned more than
    /// once is any of the strings it is assigned.
    fn assign_string(&mut self, name: &str, parts: Vec<Part>) {
        let options = |parts: Vec<Part>| match <[Part; 1]>::try_from(parts) {
            Ok([Part::OneOf(options)]) => options,
            Ok([part]) => vec![vec![part]],
            Err(parts) => vec![parts],
        };
        let parts = match self.strings.remove(name) {
            Some(known) if known != parts => {
                let mut all = options(known);
                for option in options(parts) {
                    if !all.contains(&option) {
                        all.push(option);
                    }
                }
                vec![Part::OneOf(all)]
            }
            _ => parts,
        };
        if self.is_module() {
            self.info.constants.insert(name.to_string(), parts.clone());
        }
        self.strings.insert(name.to_string(), parts);
    }

    /// Record that `name` is each of `strings` in turn, as the variable of a loop over them.
    fn loop_over(&mut self, name: &str, strings: Vec<Vec<Part>>) {
        let parts = match <[Vec<Part>; 1]>::try_from(strings) {
            Ok([parts]) => parts,
            Err(strings) => vec![Part::OneOf(strings)],
        };
        self.assign_string(name, parts);
    }

    /// Handle a loop over `iterated` with the variables in `target`. Looping over values
    /// written out assigns each of them in turn: `for session in (owner, viewer):` names
    /// each of the clients, `for session, user in ((owner, bob), (viewer, alice)):` the
    /// clients in the pairs, and `for path in ("/a", "/b"):` each of the strings.
    fn iterate(&mut self, target: &Expr, iterated: &Expr) {
        let values = match iterated {
            Expr::Tuple(tuple) => Some(&tuple.elts),
            Expr::List(list) => Some(&list.elts),
            _ => None,
        };
        // The strings looped over: written out, or held by a name that is only assigned
        // them.
        let strings = match iterated {
            Expr::Name(list) => {
                let list = list.id.as_str();
                let of_module = (!self.scope.locals.contains(list))
                    .then(|| self.info.string_lists.get(list))
                    .flatten();
                self.string_lists.get(list).or(of_module).cloned()
            }
            iterated => self.string_list(iterated),
        };
        match (target, values, strings) {
            (Expr::Name(target), _, Some(strings)) => {
                self.loop_over(target.id.as_str(), strings);
            }
            (Expr::Name(target), Some(values), None) => {
                for value in values {
                    self.bind(target.id.as_str(), value);
                }
            }
            (
                Expr::Tuple(ExprTuple { elts, .. }) | Expr::List(ExprList { elts, .. }),
                Some(values),
                _,
            ) if elts.iter().all(Expr::is_name_expr) => {
                for value in values {
                    self.unpack(elts, value);
                }
            }
            (target, _, _) => {
                self.visit_expr(target);
                self.visit_expr(iterated);
            }
        }
    }

    /// Record an expression that may be a client and is not assigned to a name.
    fn unbound(&mut self, expr: ClientExpr) {
        if !self.scope.unbound.contains(&expr) {
            self.scope.unbound.push(expr);
        }
    }

    /// Record that `name` is assigned an expression that may be a client.
    fn assign(&mut self, name: &str, expr: ClientExpr) {
        if self.is_class_body {
            self.unbound(expr);
        } else {
            self.candidates.insert(name.to_string());
            self.scope.sources.push((name.to_string(), expr));
        }
    }

    /// Handle `name = value`.
    fn bind(&mut self, name: &str, value: &Expr) {
        // `paths = ["/a", "/b"]`, which the requests of `for path in paths:` are sent to.
        if self.looped.contains(name)
            && let Some(strings) = self.string_list(value)
        {
            if self.is_module() {
                self.info
                    .string_lists
                    .insert(name.to_string(), strings.clone());
            }
            self.string_lists.insert(name.to_string(), strings);
            return;
        }
        // `send = {"get": client.get, "post": client.post}`, which `send[method](url)` sends
        // requests with.
        if self.looped.contains(name)
            && let Some(senders) = self.sender_dict(value)
        {
            self.senders.insert(name.to_string(), senders);
            return;
        }
        match strip_await(value) {
            Expr::Call(call) => {
                if !self.is_module()
                    && let Some(router) = router_from_call(call, &self.scope.locals)
                {
                    self.routers.insert(name.to_string(), router);
                }
                // The call may return a string.
                let parts = self.string_parts(value);
                if let Some(expr) = self.call(call) {
                    self.assign(name, expr);
                }
                self.assign_string(name, parts);
            }
            Expr::Name(other) if self.is_candidate(other.id.as_str()) => {
                self.note_value(value);
                // The name may hold a string as well as a client.
                let parts = self.string_parts(value);
                self.assign(name, ClientExpr::Name(other.id.to_string()));
                self.assign_string(name, parts);
            }
            // `first = paths[0]` may be a string of a list.
            Expr::Subscript(_) => {
                let parts = self.string_parts(value);
                if let Some(expr) = self.value(value) {
                    self.assign(name, expr);
                }
                self.assign_string(name, parts);
            }
            Expr::Tuple(_) => {
                if let Some(expr) = self.value(value) {
                    self.assign(name, expr);
                }
                self.assign_string(name, vec![Part::Wildcard]);
            }
            value if is_string_expr(value) => {
                let parts = self.string_parts(value);
                self.assign_string(name, parts);
            }
            // A name or attribute that may be a string constant.
            Expr::Name(_) | Expr::Attribute(_) => {
                let parts = self.string_parts(value);
                self.visit_expr(value);
                self.assign_string(name, parts);
            }
            value => {
                self.visit_expr(value);
                self.assign_string(name, vec![Part::Wildcard]);
            }
        }
    }

    /// Handle a value returned or yielded by the scope.
    fn returned(&mut self, value: &Expr) {
        if let Some(expr) = self.value(value) {
            self.scope.returns.push(expr);
        }
    }
}

impl<'ast> Visitor<'ast> for Scanner<'_> {
    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        match stmt {
            Stmt::FunctionDef(function) => {
                self.register(function);
                self.depth += 1;
                visitor::walk_stmt(self, stmt);
                self.depth -= 1;
            }
            Stmt::ImportFrom(import) if !self.is_module() => {
                for alias in &import.names {
                    let bound = alias.asname.as_ref().unwrap_or(&alias.name).id.to_string();
                    let module = import.module.as_ref().map(|module| module.id.to_string());
                    let imported = (import.level, module, alias.name.id.to_string());
                    self.scope.imports.insert(bound, imported);
                }
            }
            // The result of a call that is not used is not handed to other code.
            Stmt::Expr(statement) => match strip_await(&statement.value) {
                Expr::Call(call) => {
                    self.call(call);
                }
                value => self.visit_expr(value),
            },
            Stmt::For(for_stmt) => {
                self.iterate(&for_stmt.target, &for_stmt.iter);
                self.visit_body(&for_stmt.body);
                self.visit_body(&for_stmt.orelse);
            }
            Stmt::Assign(assign) => match assign.targets.as_slice() {
                [Expr::Name(name)] => self.bind(name.id.as_str(), &assign.value),
                // `client, token = pair` names the elements of a tuple.
                [Expr::Tuple(ExprTuple { elts, .. }) | Expr::List(ExprList { elts, .. })]
                    if elts.iter().all(Expr::is_name_expr) =>
                {
                    self.unpack(elts, &assign.value);
                }
                _ => visitor::walk_stmt(self, stmt),
            },
            Stmt::AnnAssign(assign) => match (&*assign.target, &assign.value) {
                (Expr::Name(name), Some(value)) => self.bind(name.id.as_str(), value),
                _ => visitor::walk_stmt(self, stmt),
            },
            Stmt::With(with) => {
                for item in &with.items {
                    let variable = match item.optional_vars.as_deref() {
                        Some(Expr::Name(name)) => Some(name.id.as_str()),
                        _ => None,
                    };
                    match strip_await(&item.context_expr) {
                        Expr::Call(call) => match (self.call(call), variable) {
                            (Some(expr), Some(variable)) => self.assign(variable, expr),
                            (Some(expr), None) => self.unbound(expr),
                            (None, _) => {}
                        },
                        // `with client:` runs the lifespan of the application, and
                        // `with client as other:` returns the client itself.
                        Expr::Name(name) if self.is_candidate(name.id.as_str()) => {
                            if let Some(variable) = variable {
                                self.assign(variable, ClientExpr::Name(name.id.to_string()));
                            }
                        }
                        context => self.visit_expr(context),
                    }
                }
                self.visit_body(&with.body);
            }
            Stmt::Return(statement) => {
                if let Some(value) = &statement.value {
                    if self.depth == 0 {
                        if is_string_expr(value) {
                            let parts = self.string_parts(value);
                            self.scope.string_returns.push(parts);
                        } else {
                            self.scope.returns_other = true;
                        }
                    }
                    self.returned(value);
                }
            }
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        self.note_value(expr);
        match expr {
            Expr::Call(call) => {
                if let Some(expr) = self.call(call) {
                    self.unbound(expr);
                }
            }
            Expr::Yield(statement) => {
                if let Some(value) = &statement.value {
                    self.returned(value);
                }
            }
            Expr::Name(name)
                if name.ctx == ExprContext::Load && self.is_candidate(name.id.as_str()) =>
            {
                self.scope
                    .uses
                    .push((ClientExpr::Name(name.id.to_string()), Use::Escape));
            }
            // Reading an attribute, like `client.headers` or `client.with_token(token).token`,
            // does not hand the client itself to other code. A method that sends requests
            // does when it is not called, as in `send = {"get": client.get}`: whatever calls
            // it may request anything.
            Expr::Attribute(attribute) => {
                let mut first = attribute;
                let mut value = &*attribute.value;
                while let Expr::Attribute(inner) = value {
                    first = inner;
                    value = &inner.value;
                }
                let sends = is_request_method(first.attr.as_str());
                match strip_await(value) {
                    Expr::Name(name) => {
                        if sends && self.is_candidate(name.id.as_str()) {
                            self.scope
                                .uses
                                .push((ClientExpr::Name(name.id.to_string()), Use::Escape));
                        }
                    }
                    Expr::Call(call) => {
                        if let Some(expr) = self.call(call)
                            && sends
                        {
                            self.unbound(expr);
                        }
                    }
                    Expr::Subscript(_) => {
                        if let Some(expr) = self.value(value)
                            && sends
                        {
                            self.unbound(expr);
                        }
                    }
                    other => self.visit_expr(other),
                }
            }
            // The loops of a comprehension assign their variables like those of statements.
            Expr::ListComp(_) | Expr::SetComp(_) | Expr::Generator(_) | Expr::DictComp(_) => {
                let (generators, elements): (&[ruff_python_ast::Comprehension], Vec<&Expr>) =
                    match expr {
                        Expr::ListComp(list) => (&list.generators, vec![&list.elt]),
                        Expr::SetComp(set) => (&set.generators, vec![&set.elt]),
                        Expr::Generator(generator) => (&generator.generators, vec![&generator.elt]),
                        Expr::DictComp(dict) => (
                            &dict.generators,
                            dict.key
                                .as_deref()
                                .into_iter()
                                .chain([&*dict.value])
                                .collect(),
                        ),
                        _ => (&[], Vec::new()),
                    };
                for generator in generators {
                    self.iterate(&generator.target, &generator.iter);
                    for condition in &generator.ifs {
                        self.visit_expr(condition);
                    }
                }
                for element in elements {
                    self.visit_expr(element);
                }
            }
            // An element of a tuple, like `pair[0]`, used in a way that is not followed.
            Expr::Subscript(subscript)
                if subscript.ctx == ExprContext::Load && literal_index(subscript).is_some() =>
            {
                if let Some(expr) = self.value(expr) {
                    self.unbound(expr);
                }
            }
            _ => visitor::walk_expr(self, expr),
        }
    }
}

impl ApiInfo {
    /// Collect the routes and client usage of a module. `tests` is what pytest collects as
    /// tests from the module, or `None` when it does not collect any.
    pub(super) fn collect(body: &[Stmt], tests: Option<&Collection>, source: &str) -> Self {
        let mut info = Self::default();
        info.collect_names(body);

        // The statements at the top level of the module form a scope of their own.
        let mut module = Scanner {
            info: &mut info,
            scope: Scope::default(),
            candidates: HashSet::new(),
            strings: HashMap::new(),
            looped: LoopedNames::of(body),
            string_lists: HashMap::new(),
            asserted: HashMap::new(),
            senders: HashMap::new(),
            routers: HashMap::new(),
            is_class_body: false,
            parameters: HashSet::new(),
            depth: 0,
        };
        let mut definitions = Vec::new();
        collect_loose(&mut module, body, &mut definitions);
        let scope = module.scope;
        info.scopes.push(scope);

        for definition in definitions {
            match definition {
                Stmt::FunctionDef(function) => {
                    let name = function.name.id.to_string();
                    let injected = pytest::is_fixture(function)
                        || tests.is_some_and(|tests| tests.is_test_function(function));
                    let index = info.scan_function(function, name.clone(), injected, None);
                    info.functions.insert(name.clone(), index);
                    info.scopes[index].function = Some(name);
                }
                Stmt::ClassDef(class) => {
                    let name = class.name.id.to_string();
                    match tests.filter(|tests| tests.is_test_class(class)) {
                        Some(tests) => info.scan_test_class(class, &name, tests),
                        None => info.scan_class(class, &name, &name, None),
                    }
                }
                _ => {}
            }
        }

        let lines = LineIndex::from_source_text(source);
        let line =
            |offset: TextSize| u32::try_from(lines.line_index(offset).get()).unwrap_or(u32::MAX);
        info.registrations = info
            .registered
            .iter()
            .map(|range| {
                let last = range
                    .end()
                    .checked_sub(TextSize::from(1))
                    .unwrap_or_default();
                (line(range.start()), line(last.max(range.start())))
            })
            .collect();
        info
    }

    /// Collect what the names bound at the top level of the module are.
    fn collect_names(&mut self, body: &[Stmt]) {
        for stmt in body {
            match stmt {
                Stmt::Assign(assign) => {
                    if let [Expr::Name(name)] = assign.targets.as_slice() {
                        self.collect_assignment(name.id.as_str(), &assign.value, stmt.range());
                    }
                }
                Stmt::AnnAssign(assign) => {
                    if let (Expr::Name(name), Some(value)) = (&*assign.target, &assign.value) {
                        self.collect_assignment(name.id.as_str(), value, stmt.range());
                    }
                }
                Stmt::For(for_stmt) => {
                    self.collect_names(&for_stmt.body);
                    self.collect_names(&for_stmt.orelse);
                }
                Stmt::While(while_stmt) => {
                    self.collect_names(&while_stmt.body);
                    self.collect_names(&while_stmt.orelse);
                }
                Stmt::ClassDef(class) => {
                    self.classes
                        .insert(class.name.id.to_string(), collect_class(class));
                }
                Stmt::FunctionDef(function) => {
                    self.function_names.insert(function.name.id.to_string());
                }
                Stmt::Import(import) => {
                    self.names.extend(import.names.iter().map(|alias| {
                        let name = alias.asname.as_ref().unwrap_or(&alias.name).id.as_str();
                        name.split('.').next().unwrap_or(name).to_string()
                    }));
                }
                Stmt::ImportFrom(import) => {
                    self.names.extend(
                        import.names.iter().map(|alias| {
                            alias.asname.as_ref().unwrap_or(&alias.name).id.to_string()
                        }),
                    );
                }
                Stmt::With(with) => {
                    for item in &with.items {
                        if let Some(Expr::Name(name)) = item.optional_vars.as_deref() {
                            self.names.insert(name.id.to_string());
                        }
                    }
                    self.collect_names(&with.body);
                }
                Stmt::If(if_stmt) => {
                    self.collect_names(&if_stmt.body);
                    for clause in &if_stmt.elif_else_clauses {
                        self.collect_names(&clause.body);
                    }
                }
                Stmt::Try(try_stmt) => {
                    self.collect_names(&try_stmt.body);
                    for handler in &try_stmt.handlers {
                        let ruff_python_ast::ExceptHandler::ExceptHandler(handler) = handler;
                        self.collect_names(&handler.body);
                    }
                    self.collect_names(&try_stmt.orelse);
                    self.collect_names(&try_stmt.finalbody);
                }
                _ => {}
            }
        }
    }

    fn collect_assignment(&mut self, name: &str, value: &Expr, range: TextRange) {
        if let Expr::Call(call) = value {
            self.names.insert(name.to_string());
            let Some(class) = attribute_path(&call.func) else {
                return;
            };
            // Known by its name, or possibly a class deriving from a router or application.
            let known = router_from_call(call, &HashSet::new());
            let prefix = call.arguments.find_keyword("prefix");
            if known.is_some() || prefix.is_some() {
                self.registered.push(range);
            }
            self.routers.insert(
                name.to_string(),
                match known {
                    Some(router) => RouterCandidate {
                        class,
                        is_app: Some(router.is_app),
                        prefix: router.prefix,
                        dependencies: router.dependencies,
                    },
                    None => RouterCandidate {
                        class,
                        is_app: None,
                        prefix: prefix
                            .map(|prefix| constant_parts(&prefix.value))
                            .unwrap_or_default(),
                        dependencies: Vec::new(),
                    },
                },
            );
        } else if matches!(value, Expr::Name(_)) {
            self.names.insert(name.to_string());
        }
    }

    /// Scan a function as a scope of its own, returning the index of the scope. `symbol` is
    /// the symbol of the module the function is part of, and `class` the class at the top
    /// level of the module it is a method of.
    fn scan_function(
        &mut self,
        function: &StmtFunctionDef,
        symbol: String,
        injected: bool,
        class: Option<&str>,
    ) -> usize {
        let mut assigned = AssignedNames::default();
        assigned.function(function);
        assigned.visit_body(&function.body);

        let all_parameters = &function.parameters;
        let instance = all_parameters
            .posonlyargs
            .iter()
            .chain(&all_parameters.args)
            .next()
            .map(|parameter| parameter.parameter.name.id.to_string());
        let method_of = class.zip(instance).map(|(class, instance)| Method {
            class: class.to_string(),
            name: function.name.id.to_string(),
            instance,
        });
        let parameters: Vec<_> = all_parameters
            .posonlyargs
            .iter()
            .chain(&all_parameters.args)
            .chain(&all_parameters.kwonlyargs)
            .map(|parameter| &parameter.parameter)
            .filter(|parameter| !matches!(parameter.name.as_str(), "self" | "cls"))
            .map(|parameter| {
                (
                    parameter.name.id.to_string(),
                    annotation_names(parameter.annotation.as_deref()),
                )
            })
            .collect();
        let mut scanner = Scanner {
            parameters: parameters.iter().map(|(name, _)| name.clone()).collect(),
            candidates: parameters
                .iter()
                .map(|(name, _)| name.clone())
                .chain(method_of.iter().map(|method| method.instance.clone()))
                .collect(),
            scope: Scope {
                symbol: Some(symbol),
                method_of,
                injected,
                parameters,
                return_annotation: returned_class_names(function.returns.as_deref()),
                locals: assigned.0,
                ..Scope::default()
            },
            info: self,
            strings: HashMap::new(),
            looped: LoopedNames::of(&function.body),
            string_lists: HashMap::new(),
            asserted: Asserted::of(&function.body),
            senders: HashMap::new(),
            routers: HashMap::new(),
            is_class_body: false,
            depth: 0,
        };
        scanner.register(function);
        for decorator in &function.decorator_list {
            if !scanner.parametrize(&decorator.expression) {
                scanner.visit_decorator(decorator);
            }
        }
        scanner.visit_parameters(&function.parameters);
        scanner.visit_body(&function.body);
        let scope = scanner.scope;
        self.scopes.push(scope);
        self.scopes.len() - 1
    }

    /// Scan the methods of a class, which are all part of `symbol`. `tests` is what pytest
    /// collects as tests from the class, if it is a test class.
    fn scan_class(
        &mut self,
        class: &StmtClassDef,
        symbol: &str,
        name: &str,
        tests: Option<&Collection>,
    ) {
        let mut loose = Scanner {
            scope: Scope {
                symbol: Some(symbol.to_string()),
                ..Scope::default()
            },
            info: self,
            candidates: HashSet::new(),
            strings: HashMap::new(),
            looped: HashSet::new(),
            string_lists: HashMap::new(),
            asserted: HashMap::new(),
            senders: HashMap::new(),
            routers: HashMap::new(),
            is_class_body: true,
            parameters: HashSet::new(),
            depth: 0,
        };
        let mut definitions = Vec::new();
        for decorator in &class.decorator_list {
            loose.visit_decorator(decorator);
        }
        collect_loose(&mut loose, &class.body, &mut definitions);
        let scope = loose.scope;
        self.scopes.push(scope);

        for definition in definitions {
            match definition {
                Stmt::FunctionDef(function)
                    if tests.is_some_and(|tests| tests.is_test_function(function)) =>
                {
                    let test = format!("{name}::{}", function.name.id);
                    self.scan_function(function, test, true, Some(name));
                }
                Stmt::FunctionDef(function) => {
                    let injected = pytest::is_fixture(function);
                    self.scan_function(function, symbol.to_string(), injected, Some(name));
                }
                Stmt::ClassDef(nested) => match tests.filter(|tests| tests.is_test_class(nested)) {
                    Some(tests) => {
                        let nested_name = format!("{name}::{}", nested.name.id);
                        self.scan_test_class(nested, &nested_name, tests);
                    }
                    None => self.scan_class(nested, symbol, name, None),
                },
                _ => {}
            }
        }
    }

    /// Scan a test class, whose tests are symbols of their own. Its other code is part of the
    /// scope of the class.
    fn scan_test_class(&mut self, class: &StmtClassDef, name: &str, tests: &Collection) {
        self.scan_class(class, &pytest::class_scope(name), name, Some(tests));
    }
}

/// What is known of a class from its definition.
fn collect_class(class: &StmtClassDef) -> Class {
    let mut collected = Class {
        bases: class
            .arguments
            .iter()
            .flat_map(|arguments| &arguments.args)
            .filter_map(attribute_path)
            .collect(),
        ..Class::default()
    };
    for stmt in &class.body {
        let Stmt::FunctionDef(method) = stmt else {
            continue;
        };
        let name = method.name.id.as_str();
        if matches!(name, "__init__" | "__new__") {
            let parameters = &method.parameters;
            collected.takes_app |= parameters
                .posonlyargs
                .iter()
                .chain(&parameters.args)
                .chain(&parameters.kwonlyargs)
                .any(|parameter| parameter.parameter.name.as_str() == "app");
        }
        collected.methods.push((
            name.to_string(),
            returned_class_names(method.returns.as_deref()),
        ));
    }
    collected
}

/// Scan the statements of `body` that are not definitions with `scanner`, and collect the
/// functions and classes it defines, also inside `if`, `try` and `with` statements.
fn collect_loose<'ast>(
    scanner: &mut Scanner,
    body: &'ast [Stmt],
    definitions: &mut Vec<&'ast Stmt>,
) {
    for stmt in body {
        match stmt {
            Stmt::FunctionDef(_) | Stmt::ClassDef(_) => definitions.push(stmt),
            Stmt::If(if_stmt) => {
                scanner.visit_expr(&if_stmt.test);
                collect_loose(scanner, &if_stmt.body, definitions);
                for clause in &if_stmt.elif_else_clauses {
                    collect_loose(scanner, &clause.body, definitions);
                }
            }
            Stmt::Try(try_stmt) => {
                collect_loose(scanner, &try_stmt.body, definitions);
                for handler in &try_stmt.handlers {
                    let ruff_python_ast::ExceptHandler::ExceptHandler(handler) = handler;
                    collect_loose(scanner, &handler.body, definitions);
                }
                collect_loose(scanner, &try_stmt.orelse, definitions);
                collect_loose(scanner, &try_stmt.finalbody, definitions);
            }
            _ => scanner.visit_stmt(stmt),
        }
    }
}

/// A piece of the path of a route.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment {
    Literal(String),
    /// A path parameter, `{name}`.
    Parameter,
    /// A path parameter matching the rest of the path, `{name:path}`.
    Rest,
}

/// A path a route is served at.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RoutePath {
    /// Whether the path starts at the root of the application; otherwise it is the end of a
    /// path whose start is not known.
    rooted: bool,
    segments: Vec<Segment>,
    /// The application serving the path, when the route is followed to one at the top level
    /// of a module.
    app: Option<RouterId>,
}

/// The path of a request. Segments that are not literals are `None`.
#[derive(Debug, PartialEq, Eq)]
struct RequestPath {
    rooted: bool,
    segments: Vec<Option<String>>,
    /// Whether the path only starts with the segments: the last of them is the start of a
    /// segment, or `None` for one that may be missing, and any number of segments may follow.
    open: bool,
}

fn route_segments(path: &str) -> Vec<Segment> {
    path.split('/')
        .filter(|segment| !segment.is_empty())
        .map(|segment| {
            if !segment.contains('{') {
                Segment::Literal(segment.to_string())
            } else if segment.ends_with(":path}") {
                Segment::Rest
            } else {
                Segment::Parameter
            }
        })
        .collect()
}

/// The path requested by a URL made of `parts`, which are literals and wildcards, or `None`
/// when the URL is for another host than the application. `rooted` is whether the client
/// sends requests relative to the root of the application.
fn request_path(parts: &[Part], mut rooted: bool) -> Option<RequestPath> {
    // The characters of the URL, with `None` for each run of values that are not known.
    let mut url: Vec<Option<char>> = Vec::new();
    let mut open = false;
    for part in parts {
        match part {
            Part::Literal(literal) => url.extend(literal.chars().map(Some)),
            // Whatever follows the start of the URL that is known.
            Part::Rest => {
                open = true;
                break;
            }
            _ if url.last() == Some(&None) => {}
            _ => url.push(None),
        }
    }
    let literal_prefix: String = url.iter().map_while(|character| *character).collect();
    let mut url = url.as_slice();

    let scheme = ["http://", "https://", "ws://", "wss://"]
        .iter()
        .find(|scheme| literal_prefix.starts_with(**scheme));
    if let Some(scheme) = scheme {
        let rest = &literal_prefix[scheme.len()..];
        let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        let length = scheme.chars().count() + host.chars().count();
        if length == url.len() || url[length].is_some() {
            // The whole host is known.
            let host = host.split(':').next().unwrap_or(host);
            if !TEST_HOSTS.contains(&host) {
                return None;
            }
            rooted = true;
            url = &url[length..];
        } else {
            // The host continues in a value that may hold the start of the path too.
            url = &url[length..];
        }
    }

    // A URL starting with a value that is not known has a path that may start anywhere. The
    // value is the start of the first segment unless a new segment follows it.
    if url.first() == Some(&None) {
        rooted = false;
        if matches!(url.get(1), None | Some(Some('/' | '?' | '#'))) {
            url = &url[1..];
        }
    }

    let mut segments = Vec::new();
    let query = url
        .iter()
        .position(|character| matches!(character, Some('?' | '#')))
        .unwrap_or(url.len());
    for segment in url[..query].split(|character| *character == Some('/')) {
        if !segment.is_empty() {
            segments.push(segment.iter().copied().collect::<Option<String>>());
        }
    }
    // The rest of a URL is part of its path unless the query has started.
    open &= query == url.len();
    if open && matches!(url.last(), None | Some(Some('/'))) {
        // A new segment may follow, or none.
        segments.push(None);
    }
    if open && segments.len() <= 1 && segments.first().is_none_or(Option::is_none) {
        // Nothing of the path is known.
        return Some(RequestPath {
            rooted: false,
            segments: Vec::new(),
            open: false,
        });
    }
    Some(RequestPath {
        rooted,
        segments,
        open,
    })
}

fn segment_matches(request: &Option<String>, route: &Segment) -> bool {
    match (request, route) {
        (Some(request), Segment::Literal(route)) => request == route,
        _ => true,
    }
}

fn segments_match(request: &[Option<String>], route: &[Segment]) -> bool {
    request.len() == route.len()
        && request
            .iter()
            .zip(route)
            .all(|(request, route)| segment_matches(request, route))
}

/// Whether a request for `request` may be served by a route at `route`.
fn path_matches(request: &RequestPath, route: &RoutePath) -> bool {
    let (requested, served) = (request.segments.as_slice(), route.segments.as_slice());
    if request.open {
        // The route has to start with the segments of the request. Paths that may start
        // anywhere, and routes matching the rest of a path, are not told apart.
        let is_compared = request.rooted && route.rooted && !served.contains(&Segment::Rest);
        let Some((last, start)) = requested.split_last().filter(|_| is_compared) else {
            return true;
        };
        if served.len() < start.len() || !segments_match(start, &served[..start.len()]) {
            return false;
        }
        return match (last, served.get(start.len())) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(start), Some(Segment::Literal(literal))) => literal.starts_with(start.as_str()),
            (Some(_), Some(_)) => true,
        };
    }
    if let Some(rest) = served.iter().position(|segment| *segment == Segment::Rest) {
        // The start of the route has to be somewhere in the request.
        let start = &served[..rest];
        return match (request.rooted, route.rooted) {
            (true, true) => {
                requested.len() >= start.len() && segments_match(&requested[..start.len()], start)
            }
            (false, _) => true,
            (true, false) => (0..=requested.len().saturating_sub(start.len())).any(|offset| {
                requested.len() >= offset + start.len()
                    && segments_match(&requested[offset..offset + start.len()], start)
            }),
        };
    }
    let shared = match (request.rooted, route.rooted) {
        (true, true) => return segments_match(requested, served),
        // The route is the end of the request, or the other way around.
        (true, false) if served.len() <= requested.len() => served.len(),
        (false, true) if requested.len() <= served.len() => requested.len(),
        (false, false) => requested.len().min(served.len()),
        _ => return false,
    };
    segments_match(
        &requested[requested.len() - shared..],
        &served[served.len() - shared..],
    )
}

fn method_matches(request: Option<&str>, route: Option<&[String]>) -> bool {
    let (Some(request), Some(route)) = (request, route) else {
        return true;
    };
    route
        .iter()
        // `HEAD` requests are served by the routes for `GET`.
        .any(|method| method == request || (request == "HEAD" && method == "GET"))
}

/// A route with the paths it is served at.
struct ServedRoute<'g> {
    /// The module and symbol holding the handler.
    handler: (ModuleId, String),
    route: &'g Route,
    /// Empty when the path of the route is not known, which matches all requests.
    paths: Vec<RoutePath>,
}

impl ServedRoute<'_> {
    /// Whether the route may be served by `app`.
    fn is_served_by(&self, app: &RouterId) -> bool {
        self.paths.is_empty()
            || self
                .paths
                .iter()
                .any(|path| path.app.as_ref().is_none_or(|served| served == app))
    }
}

/// A router defined at the top level of a module.
type RouterId = (ModuleId, String);

/// A call including a router: the module and the index of the call in it.
type IncludeId = (ModuleId, usize);

/// Where a router is mounted in an application.
#[derive(Clone, PartialEq, Eq)]
struct Mount {
    rooted: bool,
    prefix: String,
    /// The application, when the router is followed to one at the top level of a module.
    app: Option<RouterId>,
}

/// What the routes of a router depend on through the routers they are included into.
#[derive(Clone, Default)]
struct Chain {
    /// The routers, and the dependencies given to them and to the calls including them.
    nodes: Vec<NodeKey>,
    /// The calls including the routers.
    includes: Vec<IncludeId>,
}

/// What a class is, by its dotted name outside of the workspace or, for classes of the
/// workspace, by the best of what its bases are.
fn classify<K: Copy + Ord>(
    graph: &Graph,
    module: ModuleId,
    name: &DottedName,
    by_name: impl Fn(&str) -> Option<K>,
) -> (Option<K>, Vec<(ModuleId, String)>) {
    let kind = graph
        .qualified_names(module, &name.0, &name.1)
        .iter()
        .filter_map(|qualified| by_name(qualified))
        .max();
    let classes = graph
        .definitions(module, &name.0, &name.1)
        .into_iter()
        .filter(|(module, class)| graph.modules[*module].api.classes.contains_key(class))
        .collect();
    (kind, classes)
}

/// Whether a dotted name is the application class of FastAPI or Starlette, and otherwise
/// whether it is their router class.
fn router_class_name(qualified: &str) -> Option<bool> {
    match qualified {
        "fastapi.FastAPI" | "fastapi.applications.FastAPI" | "starlette.applications.Starlette" => {
            Some(true)
        }
        "fastapi.APIRouter" | "fastapi.routing.APIRouter" | "starlette.routing.Router" => {
            Some(false)
        }
        _ => None,
    }
}

/// Whether a class is an application, and otherwise a router, by the last part of its name.
fn router_class_name_of(class: &DottedName) -> Option<bool> {
    match class.1.last().unwrap_or(&class.0).as_str() {
        "FastAPI" => Some(true),
        "APIRouter" => Some(false),
        _ => None,
    }
}

/// Finds the routers and applications among the names assigned the result of a call.
struct RouterClasses<'g, 'w> {
    graph: &'g Graph<'w>,
    known: HashMap<(ModuleId, DottedName), Option<bool>>,
}

impl RouterClasses<'_, '_> {
    /// Whether the class `name` of `module` is an application, and otherwise whether it is a
    /// router.
    fn kind(&mut self, module: ModuleId, name: &DottedName) -> Option<bool> {
        let key = (module, name.clone());
        if let Some(&known) = self.known.get(&key) {
            return known;
        }
        self.known.insert(key.clone(), None);
        let (mut kind, classes) = classify(self.graph, module, name, router_class_name);
        for (module, class) in classes {
            let bases = &self.graph.modules[module].api.classes[&class].bases;
            let inherited = bases
                .iter()
                .filter_map(|base| self.kind(module, base))
                .max();
            kind = kind.max(inherited);
        }
        self.known.insert(key, kind);
        kind
    }
}

struct Routes<'g, 'w> {
    graph: &'g Graph<'w>,
    /// The routers and applications at the top level of modules.
    routers: HashMap<RouterId, Router>,
    /// The places each router is included.
    includes: HashMap<RouterId, Vec<(IncludeId, &'g Include)>>,
    mounts: HashMap<RouterId, Vec<Mount>>,
    chains: HashMap<RouterId, Chain>,
}

impl<'g, 'w> Routes<'g, 'w> {
    fn new(graph: &'g Graph<'w>) -> Self {
        let mut classes = RouterClasses {
            graph,
            known: HashMap::new(),
        };
        let mut routers = HashMap::new();
        for (module, definitions) in graph.modules.iter().enumerate() {
            for (name, candidate) in &definitions.api.routers {
                let is_app = candidate
                    .is_app
                    .or_else(|| classes.kind(module, &candidate.class));
                if let Some(is_app) = is_app {
                    routers.insert(
                        (module, name.clone()),
                        Router {
                            is_app,
                            // Applications have no prefix.
                            prefix: if is_app {
                                Vec::new()
                            } else {
                                candidate.prefix.clone()
                            },
                            dependencies: candidate.dependencies.clone(),
                        },
                    );
                }
            }
        }
        let mut routes = Self {
            graph,
            routers,
            includes: HashMap::new(),
            mounts: HashMap::new(),
            chains: HashMap::new(),
        };
        for (module, definitions) in graph.modules.iter().enumerate() {
            for (index, include) in definitions.api.includes.iter().enumerate() {
                for child in routes.routers(module, &include.child) {
                    routes
                        .includes
                        .entry(child)
                        .or_default()
                        .push(((module, index), include));
                }
            }
        }
        routes
    }

    /// The string `parts` of `module` make up, when all of them are known.
    fn literal(&self, module: ModuleId, parts: &[Part]) -> Option<String> {
        resolve_parts(self.graph, module, parts, 0)
            .into_iter()
            .map(|part| match part {
                Part::Literal(literal) => Some(literal),
                _ => None,
            })
            .collect()
    }

    /// The routers `name` of `module` may be.
    fn routers(&self, module: ModuleId, name: &DottedName) -> Vec<RouterId> {
        self.graph
            .definitions(module, &name.0, &name.1)
            .into_iter()
            .filter(|id| self.routers.contains_key(id))
            .collect()
    }

    /// The prefix of the paths of the routes of a router, when it is known.
    fn prefix(&self, id: &RouterId) -> Option<String> {
        self.literal(id.0, &self.routers.get(id)?.prefix)
    }

    /// The prefixes a router is mounted at, following the routers it is included into up to
    /// the application.
    fn mounts(&mut self, id: &RouterId, visiting: &mut Vec<RouterId>) -> Vec<Mount> {
        if let Some(mounts) = self.mounts.get(id) {
            return mounts.clone();
        }
        if visiting.contains(id) {
            return Vec::new();
        }
        visiting.push(id.clone());

        let unknown = |prefix: &str| Mount {
            rooted: false,
            prefix: prefix.to_string(),
            app: None,
        };
        let mut mounts = Vec::new();
        if self.routers.get(id).is_some_and(|router| router.is_app) {
            mounts.push(Mount {
                rooted: true,
                prefix: String::new(),
                app: Some(id.clone()),
            });
        }
        for ((module, _), include) in self.includes.get(id).cloned().unwrap_or_default() {
            let Some(prefix) = &self.literal(module, &include.prefix) else {
                mounts.push(unknown(""));
                continue;
            };
            match &include.parent {
                Parent::Unknown => mounts.push(unknown(prefix)),
                Parent::Local(parent) => {
                    mounts.push(match self.literal(module, &parent.prefix) {
                        Some(parent_prefix) => Mount {
                            rooted: parent.is_app,
                            prefix: format!("{parent_prefix}{prefix}"),
                            app: None,
                        },
                        None => unknown(prefix),
                    });
                }
                Parent::Global(parent) => {
                    let parents = self.routers(module, parent);
                    if parents.is_empty() {
                        mounts.push(unknown(prefix));
                    }
                    for parent in parents {
                        let Some(parent_prefix) = self.prefix(&parent) else {
                            mounts.push(unknown(prefix));
                            continue;
                        };
                        for mount in self.mounts(&parent, visiting) {
                            mounts.push(Mount {
                                rooted: mount.rooted,
                                prefix: format!("{}{parent_prefix}{prefix}", mount.prefix),
                                app: mount.app,
                            });
                        }
                    }
                }
            }
        }
        // A router that is not included anywhere that can be seen may be mounted anywhere.
        if mounts.is_empty() {
            mounts.push(unknown(""));
        }
        mounts.dedup();
        visiting.pop();
        self.mounts.insert(id.clone(), mounts.clone());
        mounts
    }

    /// What the routes of a router depend on besides their handlers: the router, the routers
    /// it is included into, and the dependencies given to those and to the calls including
    /// them.
    fn chain(&mut self, id: &RouterId, visiting: &mut Vec<RouterId>) -> Chain {
        if let Some(chain) = self.chains.get(id) {
            return chain.clone();
        }
        if visiting.contains(id) {
            return Chain::default();
        }
        visiting.push(id.clone());

        let mut chain = Chain::default();
        chain.nodes.push(NodeKey::Symbol(id.0, id.1.clone()));
        if self
            .routers
            .get(id)
            .is_some_and(|router| !router.dependencies.is_empty())
        {
            chain
                .nodes
                .push(NodeKey::RouterDependencies(id.0, id.1.clone()));
        }
        for (include_id, include) in self.includes.get(id).cloned().unwrap_or_default() {
            chain.includes.push(include_id);
            if !include.dependencies.is_empty() {
                chain
                    .nodes
                    .push(NodeKey::IncludeDependencies(include_id.0, include_id.1));
            }
            if let Parent::Global(parent) = &include.parent {
                for parent in self.routers(include_id.0, parent) {
                    let parent = self.chain(&parent, visiting);
                    chain.nodes.extend(parent.nodes);
                    chain.includes.extend(parent.includes);
                }
            }
        }
        visiting.pop();
        self.chains.insert(id.clone(), chain.clone());
        chain
    }

    /// The paths `route` is served at through the routers it may be registered with.
    fn paths(&mut self, route: &Route, routers: &[RouterId]) -> Vec<RoutePath> {
        let Some(path) = &route.path else {
            return Vec::new();
        };
        let mut paths = Vec::new();
        for router in routers {
            let Some(prefix) = self.prefix(router) else {
                continue;
            };
            for mount in self.mounts(router, &mut Vec::new()) {
                paths.push(RoutePath {
                    rooted: mount.rooted,
                    segments: route_segments(&format!("{}{prefix}{path}", mount.prefix)),
                    app: mount.app,
                });
            }
        }
        if paths.is_empty() {
            paths.push(RoutePath {
                rooted: false,
                segments: route_segments(path),
                app: None,
            });
        }
        paths.dedup();
        paths
    }
}

/// What a client class sends its requests to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ClientClass {
    /// The network, unless it is created with a transport for an application.
    Http,
    /// An application in the process.
    App,
}

/// Whether a dotted name is an HTTP client class requests are followed from, besides their
/// subclasses in the workspace: the clients of httpx, and the test clients built on them.
fn client_class_name(qualified: &str) -> Option<ClientClass> {
    if matches!(
        qualified,
        "fastapi.testclient.TestClient" | "starlette.testclient.TestClient"
    ) {
        return Some(ClientClass::App);
    }
    ["httpx.", "httpx2."]
        .iter()
        .filter_map(|package| qualified.strip_prefix(package))
        .map(|class| class.strip_prefix("_client.").unwrap_or(class))
        .any(|class| matches!(class, "AsyncClient" | "BaseClient" | "Client"))
        .then_some(ClientClass::Http)
}

/// A client sending requests to an application in the process.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Client {
    /// Whether its requests are relative to the root of the application.
    rooted: bool,
    /// The applications it may send its requests to, or `None` when they are not known.
    apps: Option<BTreeSet<RouterId>>,
}

impl Client {
    /// A client nothing more is known about.
    const UNKNOWN: Self = Self {
        rooted: false,
        apps: None,
    };

    /// What holds for both this client and `other`.
    fn or(mut self, other: &Self) -> Self {
        self.rooted &= other.rooted;
        self.apps = match (self.apps, &other.apps) {
            (Some(mut apps), Some(others)) => {
                apps.extend(others.iter().cloned());
                Some(apps)
            }
            _ => None,
        };
        self
    }
}

/// The elements of a tuple, with the clients among them.
type Elements = Vec<Option<Client>>;

/// The elements either of two tuples may have.
fn merge_elements(mut elements: Elements, others: &Elements) -> Elements {
    if elements.len() < others.len() {
        elements.resize(others.len(), None);
    }
    for (element, other) in elements.iter_mut().zip(others) {
        *element = match (element.take(), other) {
            (Some(client), Some(other)) => Some(client.or(other)),
            (client, other) => client.or_else(|| other.clone()),
        };
    }
    elements
}

/// Which expressions of the scopes are clients, found by following clients from where they
/// are created through fixtures, calls and return values.
struct Clients<'g, 'w> {
    graph: &'g Graph<'w>,
    /// The routers and applications at the top level of modules.
    routers: &'g HashMap<RouterId, Router>,
    classes: HashMap<(ModuleId, DottedName), Option<ClientClass>>,
    /// The client classes of the workspace.
    client_classes: HashSet<(ModuleId, String)>,
    /// The methods of those classes by name, as the module and class of each.
    methods: HashMap<&'g str, Vec<(ModuleId, &'g str)>>,
    /// The names of the methods among them returning a client.
    chaining: HashSet<&'g str>,
    chains: HashMap<ModuleId, Vec<ModuleId>>,
    /// Per scope, the names holding a client.
    names: HashMap<(ModuleId, usize), HashMap<String, Client>>,
    /// Functions and fixtures returning a client.
    providers: HashMap<(ModuleId, String), Client>,
    /// Parameters passed a client by a caller.
    parameters: HashMap<(ModuleId, usize, String), Client>,
    /// Names at the top level of modules holding a client.
    globals: HashMap<(ModuleId, String), Client>,
    /// The same for tuples with clients: the names of scopes holding one, the functions and
    /// fixtures returning one, and the names at the top level of modules holding one.
    tuple_names: HashMap<(ModuleId, usize, String), Elements>,
    tuple_providers: HashMap<(ModuleId, String), Elements>,
    tuple_globals: HashMap<(ModuleId, String), Elements>,
    /// Parameters filled in by fixtures from outside of the workspace, and functions,
    /// annotated with a class of clients that always send their requests to an application.
    /// They are clients nothing more is known about, unless a client is followed to them.
    annotated_parameters: HashSet<(ModuleId, usize, &'g str)>,
    annotated_functions: HashSet<(ModuleId, &'g str)>,
    /// Whether the annotations are used yet. They are left out until the clients that can
    /// be followed are, as those tell more.
    use_annotations: bool,
    router_classes: RouterClasses<'g, 'w>,
    /// The functions whose returned clients are being found.
    evaluating: Vec<(ModuleId, usize)>,
    changed: bool,
}

impl<'g, 'w> Clients<'g, 'w> {
    fn new(graph: &'g Graph<'w>, routers: &'g HashMap<RouterId, Router>) -> Self {
        let mut clients = Self {
            graph,
            routers,
            classes: HashMap::new(),
            client_classes: HashSet::new(),
            methods: HashMap::new(),
            chaining: HashSet::new(),
            chains: HashMap::new(),
            names: HashMap::new(),
            providers: HashMap::new(),
            parameters: HashMap::new(),
            globals: HashMap::new(),
            tuple_names: HashMap::new(),
            tuple_providers: HashMap::new(),
            tuple_globals: HashMap::new(),
            annotated_parameters: HashSet::new(),
            annotated_functions: HashSet::new(),
            use_annotations: false,
            router_classes: RouterClasses {
                graph,
                known: HashMap::new(),
            },
            evaluating: Vec::new(),
            changed: true,
        };
        for module in 0..graph.modules.len() {
            for (index, scope) in graph.modules[module].api.scopes.iter().enumerate() {
                let mut is_client = |annotation: &[DottedName]| {
                    annotation
                        .iter()
                        .any(|name| clients.class(module, name) == Some(ClientClass::App))
                };
                let mut annotated: Vec<_> = scope
                    .parameters
                    .iter()
                    .filter(|(name, annotation)| {
                        scope.injected
                            && !scope.parametrized.contains(name)
                            && is_client(annotation)
                    })
                    .map(|(name, _)| (module, index, name.as_str()))
                    .collect();
                if !annotated.is_empty() {
                    let chain = pytest::conftest_chain(graph, module);
                    annotated.retain(|(_, _, name)| {
                        let from = usize::from(scope.function.as_deref().is_some_and(|function| {
                            graph.modules[module].pytest.is_fixture_of(name, function)
                        }));
                        pytest::fixture_definitions(graph, &chain, name, from).is_empty()
                    });
                }
                let function = scope
                    .function
                    .as_deref()
                    .filter(|_| is_client(&scope.return_annotation));
                clients.annotated_parameters.extend(annotated);
                clients
                    .annotated_functions
                    .extend(function.map(|function| (module, function)));
            }
            for (name, class) in &graph.modules[module].api.classes {
                if clients.class(module, &(name.clone(), Vec::new())).is_none() {
                    continue;
                }
                clients.client_classes.insert((module, name.clone()));
                for (method, returns) in &class.methods {
                    clients
                        .methods
                        .entry(method.as_str())
                        .or_default()
                        .push((module, name.as_str()));
                    if returns
                        .iter()
                        .any(|class| class.0 == "Self" || clients.class(module, class).is_some())
                    {
                        clients.chaining.insert(method.as_str());
                    }
                }
            }
        }
        clients
    }

    fn scope(&self, module: ModuleId, index: usize) -> &'g Scope {
        &self.graph.modules[module].api.scopes[index]
    }

    /// What kind of client class `name` of `module` is, if any.
    fn class(&mut self, module: ModuleId, name: &DottedName) -> Option<ClientClass> {
        let key = (module, name.clone());
        if let Some(&known) = self.classes.get(&key) {
            return known;
        }
        // Classes deriving from themselves are not clients.
        self.classes.insert(key.clone(), None);
        let graph = self.graph;
        let (mut kind, classes) = classify(graph, module, name, client_class_name);
        for (module, class) in classes {
            let class = &graph.modules[module].api.classes[&class];
            let inherited = class
                .bases
                .iter()
                .filter_map(|base| self.class(module, base))
                .max();
            // A client created with an application sends its requests to it.
            kind = kind.max(match inherited {
                Some(ClientClass::Http) if class.takes_app => Some(ClientClass::App),
                inherited => inherited,
            });
        }
        self.classes.insert(key, kind);
        kind
    }

    /// The client created by calling `source` in a scope, if it creates one that sends its
    /// requests to an application in the process.
    fn created(&mut self, module: ModuleId, index: usize, source: &Source) -> Option<Client> {
        let in_process = match self.class(module, &source.callee) {
            Some(ClientClass::App) => true,
            Some(ClientClass::Http) => source.in_process,
            None => {
                let graph = self.graph;
                let mut clients = Vec::new();
                for function in graph.definitions(module, &source.callee.0, &source.callee.1) {
                    let api = &graph.modules[function.0].api;
                    let Some(&scope_index) = api.functions.get(&function.1) else {
                        continue;
                    };
                    // Functions calling each other are followed once.
                    if self.evaluating.contains(&(function.0, scope_index)) {
                        clients.extend(self.provided(&function));
                        continue;
                    }
                    self.evaluating.push((function.0, scope_index));
                    let scope = &api.scopes[scope_index];
                    let mut returned = Vec::new();
                    for expr in &scope.returns {
                        // A client the function is passed is the one passed by this call.
                        let mut parameters = Vec::new();
                        if !self.passed(scope, expr, &mut Vec::new(), &mut parameters) {
                            returned.extend(self.client(function.0, scope_index, expr));
                            continue;
                        }
                        for parameter in parameters {
                            let position = scope
                                .parameters
                                .iter()
                                .position(|(name, _)| name == parameter);
                            let argument = source.arguments.iter().find(|(slot, _)| match slot {
                                Slot::Position(index) => Some(*index) == position,
                                Slot::Keyword(keyword) => keyword == parameter,
                            });
                            returned.extend(match argument {
                                Some((_, argument)) => self.client(module, index, argument),
                                None => self.held(function.0, scope_index, parameter),
                            });
                        }
                    }
                    self.evaluating.pop();
                    if returned.is_empty() {
                        returned.extend(self.provided(&function));
                    }
                    clients.extend(returned);
                }
                return clients.into_iter().reduce(|a, b| a.or(&b));
            }
        };
        if !in_process {
            return None;
        }
        let scope = self.scope(module, index);
        let apps = match &source.app {
            None => None,
            // An application imported inside the function.
            Some(app) if app.1.is_empty() && scope.imports.contains_key(&app.0) => {
                let (level, from, name) = &scope.imports[&app.0];
                Some(
                    self.graph
                        .imported(module, *level, from.as_deref(), name)
                        .into_iter()
                        .filter(|id| self.routers.get(id).is_some_and(|router| router.is_app))
                        .collect::<BTreeSet<_>>(),
                )
                .filter(|apps| !apps.is_empty())
            }
            // An application created in the scope is none of those at the top level of a
            // module. What other local names hold is not known.
            Some(app) if scope.locals.contains(&app.0) => {
                let created = scope.sources.iter().any(|(name, expr)| {
                    *name == app.0
                        && app.1.is_empty()
                        && matches!(expr, ClientExpr::Call(source)
                            if self.router_classes.kind(module, &source.callee) == Some(true)
                                || router_class_name_of(&source.callee) == Some(true))
                });
                created.then(BTreeSet::new)
            }
            Some(app) => Some(
                self.graph
                    .definitions(module, &app.0, &app.1)
                    .into_iter()
                    .filter(|id| self.routers.get(id).is_some_and(|router| router.is_app))
                    .collect::<BTreeSet<_>>(),
            )
            .filter(|apps| !apps.is_empty()),
        };
        Some(Client {
            rooted: source.rooted,
            apps,
        })
    }

    /// Whether `expr` is a client passed to the function of `scope`, as it is or through
    /// methods returning a client, collecting the parameters it may be.
    fn passed(
        &self,
        scope: &'g Scope,
        expr: &'g ClientExpr,
        visiting: &mut Vec<&'g str>,
        parameters: &mut Vec<&'g str>,
    ) -> bool {
        let name = match expr {
            ClientExpr::Name(name) => name,
            ClientExpr::Call(source) => match source.callee.1.as_slice() {
                [method] if self.chaining.contains(method.as_str()) => &source.callee.0,
                _ => return false,
            },
            ClientExpr::Method(receiver, method) => {
                return self.chaining.contains(method.as_str())
                    && self.passed(scope, receiver, visiting, parameters);
            }
            ClientExpr::Tuple(_) | ClientExpr::Item(..) => return false,
        };
        // A name being followed already adds nothing.
        if visiting.contains(&name.as_str()) {
            return true;
        }
        visiting.push(name);
        let is_parameter = scope
            .parameters
            .iter()
            .any(|(parameter, _)| parameter == name);
        if is_parameter {
            parameters.push(name);
        }
        let mut is_passed = is_parameter;
        for (_, source) in scope
            .sources
            .iter()
            .filter(|(assigned, _)| assigned == name)
        {
            if !self.passed(scope, source, visiting, parameters) {
                return false;
            }
            is_passed = true;
        }
        is_passed
    }

    /// The client a function or fixture returns, if it returns one.
    fn provided(&self, function: &(ModuleId, String)) -> Option<Client> {
        self.providers.get(function).cloned().or_else(|| {
            (self.use_annotations
                && self
                    .annotated_functions
                    .contains(&(function.0, function.1.as_str())))
            .then_some(Client::UNKNOWN)
        })
    }

    /// The client `name` holds in a scope, if it holds one.
    fn held(&self, module: ModuleId, index: usize, name: &str) -> Option<Client> {
        if let Some(client) = self
            .names
            .get(&(module, index))
            .and_then(|names| names.get(name))
        {
            return Some(client.clone());
        }
        if self.use_annotations && self.annotated_parameters.contains(&(module, index, name)) {
            return Some(Client::UNKNOWN);
        }
        if self.scope(module, index).locals.contains(name) {
            return None;
        }
        self.graph
            .definitions(module, name, &[])
            .iter()
            .filter_map(|global| self.globals.get(global).cloned())
            .reduce(|a, b| a.or(&b))
    }

    /// The client `expr` evaluates to in a scope, if it is one.
    fn client(&mut self, module: ModuleId, index: usize, expr: &ClientExpr) -> Option<Client> {
        match expr {
            ClientExpr::Name(name) => self.held(module, index, name),
            ClientExpr::Call(source) => {
                // A method of a client returning a client, like `client.with_token(token)`.
                if let [method] = source.callee.1.as_slice()
                    && let Some(client) = self.held(module, index, &source.callee.0)
                {
                    return self.chaining.contains(method.as_str()).then_some(client);
                }
                self.created(module, index, source)
            }
            ClientExpr::Method(receiver, method) => self
                .client(module, index, receiver)
                .filter(|_| self.chaining.contains(method.as_str())),
            ClientExpr::Tuple(_) => None,
            ClientExpr::Item(tuple, item) => self
                .tuple(module, index, tuple)
                .and_then(|elements| elements.get(*item).cloned().flatten()),
        }
    }

    /// The elements of the tuple `expr` evaluates to in a scope, if it is one with clients.
    fn tuple(&mut self, module: ModuleId, index: usize, expr: &ClientExpr) -> Option<Elements> {
        let elements: Elements = match expr {
            ClientExpr::Tuple(elements) => elements
                .iter()
                .map(|element| self.client(module, index, element.as_ref()?))
                .collect(),
            ClientExpr::Name(name) => {
                if let Some(elements) = self.tuple_names.get(&(module, index, name.clone())) {
                    elements.clone()
                } else if self.scope(module, index).locals.contains(name) {
                    return None;
                } else {
                    self.graph
                        .definitions(module, name, &[])
                        .iter()
                        .filter_map(|global| self.tuple_globals.get(global).cloned())
                        .reduce(|a, b| merge_elements(a, &b))?
                }
            }
            // A function returning a tuple. The clients in it are those the function is
            // passed by any of its callers.
            ClientExpr::Call(source) => self
                .graph
                .definitions(module, &source.callee.0, &source.callee.1)
                .iter()
                .filter_map(|function| self.tuple_providers.get(function).cloned())
                .reduce(|a, b| merge_elements(a, &b))?,
            ClientExpr::Method(..) | ClientExpr::Item(..) => return None,
        };
        elements.iter().any(Option::is_some).then_some(elements)
    }

    /// The clients in the tuple `expr` evaluates to in a scope.
    fn in_tuple(&mut self, module: ModuleId, index: usize, expr: &ClientExpr) -> Vec<Client> {
        let elements = self.tuple(module, index, expr).unwrap_or_default();
        elements.into_iter().flatten().collect()
    }

    /// The clients code is handed with `expr`: the client it is, or those in the tuple it is.
    fn handed(&mut self, module: ModuleId, index: usize, expr: &ClientExpr) -> Vec<Client> {
        let mut clients = self.in_tuple(module, index, expr);
        clients.extend(self.client(module, index, expr));
        clients
    }

    /// Record that `key` holds a tuple of `elements`, besides those it is known to hold.
    fn record_tuple<K: std::hash::Hash + Eq>(
        map: &mut HashMap<K, Elements>,
        key: K,
        elements: Elements,
        changed: &mut bool,
    ) {
        match map.get_mut(&key) {
            Some(known) => {
                let merged = merge_elements(known.clone(), &elements);
                if merged != *known {
                    *known = merged;
                    *changed = true;
                }
            }
            None => {
                map.insert(key, elements);
                *changed = true;
            }
        }
    }

    /// Whether the scope is a method of a client class, whose instance is a client.
    fn is_client_method(&self, module: ModuleId, index: usize) -> bool {
        self.scope(module, index)
            .method_of
            .as_ref()
            .is_some_and(|method| {
                self.client_classes
                    .contains(&(module, method.class.clone()))
            })
    }

    /// Record that `key` holds `client`, besides the clients it is already known to hold.
    fn record<K: std::hash::Hash + Eq>(
        map: &mut HashMap<K, Client>,
        key: K,
        client: Client,
        changed: &mut bool,
    ) {
        match map.get_mut(&key) {
            Some(known) => {
                let merged = known.clone().or(&client);
                if merged != *known {
                    *known = merged;
                    *changed = true;
                }
            }
            None => {
                map.insert(key, client);
                *changed = true;
            }
        }
    }

    /// Find the names holding clients in a scope, from what is known so far.
    fn update(&mut self, module: ModuleId, index: usize) {
        let graph = self.graph;
        let scope = self.scope(module, index);
        let mut names: Vec<(String, Client)> = Vec::new();
        let mut tuples: Vec<(String, Elements)> = Vec::new();

        for (parameter, _) in &scope.parameters {
            let mut clients = Vec::new();
            // The fixtures filling in the parameter: the one of its name, or for a parameter
            // given values by `parametrize`, those it is given with `lf("name")`.
            let fixtures: Vec<&String> = match scope.parametrized.contains(parameter) {
                true => scope
                    .lazy_fixtures
                    .iter()
                    .filter(|(given, _)| given == parameter)
                    .map(|(_, fixture)| fixture)
                    .collect(),
                false => vec![parameter],
            };
            for name in fixtures.into_iter().filter(|_| scope.injected) {
                let chain = self
                    .chains
                    .entry(module)
                    .or_insert_with(|| pytest::conftest_chain(graph, module));
                // A fixture requesting its own name gets the fixture it overrides.
                let from = usize::from(scope.function.as_deref().is_some_and(|function| {
                    graph.modules[module].pytest.is_fixture_of(name, function)
                }));
                for fixture in pytest::fixture_definitions(graph, chain, name, from) {
                    clients.extend(self.provided(&fixture));
                    tuples.extend(
                        self.tuple_providers
                            .get(&fixture)
                            .map(|elements| (parameter.clone(), elements.clone())),
                    );
                }
            }
            clients.extend(
                self.parameters
                    .get(&(module, index, parameter.clone()))
                    .cloned(),
            );
            if let Some(client) = clients.into_iter().reduce(|a, b| a.or(&b)) {
                names.push((parameter.clone(), client));
            }
        }
        if self.is_client_method(module, index)
            && let Some(method) = &scope.method_of
        {
            names.push((method.instance.clone(), Client::UNKNOWN));
        }
        for (name, expr) in &scope.sources {
            if let Some(client) = self.client(module, index, expr) {
                names.push((name.clone(), client));
            }
            if let Some(elements) = self.tuple(module, index, expr) {
                tuples.push((name.clone(), elements));
            }
        }

        let mut changed = false;
        for (name, elements) in tuples {
            if scope.symbol.is_none() {
                let global = (module, name.clone());
                Self::record_tuple(
                    &mut self.tuple_globals,
                    global,
                    elements.clone(),
                    &mut changed,
                );
            }
            let key = (module, index, name);
            Self::record_tuple(&mut self.tuple_names, key, elements, &mut changed);
        }
        for (name, client) in names {
            if scope.symbol.is_none() {
                let global = (module, name.clone());
                Self::record(&mut self.globals, global, client.clone(), &mut changed);
            }
            let known = self.names.entry((module, index)).or_default();
            Self::record(known, name, client, &mut changed);
        }

        if let Some(function) = &scope.function {
            let mut provided = Vec::new();
            for returned in &scope.returns {
                provided.extend(self.client(module, index, returned));
            }
            if let Some(client) = provided.into_iter().reduce(|a, b| a.or(&b)) {
                let key = (module, function.clone());
                Self::record(&mut self.providers, key, client, &mut changed);
            }
            for returned in &scope.returns {
                if let Some(elements) = self.tuple(module, index, returned) {
                    let key = (module, function.clone());
                    Self::record_tuple(&mut self.tuple_providers, key, elements, &mut changed);
                }
            }
        }

        for (expr, used) in &scope.uses {
            let Use::Argument { callee, slot } = used else {
                continue;
            };
            let Some(client) = self.client(module, index, expr) else {
                continue;
            };
            for (target, function) in graph.definitions(module, &callee.0, &callee.1) {
                let api = &graph.modules[target].api;
                let Some(&scope) = api.functions.get(&function) else {
                    continue;
                };
                let parameters = &api.scopes[scope].parameters;
                let parameter = match slot {
                    Slot::Position(position) => parameters.get(*position).map(|(name, _)| name),
                    Slot::Keyword(keyword) => parameters
                        .iter()
                        .map(|(name, _)| name)
                        .find(|name| *name == keyword),
                };
                if let Some(parameter) = parameter {
                    let key = (target, scope, parameter.clone());
                    Self::record(&mut self.parameters, key, client.clone(), &mut changed);
                }
            }
        }
        self.changed |= changed;
    }

    /// Whether the client passed as an argument is followed into the function called.
    fn is_followed(&self, module: ModuleId, callee: &DottedName) -> bool {
        let definitions = self.graph.definitions(module, &callee.0, &callee.1);
        !definitions.is_empty()
            && definitions.iter().all(|(module, function)| {
                self.graph.modules[*module]
                    .api
                    .functions
                    .contains_key(function)
            })
    }

    /// Whether calling `method` of a client does nothing but what is followed: it is a
    /// method of a client class of the workspace, or one known not to send a request.
    fn is_followed_method(&self, method: &str) -> bool {
        self.methods.contains_key(method) || QUIET_CLIENT_METHODS.contains(&method)
    }

    /// The methods named `method` of the client classes of the workspace, which calling the
    /// method of a client may run.
    fn methods_named(&self, method: &str) -> Vec<NodeKey> {
        self.methods
            .get(method)
            .into_iter()
            .flatten()
            .map(|(module, class)| NodeKey::ClientMethod(*module, format!("{class}.{method}")))
            .collect()
    }
}

/// Replace the names and calls in `parts` with the strings they are, or with wildcards.
fn resolve_parts(graph: &Graph, module: ModuleId, parts: &[Part], depth: usize) -> Vec<Part> {
    resolve(graph, module, parts, depth, false)
}

/// Like [`resolve_parts`], keeping the parameters of the function the string is put together
/// in when `keep` is set, for replacing them with what a caller passes.
fn resolve(graph: &Graph, module: ModuleId, parts: &[Part], depth: usize, keep: bool) -> Vec<Part> {
    let mut resolved = Vec::new();
    for part in parts {
        match part {
            Part::Literal(_) | Part::Wildcard | Part::Rest => resolved.push(part.clone()),
            Part::OneOf(options) => resolved.push(Part::OneOf(
                options
                    .iter()
                    .map(|parts| resolve(graph, module, parts, depth + 1, keep))
                    .collect(),
            )),
            // What callers pass is not followed.
            Part::Parameter(_) if keep => resolved.push(part.clone()),
            Part::Parameter(_) => resolved.push(Part::Wildcard),
            Part::Name(name) => {
                let constant = graph
                    .definitions(module, &name.0, &name.1)
                    .into_iter()
                    .find_map(|(module, constant)| {
                        let parts = graph.modules[module].api.constants.get(&constant)?;
                        Some((module, parts))
                    });
                match constant {
                    Some((module, parts)) if depth < 8 => {
                        resolved.extend(resolve_parts(graph, module, parts, depth + 1));
                    }
                    _ => resolved.push(Part::Wildcard),
                }
            }
            Part::Call { callee, arguments } => {
                // The string the function returns, with its parameters replaced by the
                // arguments of the call.
                let functions: Vec<_> = graph
                    .definitions(module, &callee.0, &callee.1)
                    .into_iter()
                    .filter_map(|(target, function)| {
                        let api = &graph.modules[target].api;
                        Some((target, &api.scopes[*api.functions.get(&function)?]))
                    })
                    .collect();
                let returned = match functions.as_slice() {
                    [(target, scope)] if depth < 8 => {
                        scope.string_return().map(|parts| (*target, *scope, parts))
                    }
                    _ => None,
                };
                let Some((target, scope, returned)) = returned else {
                    resolved.push(Part::Wildcard);
                    continue;
                };
                for part in returned {
                    let Part::Parameter(parameter) = part else {
                        let part = std::slice::from_ref(part);
                        resolved.extend(resolve_parts(graph, target, part, depth + 1));
                        continue;
                    };
                    let position = scope
                        .parameters
                        .iter()
                        .position(|(name, _)| name == parameter);
                    let argument = arguments.iter().find(|(slot, _)| match slot {
                        Slot::Position(index) => Some(*index) == position,
                        Slot::Keyword(keyword) => keyword == parameter,
                    });
                    match argument {
                        Some((_, parts)) => {
                            resolved.extend(resolve(graph, module, parts, depth + 1, keep));
                        }
                        None => resolved.push(Part::Wildcard),
                    }
                }
            }
        }
    }
    resolved
}

/// Whether a string uses a parameter of the function it is put together in.
fn has_parameter(parts: &[Part]) -> bool {
    parts.iter().any(|part| match part {
        Part::Parameter(_) => true,
        Part::OneOf(options) => options.iter().any(|parts| has_parameter(parts)),
        _ => false,
    })
}

/// Replace the parameters in `parts` with what `value` gives for each.
fn substitute(parts: &[Part], value: &dyn Fn(&str) -> Vec<Part>) -> Vec<Part> {
    let mut substituted = Vec::new();
    for part in parts {
        match part {
            Part::Parameter(parameter) => substituted.extend(value(parameter)),
            Part::OneOf(options) => substituted.push(Part::OneOf(
                options
                    .iter()
                    .map(|parts| substitute(parts, value))
                    .collect(),
            )),
            part => substituted.push(part.clone()),
        }
    }
    substituted
}

/// The paths a request for the URL made of `parts` may be for. Requests to other hosts are
/// not served by the application.
fn request_paths(parts: &[Part], rooted: bool) -> Vec<RequestPath> {
    let unknown = |_: &str| vec![Part::Wildcard];
    alternatives(&substitute(parts, &unknown))
        .iter()
        .filter_map(|parts| request_path(parts, rooted))
        .collect()
}

/// Whether one of `paths` may be any path, as that of a URL that is not known.
fn is_any_path(paths: &[RequestPath]) -> bool {
    paths
        .iter()
        .any(|path| !path.rooted && path.segments.is_empty())
}

/// A request sent by a function to a URL it is passed, for the code calling the function.
struct PassedRequest {
    client: Client,
    /// The method of the client that is called.
    attribute: String,
    method: Option<String>,
    parts: Vec<Part>,
}

/// Find the requests of functions sent to URLs they are passed as arguments, as that of
/// `def fetch(client, url): return client.get(url)`, and give each to the code calling the
/// function, with the URL it passes. Returns those requests per scope, and the requests they
/// are, as the module, scope and index of each.
///
/// This leaves out functions that are used in another way than being called, such as being
/// passed to other code, as that code may call them with any URL.
#[allow(clippy::type_complexity)]
fn passed_requests(
    graph: &Graph,
    clients: &mut Clients,
) -> (
    HashMap<(ModuleId, usize), Vec<PassedRequest>>,
    HashSet<(ModuleId, usize, usize)>,
) {
    let mut passed: HashMap<(ModuleId, usize), Vec<PassedRequest>> = HashMap::new();
    let mut moved = HashSet::new();
    // The functions, and the requests of each that may be for any path because of a
    // parameter.
    let mut queue = Vec::new();
    for module in 0..graph.modules.len() {
        for (index, scope) in graph.modules[module].api.scopes.iter().enumerate() {
            if scope.function.is_none() || scope.injected || scope.method_of.is_some() {
                continue;
            }
            for (request_index, request) in scope.requests.iter().enumerate() {
                let Url::Parts(parts) = &request.url else {
                    continue;
                };
                let parts = resolve(graph, module, parts, 0, true);
                if !has_parameter(&parts) {
                    continue;
                }
                let Some(client) = clients.client(module, index, &request.receiver) else {
                    continue;
                };
                if is_any_path(&request_paths(&parts, client.rooted)) {
                    let request = PassedRequest {
                        client,
                        attribute: request.attribute.clone(),
                        method: request.method.clone(),
                        parts,
                    };
                    queue.push((module, index, Some(request_index), request, 0));
                }
            }
        }
    }
    if queue.is_empty() {
        return (passed, moved);
    }

    // Where each function is called, and the functions used in another way.
    type Call<'g> = (ModuleId, usize, &'g Option<PassedStrings>);
    let mut callers: HashMap<(ModuleId, &str), Vec<Call>> = HashMap::new();
    let mut values: HashSet<(ModuleId, String)> = HashSet::new();
    for module in 0..graph.modules.len() {
        let api = &graph.modules[module].api;
        for (name, path) in &api.values {
            values.extend(graph.definitions(module, name, path));
        }
        for (index, scope) in api.scopes.iter().enumerate() {
            for (callee, arguments) in &scope.calls {
                for (target, function) in graph.definitions(module, &callee.0, &callee.1) {
                    let functions = &graph.modules[target].api.functions;
                    if let Some((function, _)) = functions.get_key_value(&function) {
                        let callers = callers.entry((target, function.as_str())).or_default();
                        callers.push((module, index, arguments));
                    }
                }
            }
        }
    }
    let is_followed = |module: ModuleId, index: usize| {
        let scope = &graph.modules[module].api.scopes[index];
        let function = scope.function.as_ref().filter(|_| !scope.injected);
        function.is_some_and(|function| !values.contains(&(module, function.clone())))
    };

    while let Some((module, index, request_index, request, depth)) = queue.pop() {
        if !is_followed(module, index) {
            // The function may be called with any URL.
            if request_index.is_none() {
                passed.entry((module, index)).or_default().push(request);
            }
            continue;
        }
        moved.extend(request_index.map(|request_index| (module, index, request_index)));
        let scope = &graph.modules[module].api.scopes[index];
        let Some(function) = &scope.function else {
            continue;
        };
        let callers = callers.get(&(module, function.as_str()));
        for &(caller_module, caller_index, arguments) in callers.into_iter().flatten() {
            // What the caller passes as a parameter, which may be a parameter of its own.
            let value = |parameter: &str| {
                let position = scope
                    .parameters
                    .iter()
                    .position(|(name, _)| name == parameter);
                let argument = arguments.iter().flatten().find(|(slot, _)| match slot {
                    Slot::Position(index) => Some(*index) == position,
                    Slot::Keyword(keyword) => keyword == parameter,
                });
                match argument {
                    Some((_, parts)) => resolve(graph, caller_module, parts, 0, true),
                    None => vec![Part::Wildcard],
                }
            };
            let request = PassedRequest {
                client: request.client.clone(),
                attribute: request.attribute.clone(),
                method: request.method.clone(),
                parts: substitute(&request.parts, &value),
            };
            let is_open = has_parameter(&request.parts)
                && is_any_path(&request_paths(&request.parts, request.client.rooted));
            if is_open && depth < 3 {
                queue.push((caller_module, caller_index, None, request, depth + 1));
            } else {
                let passed = passed.entry((caller_module, caller_index)).or_default();
                passed.push(request);
            }
        }
    }
    (passed, moved)
}

/// Add the dependencies between the code sending API requests and the handlers of the routes
/// serving them to the graph.
pub(super) fn add_api_edges(graph_mut: &mut Graph) {
    let graph = &*graph_mut;
    let modules = 0..graph.modules.len();
    if modules.clone().all(|module| {
        let api = &graph.modules[module].api;
        api.routes.is_empty() && api.includes.is_empty()
    }) {
        return;
    }
    let mut routes = Routes::new(graph);

    let mut edges: Vec<(NodeKey, NodeKey)> = Vec::new();
    // What the routes depend on through their routers, which is followed from the routes
    // instead of from the code declaring it.
    let mut followed: HashSet<NodeKey> = HashSet::new();
    let mut followed_includes: HashSet<IncludeId> = HashSet::new();
    // The names referenced by code on behalf of what is followed from the routes.
    let mut references: Vec<(NodeKey, ModuleId, &DottedName)> = Vec::new();
    let mut served = Vec::new();
    for module in modules.clone() {
        for route in &graph.modules[module].api.routes {
            let owner = match &route.owner {
                Some(symbol) => NodeKey::Symbol(module, symbol.clone()),
                None => NodeKey::Body(module),
            };
            let handlers = match &route.handler {
                // The routes of a router created in a function are served by an application
                // that is only reached through the function.
                _ if route.is_local => Vec::new(),
                Handler::Symbol(symbol) => vec![(module, symbol.clone())],
                Handler::Reference(name) => graph.definitions(module, &name.0, &name.1),
            };
            // A handler that is not followed from requests stays a dependency of the code
            // registering it.
            if handlers.is_empty()
                && let Handler::Reference(name) = &route.handler
            {
                references.push((owner, module, name));
            }
            let routers = route
                .router
                .as_ref()
                .map(|router| routes.routers(module, router))
                .unwrap_or_default();
            let paths = routes.paths(route, &routers);
            for handler in handlers {
                for router in &routers {
                    let chain = routes.chain(router, &mut Vec::new());
                    for node in chain.nodes {
                        edges.push((NodeKey::Symbol(handler.0, handler.1.clone()), node.clone()));
                        followed.insert(node);
                    }
                    followed_includes.extend(chain.includes);
                }
                served.push(ServedRoute {
                    handler,
                    route,
                    paths: paths.clone(),
                });
            }
        }
    }

    for (id, router) in &routes.routers {
        if router.dependencies.is_empty() {
            continue;
        }
        let dependencies = NodeKey::RouterDependencies(id.0, id.1.clone());
        // Without routes to follow them from, they stay dependencies of the router.
        if !followed.contains(&dependencies) {
            edges.push((NodeKey::Symbol(id.0, id.1.clone()), dependencies.clone()));
        }
        edges.push((NodeKey::AllRoutes, dependencies.clone()));
    }
    for module in modules.clone() {
        let api = &graph.modules[module].api;
        for (name, router) in &api.routers {
            let dependencies = NodeKey::RouterDependencies(module, name.clone());
            for dependency in &router.dependencies {
                references.push((dependencies.clone(), module, dependency));
            }
        }
        for (index, include) in api.includes.iter().enumerate() {
            let owner = match &include.owner {
                Some(symbol) => NodeKey::Symbol(module, symbol.clone()),
                None => NodeKey::Body(module),
            };
            let is_followed = followed_includes.contains(&(module, index));
            // Without routes to follow it from, the router stays a dependency of the code
            // including it, and so do the dependencies given to the call.
            if !is_followed {
                references.push((owner.clone(), module, &include.child));
            }
            if include.dependencies.is_empty() {
                continue;
            }
            let dependencies = NodeKey::IncludeDependencies(module, index);
            if !is_followed {
                edges.push((owner, dependencies.clone()));
            }
            edges.push((NodeKey::AllRoutes, dependencies.clone()));
            for dependency in &include.dependencies {
                references.push((dependencies.clone(), module, dependency));
            }
        }
    }

    let mut clients = Clients::new(graph, &routes.routers);
    // Clients spread through fixtures, calls and return values until nothing new is found:
    // first those followed from where they are created, then those only known by annotations.
    for use_annotations in [false, true] {
        clients.use_annotations = use_annotations;
        clients.changed = true;
        let mut rounds = 0;
        while clients.changed && rounds < 32 {
            clients.changed = false;
            rounds += 1;
            for module in modules.clone() {
                for index in 0..graph.modules[module].api.scopes.len() {
                    clients.update(module, index);
                }
            }
        }
    }

    let (passed, moved) = passed_requests(graph, &mut clients);

    // The applications whose routes may all be requested by some code.
    let mut apps: BTreeSet<RouterId> = BTreeSet::new();
    for module in modules.clone() {
        let api = &graph.modules[module].api;
        for (index, scope) in api.scopes.iter().enumerate() {
            let mut from = match &scope.symbol {
                Some(symbol) => NodeKey::Symbol(module, symbol.clone()),
                None => NodeKey::Body(module),
            };
            // The requests of a method of a client class are sent by the code calling the
            // method. Those of methods like `__init__` are sent by all code using the class.
            if clients.is_client_method(module, index)
                && let Some(method) = &scope.method_of
                && !method.name.starts_with("__")
            {
                // The method is a symbol of its own when its class is at the top level of the
                // module.
                let symbol = format!("{}.{}", method.class, method.name);
                let code = match graph.bound[module].contains(&symbol) {
                    true => NodeKey::Symbol(module, symbol.clone()),
                    false => from,
                };
                from = NodeKey::ClientMethod(module, symbol);
                edges.push((from.clone(), code));
            }
            // The clients that may send any request.
            let mut unbounded: Vec<Client> = Vec::new();
            let mut requests = false;

            // The requests of the scope: the client, the method of it that is called, the
            // HTTP method and the URL of each.
            let mut sent: Vec<(Client, &str, Option<&str>, Vec<Part>)> = Vec::new();
            for (request_index, request) in scope.requests.iter().enumerate() {
                let Some(client) = clients.client(module, index, &request.receiver) else {
                    continue;
                };
                let method = request.method.as_deref();
                match &request.url {
                    Url::RouteName(name) => {
                        requests = true;
                        for method in clients.methods_named(&request.attribute) {
                            edges.push((from.clone(), method));
                        }
                        for served in served.iter().filter(|served| served.route.name == *name) {
                            edges.push((
                                from.clone(),
                                NodeKey::Symbol(served.handler.0, served.handler.1.clone()),
                            ));
                        }
                    }
                    // A request to a URL the function is passed is sent by its callers.
                    Url::Parts(_) if moved.contains(&(module, index, request_index)) => {
                        requests = true;
                    }
                    Url::Parts(parts) => {
                        let parts = resolve_parts(graph, module, parts, 0);
                        sent.push((client, &request.attribute, method, parts));
                    }
                }
            }
            for request in passed.get(&(module, index)).into_iter().flatten() {
                let method = request.method.as_deref();
                let parts = request.parts.clone();
                sent.push((request.client.clone(), &request.attribute, method, parts));
            }
            for (client, attribute, method, parts) in sent {
                // A client class of the workspace may send the request in its own way.
                for method in clients.methods_named(attribute) {
                    edges.push((from.clone(), method));
                }
                let paths = request_paths(&parts, client.rooted);
                requests |= !paths.is_empty();
                if is_any_path(&paths) {
                    unbounded.push(client);
                    continue;
                }
                for (served, path) in served
                    .iter()
                    .flat_map(|served| paths.iter().map(move |path| (served, path)))
                {
                    if method_matches(method, served.route.methods.as_deref())
                        && (served.paths.is_empty()
                            || served.paths.iter().any(|route| {
                                path_matches(path, route)
                                    && match (&client.apps, &route.app) {
                                        (Some(apps), Some(app)) => apps.contains(app),
                                        _ => true,
                                    }
                            }))
                    {
                        edges.push((
                            from.clone(),
                            NodeKey::Symbol(served.handler.0, served.handler.1.clone()),
                        ));
                    }
                }
            }
            // Any request may run the hooks, and be served by another route when the routes
            // change.
            if requests {
                edges.push((from.clone(), NodeKey::ApiHooks));
                edges.push((from.clone(), NodeKey::RouteTable));
            }

            // A client handed to code that is not followed may send any request. The methods
            // of a client class are that code for the clients they are called on.
            if !clients.is_client_method(module, index) {
                for (expr, used) in &scope.uses {
                    let is_followed = match used {
                        Use::Argument { callee, .. } => clients.is_followed(module, callee),
                        Use::Escape => false,
                    };
                    // A tuple is not followed into the function it is passed to.
                    unbounded.extend(clients.in_tuple(module, index, expr));
                    if !is_followed {
                        unbounded.extend(clients.client(module, index, expr));
                    }
                }
                for (receiver, method) in &scope.method_calls {
                    if !clients.is_followed_method(method) {
                        unbounded.extend(clients.client(module, index, receiver));
                    }
                }
            }
            for (receiver, method) in &scope.method_calls {
                if clients.methods.contains_key(method.as_str())
                    && clients.client(module, index, receiver).is_some()
                {
                    for method in clients.methods_named(method) {
                        edges.push((from.clone(), method));
                    }
                }
            }
            if !clients.is_client_method(module, index) {
                for expr in &scope.unbound {
                    unbounded.extend(clients.handed(module, index, expr));
                }
                // A tuple in a tuple is not followed.
                for expr in &scope.elements {
                    unbounded.extend(clients.in_tuple(module, index, expr));
                }
                // Only functions at the top level are followed to their callers.
                if scope.function.is_none() && scope.symbol.is_some() {
                    for expr in &scope.returns {
                        unbounded.extend(clients.handed(module, index, expr));
                    }
                }
            }
            match unbounded.into_iter().reduce(|a, b| a.or(&b)) {
                None => {}
                Some(Client {
                    apps: Some(reached),
                    ..
                }) => {
                    if reached.is_empty() {
                        edges.push((from.clone(), NodeKey::UnknownAppRoutes));
                    }
                    for app in reached {
                        edges.push((from.clone(), NodeKey::AppRoutes(app.0, app.1.clone())));
                        apps.insert(app);
                    }
                }
                Some(_) => edges.push((from, NodeKey::AllRoutes)),
            }
        }
    }

    edges.push((NodeKey::AllRoutes, NodeKey::ApiHooks));
    edges.push((NodeKey::AllRoutes, NodeKey::RouteTable));
    for served in &served {
        edges.push((
            NodeKey::AllRoutes,
            NodeKey::Symbol(served.handler.0, served.handler.1.clone()),
        ));
    }
    edges.push((NodeKey::UnknownAppRoutes, NodeKey::ApiHooks));
    edges.push((NodeKey::UnknownAppRoutes, NodeKey::RouteTable));
    for served in &served {
        if served.paths.is_empty() || served.paths.iter().any(|path| path.app.is_none()) {
            edges.push((
                NodeKey::UnknownAppRoutes,
                NodeKey::Symbol(served.handler.0, served.handler.1.clone()),
            ));
        }
    }
    for app in apps {
        let routes_of_app = NodeKey::AppRoutes(app.0, app.1.clone());
        edges.push((routes_of_app.clone(), NodeKey::ApiHooks));
        edges.push((routes_of_app.clone(), NodeKey::RouteTable));
        for served in served.iter().filter(|served| served.is_served_by(&app)) {
            edges.push((
                routes_of_app.clone(),
                NodeKey::Symbol(served.handler.0, served.handler.1.clone()),
            ));
        }
    }
    for module in modules {
        for hook in &graph.modules[module].api.hooks {
            edges.push((NodeKey::ApiHooks, NodeKey::Symbol(module, hook.clone())));
        }
    }

    let references: Vec<_> = references
        .into_iter()
        .map(|(from, module, name)| (from, module, name.clone()))
        .collect();
    let graph = graph_mut;
    for (from, to) in edges {
        let from = graph.node(from);
        let to = graph.node(to);
        graph.edge(from, to);
    }
    for (from, module, (name, path)) in references {
        let from = graph.node(from);
        graph.add_reference(module, from, &name, &path);
    }
}

/// Lines removing something that registers routes: a route decorator, a router, or a call
/// including a router or adding a route.
fn removes_registration(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim_start();
        let is_route_decorator = line.starts_with('@')
            && ROUTE_METHODS
                .iter()
                .chain(&["api_route", "route", "websocket"])
                .any(|method| line.contains(&format!(".{method}(")));
        is_route_decorator
            || [
                "include_router(",
                ".mount(",
                "add_api_route(",
                "add_route(",
                "add_websocket_route(",
                "add_api_websocket_route(",
                "APIRouter(",
                "FastAPI(",
            ]
            .iter()
            .any(|call| line.contains(call))
    })
}

/// Whether the changes may have changed which route serves a request, other than by adding
/// routes: a route, a router or a call including a router was modified or removed. The tests
/// that requested a route before such a change cannot be told from its new path.
pub(super) fn route_table_changed(graph: &Graph, changed_files: &[ChangedFile]) -> bool {
    changed_files.iter().any(|file| {
        let registrations = graph
            .modules_by_path
            .get(&file.path)
            .map(|&module| graph.modules[module].api.registrations.as_slice())
            .unwrap_or_default();
        let Some(changes) = &file.changes else {
            return !registrations.is_empty();
        };
        if changes.added_lines.is_empty() && changes.removals.is_empty() {
            // Renamed or copied.
            return !registrations.is_empty();
        }
        changes.removals.iter().any(|removal| {
            // Lines removed from a route decorator and alike, or from inside of one.
            removes_registration(&removal.text)
                || registrations.iter().any(|&(first, last)| {
                    first < removal.before_line && removal.before_line <= last
                })
        }) || registrations.iter().any(|&(first, last)| {
            // Lines added to a registration that was there before.
            let added = changes
                .added_lines
                .iter()
                .filter(|&&line| first <= line && line <= last)
                .count();
            added > 0 && added < (last - first + 1) as usize
        })
    })
}

#[cfg(test)]
mod tests {
    use ruff_python_ast::PySourceType;
    use ruff_python_parser::parse_unchecked_source;

    use super::{
        Asserted, ClientClass, LoopedNames, Part, RequestPath, RoutePath, alternatives,
        client_class_name, format_placeholders, method_matches, path_matches, request_path,
        route_segments,
    };

    #[test]
    fn finds_names_that_are_only_looped_over() {
        let source = "\
paths = ['/a', '/b']
changed = ['/a']
changed.append('/b')
passed = ['/a']
twice = ['/a']
twice = ['/b']
read = ['/a']
first = read[0]
count = len(read)
for path in paths:
    send(path)
urls = [path for path in paths]
for path in changed:
    send(path)
for path in twice:
    send(path)
send(passed)
";
        let parsed = parse_unchecked_source(source, PySourceType::Python);
        let mut names: Vec<_> = LoopedNames::of(&parsed.syntax().body).into_iter().collect();
        names.sort_unstable();
        // `path` is assigned by every loop, and reading `read[0]` and `len(read)` leaves
        // `read` as it is. `count`, `first` and `urls` are never used.
        assert_eq!(names, ["count", "first", "paths", "read", "urls"]);
    }

    #[test]
    fn reads_what_asserts_tell_about_strings() {
        let source = "\
assert path.startswith('/items')
assert response.url.path in ('/a', '/b')
assert '/health' == health
assert other.startswith(prefix)
changed = first()
changed = second()
assert changed == '/changed'
if condition:
    assert maybe == '/maybe'
with block():
    assert inside == '/inside'
";
        let parsed = parse_unchecked_source(source, PySourceType::Python);
        let mut asserted: Vec<_> = Asserted::of(&parsed.syntax().body).into_iter().collect();
        asserted.sort_by(|a, b| a.0.cmp(&b.0));
        let name = |name: &str| (name.to_string(), Vec::new());
        assert_eq!(
            asserted,
            [
                (name("health"), vec![vec![literal("/health")]]),
                (name("inside"), vec![vec![literal("/inside")]]),
                (name("path"), vec![vec![literal("/items"), Part::Rest]]),
                (
                    (
                        "response".to_string(),
                        vec!["url".to_string(), "path".to_string()]
                    ),
                    vec![vec![literal("/a")], vec![literal("/b")]]
                ),
            ]
        );
    }

    #[test]
    fn reads_paths_that_start_with_what_is_known() {
        let start = |start: &str| requested(&[literal(start), Part::Rest], true).unwrap();
        assert_eq!(start("/items/pr"), "/items/pr...");
        // A segment may follow, or none.
        assert_eq!(start("/items/"), "/items/*...");
        // The rest is in the query.
        assert_eq!(start("/items?page="), "/items");
        // Nothing is known of the path.
        assert_eq!(start("/"), ".../");
        assert_eq!(start(""), ".../");
    }

    #[test]
    fn matches_routes_starting_with_the_request() {
        let matches = |start: &str, route: &str| {
            let request = request_path(&[literal(start), Part::Rest], true).unwrap();
            let route = RoutePath {
                rooted: true,
                segments: route_segments(route),
                app: None,
            };
            path_matches(&request, &route)
        };
        assert!(matches("/items/1/pr", "/items/{id}/price"));
        assert!(!matches("/items/1/pr", "/items/{id}/stock"));
        assert!(!matches("/items/1/pr", "/items/{id}"));
        assert!(matches("/items", "/items/{id}/price"));
        assert!(matches("/items", "/items"));
        assert!(matches("/it", "/items"));
        assert!(!matches("/items", "/health"));
        // After a slash, the path may end or go on.
        assert!(matches("/items/", "/items"));
        assert!(matches("/items/", "/items/{id}/stock"));
        assert!(!matches("/items/", "/health/items"));
    }

    #[test]
    fn chooses_one_of_the_strings_a_part_may_be() {
        let parts = [
            literal("/v1"),
            Part::OneOf(vec![
                vec![literal("/a")],
                vec![literal("/b"), Part::Wildcard],
            ]),
        ];
        assert_eq!(
            alternatives(&parts),
            [
                vec![literal("/v1"), literal("/a")],
                vec![literal("/v1"), literal("/b"), Part::Wildcard],
            ]
        );
        // Too many combinations are left as a value that is not known.
        let many = Part::OneOf((0..65).map(|_| vec![literal("/a")]).collect());
        assert_eq!(alternatives(&[many]), [vec![Part::Wildcard]]);
    }

    fn literal(text: &str) -> Part {
        Part::Literal(text.to_string())
    }

    /// The path of a request, with `*` for segments that are not known and a leading `...`
    /// when the path may start anywhere.
    fn requested(parts: &[Part], rooted: bool) -> Option<String> {
        let RequestPath {
            rooted,
            segments,
            open,
        } = request_path(parts, rooted)?;
        let segments: Vec<_> = segments
            .iter()
            .map(|segment| segment.as_deref().unwrap_or("*"))
            .collect();
        Some(format!(
            "{}/{}{}",
            if rooted { "" } else { "..." },
            segments.join("/"),
            if open { "..." } else { "" }
        ))
    }

    #[test]
    fn reads_paths_of_literal_urls() {
        let path = |url: &str| requested(&[literal(url)], true).unwrap();
        assert_eq!(path("/items/1"), "/items/1");
        assert_eq!(path("/items/"), "/items");
        assert_eq!(path("/"), "/");
        assert_eq!(path("items"), "/items");
        assert_eq!(path("/items?limit=1#top"), "/items");
        assert_eq!(path("http://testserver/items/1"), "/items/1");
        assert_eq!(path("http://localhost:8000"), "/");
        // The path of a client with a `base_url` that has a path may start anywhere.
        assert_eq!(requested(&[literal("/items")], false).unwrap(), ".../items");
        assert_eq!(
            requested(&[literal("http://test/items")], false).unwrap(),
            "/items"
        );
    }

    #[test]
    fn skips_urls_of_other_hosts() {
        assert_eq!(
            requested(&[literal("https://example.com/items")], true),
            None
        );
        assert_eq!(requested(&[literal("https://example.com")], true), None);
    }

    #[test]
    fn reads_paths_of_urls_with_unknown_values() {
        let path = |parts: &[Part]| requested(parts, true).unwrap();
        assert_eq!(path(&[literal("/items/"), Part::Wildcard]), "/items/*");
        assert_eq!(
            path(&[literal("/items/"), Part::Wildcard, literal("/tags")]),
            "/items/*/tags"
        );
        assert_eq!(
            path(&[literal("/items/item-"), Part::Wildcard, literal("?x=1")]),
            "/items/*"
        );
        // A leading value may hold the start of the path.
        assert_eq!(path(&[Part::Wildcard, literal("/items")]), ".../items");
        assert_eq!(path(&[Part::Wildcard, literal("items/1")]), ".../*/1");
        assert_eq!(path(&[Part::Wildcard]), ".../");
        assert_eq!(
            path(&[literal("http://"), Part::Wildcard, literal("/items")]),
            ".../items"
        );
        assert_eq!(
            path(&[Part::Wildcard, Part::Wildcard, literal("/items")]),
            ".../items"
        );
    }

    #[test]
    fn replaces_format_placeholders() {
        assert_eq!(
            format_placeholders("/items/{}/tags/{name}"),
            [
                literal("/items/"),
                Part::Wildcard,
                literal("/tags/"),
                Part::Wildcard,
                literal("")
            ]
        );
    }

    fn matches(request: &str, route: &str) -> bool {
        let read = |path: &str| match path.strip_prefix("...") {
            Some(path) => (false, path.to_string()),
            None => (true, path.to_string()),
        };
        let (rooted, path) = read(request);
        let request = request_path(&[literal(&path.replace('*', "\u{0}"))], rooted).unwrap();
        let request = RequestPath {
            rooted: request.rooted,
            segments: request
                .segments
                .into_iter()
                .map(|segment| segment.filter(|segment| segment != "\u{0}"))
                .collect(),
            open: false,
        };
        let (rooted, path) = read(route);
        path_matches(
            &request,
            &RoutePath {
                rooted,
                segments: route_segments(&path),
                app: None,
            },
        )
    }

    #[test]
    fn matches_paths_from_the_root() {
        assert!(matches("/items/1", "/items/{item_id}"));
        assert!(matches("/items/*", "/items/{item_id}"));
        assert!(matches("/items/*", "/items/new"));
        assert!(matches("/", "/"));
        assert!(matches("/items", "/items/"));
        assert!(!matches("/items", "/items/{item_id}"));
        assert!(!matches("/items/1/tags", "/items/{item_id}"));
        assert!(!matches("/users/1", "/items/{item_id}"));
        assert!(!matches("/", "/items"));
    }

    #[test]
    fn matches_paths_that_may_start_anywhere() {
        // A route whose prefix is not known is the end of the request.
        assert!(matches("/api/v1/items/1", ".../items/{item_id}"));
        assert!(!matches("/api/v1/items", ".../items/{item_id}"));
        assert!(!matches("/1", ".../items/{item_id}"));
        // A request whose start is not known is the end of the route.
        assert!(matches(".../items/1", "/api/v1/items/{item_id}"));
        assert!(!matches(".../api/v1/items/1", "/items/{item_id}"));
        assert!(!matches(".../users/1", "/api/v1/items/{item_id}"));
        // When neither is known, their ends have to agree.
        assert!(matches(".../v1/items/1", ".../api/v1/items/{item_id}"));
        assert!(matches(".../api/v1/items/1", ".../items/{item_id}"));
        assert!(!matches(".../v1/users/1", ".../items/{item_id}"));
        // A request that is not known at all matches every route.
        assert!(matches(".../", "/items/{item_id}"));
    }

    #[test]
    fn matches_path_parameters_spanning_segments() {
        assert!(matches("/files/a/b/c", "/files/{path:path}"));
        assert!(matches("/files", "/files/{path:path}"));
        assert!(!matches("/other/a", "/files/{path:path}"));
        assert!(matches("/api/files/a/b", ".../files/{path:path}"));
        assert!(!matches("/api/other/a/b", ".../files/{path:path}"));
        assert!(matches(".../a/b", "/files/{path:path}"));
    }

    #[test]
    fn matches_methods() {
        let get = ["GET".to_string()];
        assert!(method_matches(Some("GET"), Some(&get)));
        assert!(method_matches(Some("HEAD"), Some(&get)));
        assert!(!method_matches(Some("POST"), Some(&get)));
        assert!(method_matches(None, Some(&get)));
        assert!(method_matches(Some("POST"), None));
    }

    #[test]
    fn recognizes_removed_registrations() {
        for text in [
            "@router.get(\"/items\")\n",
            "    @app.api_route(\"/items\", methods=[\"GET\"])\n",
            "app.include_router(items.router)\n",
            "router = APIRouter(prefix=\"/items\")\n",
            "    router.add_api_route(\"/ping\", ping)\n",
        ] {
            assert!(super::removes_registration(text), "{text}");
        }
        for text in [
            "    return cache.get(key)\n",
            "@pytest.fixture\n",
            "@lru_cache(maxsize=1)\n",
            "def read_item(item_id: int):\n",
        ] {
            assert!(!super::removes_registration(text), "{text}");
        }
    }

    #[test]
    fn knows_client_classes() {
        for name in [
            "httpx.Client",
            "httpx.AsyncClient",
            "httpx._client.BaseClient",
            "httpx2.AsyncClient",
        ] {
            assert_eq!(client_class_name(name), Some(ClientClass::Http), "{name}");
        }
        for name in [
            "starlette.testclient.TestClient",
            "fastapi.testclient.TestClient",
        ] {
            assert_eq!(client_class_name(name), Some(ClientClass::App), "{name}");
        }
        for name in ["httpx.Response", "requests.Session", "myapp.Client"] {
            assert_eq!(client_class_name(name), None, "{name}");
        }
    }
}
