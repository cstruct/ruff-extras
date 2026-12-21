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

use std::collections::{HashMap, HashSet};

use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{
    Arguments, Expr, ExprCall, ExprContext, FStringPartRef, InterpolatedStringElement, Operator,
    Stmt, StmtClassDef, StmtFunctionDef,
};

use ruff_source_file::LineIndex;
use ruff_text_size::{Ranged, TextRange, TextSize};

use super::imports::{Graph, ModuleId, NodeKey, attribute_path};
use super::{ChangedFile, pytest};

/// A dotted name, `name.a.b`, as the name and its attributes.
type DottedName = (String, Vec<String>);

/// The decorators registering a route for a single HTTP method.
const ROUTE_METHODS: [&str; 8] = [
    "delete", "get", "head", "options", "patch", "post", "put", "trace",
];

/// The decorators registering code that may run for any request.
const HOOK_DECORATORS: [&str; 3] = ["exception_handler", "middleware", "on_event"];

/// Whether a dotted name is an HTTP client class requests are followed from, besides their
/// subclasses in the workspace: the clients of httpx, and the test clients built on them.
fn is_client_class_name(qualified: &str) -> bool {
    if matches!(
        qualified,
        "fastapi.testclient.TestClient" | "starlette.testclient.TestClient"
    ) {
        return true;
    }
    ["httpx.", "httpx2."]
        .iter()
        .filter_map(|package| qualified.strip_prefix(package))
        .map(|class| class.strip_prefix("_client.").unwrap_or(class))
        .any(|class| matches!(class, "AsyncClient" | "BaseClient" | "Client"))
}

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
    /// A value that is not known.
    Wildcard,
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
    /// The router the route is registered with, unless it is a local variable.
    router: Option<DottedName>,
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
}

/// The argument of a call a value is passed as.
#[derive(Debug)]
enum Slot {
    Position(usize),
    Keyword(String),
}

/// A use of a name that may hold a client, other than sending a request with it.
#[derive(Debug)]
enum Use {
    /// Passed to a call of `callee`.
    Argument { callee: DottedName, slot: Slot },
    /// Anything that may let other code use the value.
    Escape,
}

#[derive(Debug)]
enum Returned {
    Name(String),
    Call(Source),
}

/// `receiver.get(url)` and alike.
#[derive(Debug)]
struct Request {
    receiver: String,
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
    /// Whether pytest fills in the parameters with fixtures.
    injected: bool,
    /// The parameters and the names in their annotations.
    parameters: Vec<(String, Vec<DottedName>)>,
    return_annotation: Vec<DottedName>,
    /// All names assigned in the scope, which hide the names of the module.
    locals: HashSet<String>,
    /// Names assigned the result of a call.
    sources: Vec<(String, Source)>,
    /// Names assigned another name.
    aliases: Vec<(String, String)>,
    requests: Vec<Request>,
    uses: Vec<(String, Use)>,
    returns: Vec<Returned>,
    /// Calls whose result is not assigned to a name.
    unbound: Vec<Source>,
}

/// The routes, routers and client usage of a module.
#[derive(Debug, Default)]
pub(super) struct ApiInfo {
    /// Routers assigned to a name at the top level of the module.
    routers: HashMap<String, Router>,
    routes: Vec<Route>,
    /// The symbols holding middleware, exception handlers and event handlers.
    hooks: Vec<String>,
    includes: Vec<Include>,
    /// String constants at the top level of the module.
    constants: HashMap<String, Vec<Part>>,
    /// The bases of the classes at the top level of the module.
    classes: HashMap<String, Vec<DottedName>>,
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

fn strip_await(expr: &Expr) -> &Expr {
    match expr {
        Expr::Await(awaited) => &awaited.value,
        other => other,
    }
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

/// The pieces of a string expression. `locals` are the strings assigned to local names, and
/// `hidden` the other local names, which are not constants of the module.
fn string_parts(
    expr: &Expr,
    locals: &HashMap<String, Vec<Part>>,
    hidden: &HashSet<String>,
) -> Vec<Part> {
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
                                    parts.extend(string_parts(
                                        &interpolation.expression,
                                        locals,
                                        hidden,
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            parts
        }
        Expr::BinOp(binary) if binary.op == Operator::Add => {
            let mut parts = string_parts(&binary.left, locals, hidden);
            parts.extend(string_parts(&binary.right, locals, hidden));
            parts
        }
        Expr::Name(name) => match locals.get(name.id.as_str()) {
            Some(parts) => parts.clone(),
            None if hidden.contains(name.id.as_str()) => vec![Part::Wildcard],
            None => vec![Part::Name((name.id.to_string(), Vec::new()))],
        },
        Expr::Attribute(_) => match attribute_path(expr) {
            Some((name, _)) if hidden.contains(&name) => vec![Part::Wildcard],
            Some(name) => vec![Part::Name(name)],
            None => vec![Part::Wildcard],
        },
        // `"/items/{}".format(item_id)`
        Expr::Call(call) => match &*call.func {
            Expr::Attribute(attribute) if attribute.attr.as_str() == "format" => {
                string_parts(&attribute.value, locals, hidden)
                    .into_iter()
                    .flat_map(|part| match part {
                        Part::Literal(literal) => format_placeholders(&literal),
                        other => vec![other],
                    })
                    .collect()
            }
            _ => vec![Part::Wildcard],
        },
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
        .map(|prefix| string_parts(&prefix.value, &HashMap::new(), hidden))
        .unwrap_or_default();
    Some(Router {
        is_app,
        prefix,
        dependencies: router_dependencies(call)
            .map(referenced_names)
            .unwrap_or_default(),
    })
}

/// Collects all names assigned in a function, including its parameters.
#[derive(Default)]
struct AssignedNames(HashSet<String>);

impl<'ast> Visitor<'ast> for AssignedNames {
    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        if let Stmt::FunctionDef(function) = stmt {
            self.function(function);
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

/// Searches the code of a scope for routes, clients and requests.
struct Scanner<'i> {
    info: &'i mut ApiInfo,
    scope: Scope,
    /// Local names that may hold a client.
    candidates: HashSet<String>,
    /// Strings assigned to local names.
    strings: HashMap<String, Vec<Part>>,
    /// Routers created in the scope.
    routers: HashMap<String, Router>,
    /// Whether the scope is the body of a class, where assigned names become attributes that
    /// are not followed.
    is_class_body: bool,
}

impl Scanner<'_> {
    /// Whether `name` may hold a client: a local name that is a parameter or assigned
    /// something that may be one, or a name of the module.
    fn is_candidate(&self, name: &str) -> bool {
        self.candidates.contains(name)
            || (!self.scope.locals.contains(name) && self.info.names.contains(name))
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
            let router = attribute_path(&attribute.value)
                .filter(|(name, _)| !self.scope.locals.contains(name));
            self.info.registered.push(decorator.range());
            self.info.routes.push(Route {
                handler: Handler::Symbol(symbol.clone()),
                owner: Some(symbol.clone()),
                router,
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
        Some(Route {
            owner: self.scope.symbol.clone(),
            router: attribute_path(&attribute.value)
                .filter(|(name, _)| !self.scope.locals.contains(name)),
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

    /// The request sent by `call`, if it is a call like `client.get(url)`.
    fn request(&self, call: &ExprCall) -> Option<Request> {
        let Expr::Attribute(attribute) = &*call.func else {
            return None;
        };
        let Expr::Name(receiver) = &*attribute.value else {
            return None;
        };
        if !self.is_candidate(receiver.id.as_str()) {
            return None;
        }
        let arguments = &call.arguments;
        let (method, url) = match attribute.attr.as_str() {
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
            "websocket_connect" => (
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
            Some(url) => Url::Parts(string_parts(url, &self.strings, &self.scope.locals)),
        };
        Some(Request {
            receiver: receiver.id.to_string(),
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
                .map(|prefix| string_parts(prefix, &self.strings, &self.scope.locals))
                .unwrap_or_default(),
            dependencies: arguments
                .dependencies
                .map(referenced_names)
                .unwrap_or_default(),
            owner: self.scope.symbol.clone(),
        })
    }

    /// Handle a call whose result is assigned to `bound`, returned, or neither.
    fn call(&mut self, call: &ExprCall, bound: Option<&str>, returned: bool) {
        if let Some(request) = self.request(call) {
            self.scope.requests.push(request);
            self.visit_arguments(&call.arguments);
            return;
        }
        if let Some(include) = self.include(call) {
            self.info.registered.push(call.range());
            self.info.includes.push(include);
        }
        if let Some(route) = self.added_route(call) {
            self.info.registered.push(call.range());
            self.info.routes.push(route);
        }
        let Some(callee) = attribute_path(&call.func) else {
            self.visit_expr(&call.func);
            self.visit_arguments(&call.arguments);
            return;
        };
        // A method of a client that is not known may send requests.
        if let [method] = callee.1.as_slice()
            && self.is_candidate(&callee.0)
            && !QUIET_CLIENT_METHODS.contains(&method.as_str())
        {
            self.scope.uses.push((callee.0.clone(), Use::Escape));
        }
        if callee.1.is_empty() && QUIET_FUNCTIONS.contains(&callee.0.as_str()) {
            for argument in &call.arguments.args {
                if !matches!(argument, Expr::Name(_)) {
                    self.visit_expr(argument);
                }
            }
            return;
        }
        let source = Source {
            callee: callee.clone(),
            rooted: is_rooted(&call.arguments),
        };
        match bound.filter(|_| !self.is_class_body) {
            Some(name) => {
                if !self.is_module()
                    && let Some(router) = router_from_call(call, &self.scope.locals)
                {
                    self.routers.insert(name.to_string(), router);
                }
                self.candidates.insert(name.to_string());
                self.scope.sources.push((name.to_string(), source));
            }
            None if returned => self.scope.returns.push(Returned::Call(source)),
            None => {
                if !self.scope.unbound.contains(&source) {
                    self.scope.unbound.push(source);
                }
            }
        }

        // Clients passed to a function are followed into it.
        for (position, argument) in call.arguments.args.iter().enumerate() {
            self.argument(argument, &callee, Slot::Position(position));
        }
        for keyword in &call.arguments.keywords {
            match &keyword.arg {
                Some(name) => {
                    self.argument(&keyword.value, &callee, Slot::Keyword(name.id.to_string()));
                }
                None => self.visit_expr(&keyword.value),
            }
        }
    }

    fn argument(&mut self, argument: &Expr, callee: &DottedName, slot: Slot) {
        match argument {
            Expr::Name(name) if self.is_candidate(name.id.as_str()) => {
                self.scope.uses.push((
                    name.id.to_string(),
                    Use::Argument {
                        callee: callee.clone(),
                        slot,
                    },
                ));
            }
            other => self.visit_expr(other),
        }
    }

    /// Handle `name = value`.
    fn bind(&mut self, name: &str, value: &Expr) {
        match strip_await(value) {
            Expr::Call(call) => self.call(call, Some(name), false),
            Expr::Name(other) if self.is_candidate(other.id.as_str()) => {
                self.candidates.insert(name.to_string());
                self.scope
                    .aliases
                    .push((name.to_string(), other.id.to_string()));
            }
            value if is_string_expr(value) => {
                let parts = if self.strings.contains_key(name) {
                    // Assigned more than once.
                    vec![Part::Wildcard]
                } else {
                    string_parts(value, &self.strings, &self.scope.locals)
                };
                if self.is_module() {
                    self.info.constants.insert(name.to_string(), parts.clone());
                }
                self.strings.insert(name.to_string(), parts);
            }
            value => self.visit_expr(value),
        }
    }

    /// Handle a value returned or yielded by the scope.
    fn returned(&mut self, value: &Expr) {
        match strip_await(value) {
            Expr::Name(name) if self.is_candidate(name.id.as_str()) => {
                self.scope.returns.push(Returned::Name(name.id.to_string()));
            }
            Expr::Call(call) => self.call(call, None, true),
            value => self.visit_expr(value),
        }
    }
}

impl<'ast> Visitor<'ast> for Scanner<'_> {
    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        match stmt {
            Stmt::FunctionDef(function) => {
                self.register(function);
                visitor::walk_stmt(self, stmt);
            }
            Stmt::Assign(assign) => match assign.targets.as_slice() {
                [Expr::Name(name)] => self.bind(name.id.as_str(), &assign.value),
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
                    match (strip_await(&item.context_expr), variable) {
                        (Expr::Call(call), variable) => self.call(call, variable, false),
                        // `with client:` runs the lifespan of the application, and
                        // `with client as other:` returns the client itself.
                        (Expr::Name(name), variable) if self.is_candidate(name.id.as_str()) => {
                            if let Some(variable) = variable {
                                self.candidates.insert(variable.to_string());
                                self.scope
                                    .aliases
                                    .push((variable.to_string(), name.id.to_string()));
                            }
                        }
                        (context, _) => self.visit_expr(context),
                    }
                }
                self.visit_body(&with.body);
            }
            Stmt::Return(statement) => {
                if let Some(value) = &statement.value {
                    self.returned(value);
                }
            }
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        match expr {
            Expr::Call(call) => self.call(call, None, false),
            Expr::Yield(statement) => {
                if let Some(value) = &statement.value {
                    self.returned(value);
                }
            }
            Expr::Name(name)
                if name.ctx == ExprContext::Load && self.is_candidate(name.id.as_str()) =>
            {
                self.scope.uses.push((name.id.to_string(), Use::Escape));
            }
            // Reading an attribute of a client, like `client.headers`, does not hand the
            // client itself to other code.
            Expr::Attribute(_) if attribute_path(expr).is_some() => {}
            _ => visitor::walk_expr(self, expr),
        }
    }
}

impl ApiInfo {
    pub(super) fn collect(body: &[Stmt], is_test_file: bool, source: &str) -> Self {
        let mut info = Self::default();
        info.collect_names(body);

        // The statements at the top level of the module form a scope of their own.
        let mut module = Scanner {
            info: &mut info,
            scope: Scope::default(),
            candidates: HashSet::new(),
            strings: HashMap::new(),
            routers: HashMap::new(),
            is_class_body: false,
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
                        || (is_test_file && pytest::is_test_function(function));
                    let index = info.scan_function(function, name.clone(), injected);
                    info.functions.insert(name.clone(), index);
                    info.scopes[index].function = Some(name);
                }
                Stmt::ClassDef(class) => {
                    let name = class.name.id.to_string();
                    if is_test_file && pytest::is_test_class(class) {
                        info.scan_test_class(class, &name);
                    } else {
                        info.scan_class(class, &name, &name, false);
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
                    let bases = class
                        .arguments
                        .iter()
                        .flat_map(|arguments| &arguments.args)
                        .filter_map(attribute_path)
                        .collect();
                    self.classes.insert(class.name.id.to_string(), bases);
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
            if let Some(router) = router_from_call(call, &HashSet::new()) {
                self.registered.push(range);
                self.routers.insert(name.to_string(), router);
            }
        } else if matches!(value, Expr::Name(_)) {
            self.names.insert(name.to_string());
        }
    }

    /// Scan a function as a scope of its own, returning the index of the scope. `symbol` is
    /// the symbol of the module the function is part of.
    fn scan_function(
        &mut self,
        function: &StmtFunctionDef,
        symbol: String,
        injected: bool,
    ) -> usize {
        let mut assigned = AssignedNames::default();
        assigned.function(function);
        assigned.visit_body(&function.body);

        let parameters = &function.parameters;
        let parameters: Vec<_> = parameters
            .posonlyargs
            .iter()
            .chain(&parameters.args)
            .chain(&parameters.kwonlyargs)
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
            candidates: parameters.iter().map(|(name, _)| name.clone()).collect(),
            scope: Scope {
                symbol: Some(symbol),
                injected,
                parameters,
                return_annotation: annotation_names(function.returns.as_deref()),
                locals: assigned.0,
                ..Scope::default()
            },
            info: self,
            strings: HashMap::new(),
            routers: HashMap::new(),
            is_class_body: false,
        };
        scanner.register(function);
        for decorator in &function.decorator_list {
            scanner.visit_decorator(decorator);
        }
        scanner.visit_parameters(&function.parameters);
        scanner.visit_body(&function.body);
        let scope = scanner.scope;
        self.scopes.push(scope);
        self.scopes.len() - 1
    }

    /// Scan the methods of a class, which are all part of `symbol`.
    fn scan_class(&mut self, class: &StmtClassDef, symbol: &str, name: &str, is_test: bool) {
        let mut loose = Scanner {
            scope: Scope {
                symbol: Some(symbol.to_string()),
                ..Scope::default()
            },
            info: self,
            candidates: HashSet::new(),
            strings: HashMap::new(),
            routers: HashMap::new(),
            is_class_body: true,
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
                Stmt::FunctionDef(function) if is_test && pytest::is_test_function(function) => {
                    self.scan_function(function, format!("{name}::{}", function.name.id), true);
                }
                Stmt::FunctionDef(function) => {
                    let injected = pytest::is_fixture(function);
                    self.scan_function(function, symbol.to_string(), injected);
                }
                Stmt::ClassDef(nested) if is_test && pytest::is_test_class(nested) => {
                    self.scan_test_class(nested, &format!("{name}::{}", nested.name.id));
                }
                Stmt::ClassDef(nested) => self.scan_class(nested, symbol, name, false),
                _ => {}
            }
        }
    }

    /// Scan a test class, whose tests are symbols of their own. Its other code is part of the
    /// scope of the class.
    fn scan_test_class(&mut self, class: &StmtClassDef, name: &str) {
        self.scan_class(class, &pytest::class_scope(name), name, true);
    }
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
}

/// The path of a request. Segments that are not literals are `None`.
#[derive(Debug, PartialEq, Eq)]
struct RequestPath {
    rooted: bool,
    segments: Vec<Option<String>>,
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
    for part in parts {
        match part {
            Part::Literal(literal) => url.extend(literal.chars().map(Some)),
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
    Some(RequestPath { rooted, segments })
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

/// A router defined at the top level of a module.
type RouterId = (ModuleId, String);

/// A call including a router: the module and the index of the call in it.
type IncludeId = (ModuleId, usize);

/// Where a router is mounted in an application.
#[derive(Clone, PartialEq, Eq)]
struct Mount {
    rooted: bool,
    prefix: String,
}

/// What the routes of a router depend on through the routers they are included into.
#[derive(Clone, Default)]
struct Chain {
    /// The routers, and the dependencies given to them and to the calls including them.
    nodes: Vec<NodeKey>,
    /// The calls including the routers.
    includes: Vec<IncludeId>,
}

struct Routes<'g, 'w> {
    graph: &'g Graph<'w>,
    /// The places each router is included.
    includes: HashMap<RouterId, Vec<(IncludeId, &'g Include)>>,
    mounts: HashMap<RouterId, Vec<Mount>>,
    chains: HashMap<RouterId, Chain>,
}

impl<'g> Routes<'g, '_> {
    fn router(&self, id: &RouterId) -> Option<&'g Router> {
        self.graph.modules[id.0].api.routers.get(&id.1)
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
            .filter(|id| self.router(id).is_some())
            .collect()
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
        };
        let mut mounts = Vec::new();
        if self.router(id).is_some_and(|router| router.is_app) {
            mounts.push(Mount {
                rooted: true,
                prefix: String::new(),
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
                        let Some(parent_prefix) = self
                            .router(&parent)
                            .and_then(|router| self.literal(parent.0, &router.prefix))
                        else {
                            mounts.push(unknown(prefix));
                            continue;
                        };
                        for mount in self.mounts(&parent, visiting) {
                            mounts.push(Mount {
                                rooted: mount.rooted,
                                prefix: format!("{}{parent_prefix}{prefix}", mount.prefix),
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
            .router(id)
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
            let Some(prefix) = self
                .router(router)
                .and_then(|definition| self.literal(router.0, &definition.prefix))
            else {
                continue;
            };
            for mount in self.mounts(router, &mut Vec::new()) {
                paths.push(RoutePath {
                    rooted: mount.rooted,
                    segments: route_segments(&format!("{}{prefix}{path}", mount.prefix)),
                });
            }
        }
        if paths.is_empty() {
            paths.push(RoutePath {
                rooted: false,
                segments: route_segments(path),
            });
        }
        paths.dedup();
        paths
    }
}

/// Whether the names of the scopes hold clients, found by following clients from where they
/// are created through fixtures, calls and return values.
struct Clients<'g, 'w> {
    graph: &'g Graph<'w>,
    classes: HashMap<(ModuleId, DottedName), bool>,
    chains: HashMap<ModuleId, Vec<ModuleId>>,
    /// Per scope, the names holding a client and whether its requests are relative to the
    /// root of the application.
    names: HashMap<(ModuleId, usize), HashMap<String, bool>>,
    /// Functions and fixtures returning a client.
    providers: HashMap<(ModuleId, String), bool>,
    /// Parameters passed a client by a caller.
    parameters: HashMap<(ModuleId, usize, String), bool>,
    /// Names at the top level of modules holding a client.
    globals: HashMap<(ModuleId, String), bool>,
    changed: bool,
}

impl<'g> Clients<'g, '_> {
    fn scope(&self, module: ModuleId, index: usize) -> &'g Scope {
        &self.graph.modules[module].api.scopes[index]
    }

    /// Whether `name` of `module` is a client class.
    fn is_client_class(&mut self, module: ModuleId, name: &DottedName) -> bool {
        let key = (module, name.clone());
        if let Some(&known) = self.classes.get(&key) {
            return known;
        }
        // Classes deriving from themselves are not clients.
        self.classes.insert(key.clone(), false);
        let graph = self.graph;
        let is_client = graph
            .qualified_names(module, &name.0, &name.1)
            .iter()
            .any(|qualified| is_client_class_name(qualified))
            || graph
                .definitions(module, &name.0, &name.1)
                .into_iter()
                .any(|(module, class)| {
                    graph.modules[module]
                        .api
                        .classes
                        .get(&class)
                        .is_some_and(|bases| {
                            bases.iter().any(|base| self.is_client_class(module, base))
                        })
                });
        self.classes.insert(key, is_client);
        is_client
    }

    /// Whether calling `source` in `module` creates a client, and if so whether its requests
    /// are relative to the root of the application.
    fn created(&mut self, module: ModuleId, source: &Source) -> Option<bool> {
        if self.is_client_class(module, &source.callee) {
            return Some(source.rooted);
        }
        self.graph
            .definitions(module, &source.callee.0, &source.callee.1)
            .iter()
            .filter_map(|function| self.providers.get(function).copied())
            .reduce(|a, b| a && b)
    }

    /// Whether `name` holds a client in a scope.
    fn held(&self, module: ModuleId, index: usize, name: &str) -> Option<bool> {
        if let Some(&rooted) = self
            .names
            .get(&(module, index))
            .and_then(|names| names.get(name))
        {
            return Some(rooted);
        }
        if self.scope(module, index).locals.contains(name) {
            return None;
        }
        self.graph
            .definitions(module, name, &[])
            .iter()
            .filter_map(|global| self.globals.get(global).copied())
            .reduce(|a, b| a && b)
    }

    /// Record that `key` holds a client. Whether its requests are relative to the root of
    /// the application only holds when it does for all clients it may be.
    fn record<K: std::hash::Hash + Eq>(
        map: &mut HashMap<K, bool>,
        key: K,
        rooted: bool,
        changed: &mut bool,
    ) {
        match map.get_mut(&key) {
            Some(known) if *known && !rooted => {
                *known = false;
                *changed = true;
            }
            Some(_) => {}
            None => {
                map.insert(key, rooted);
                *changed = true;
            }
        }
    }

    /// Find the names holding clients in a scope, from what is known so far.
    fn update(&mut self, module: ModuleId, index: usize) {
        let graph = self.graph;
        let scope = self.scope(module, index);
        let mut names: HashMap<String, bool> = HashMap::new();

        for (parameter, annotation) in &scope.parameters {
            let mut rooted = Vec::new();
            if annotation
                .iter()
                .any(|name| self.is_client_class(module, name))
            {
                // Nothing is known about the `base_url` of the client.
                rooted.push(false);
            }
            if scope.injected {
                let chain = self
                    .chains
                    .entry(module)
                    .or_insert_with(|| pytest::conftest_chain(graph, module));
                // A fixture requesting its own name gets the fixture it overrides.
                let from = usize::from(scope.function.as_ref() == Some(parameter));
                for fixture in pytest::fixture_definitions(graph, chain, parameter, from) {
                    rooted.extend(self.providers.get(&fixture));
                }
            }
            rooted.extend(self.parameters.get(&(module, index, parameter.clone())));
            if let Some(rooted) = rooted.into_iter().reduce(|a, b| a && b) {
                names.insert(parameter.clone(), rooted);
            }
        }
        for (name, source) in &scope.sources {
            if let Some(rooted) = self.created(module, source) {
                names.insert(name.clone(), rooted);
            }
        }
        // Aliases may be chained.
        for _ in 0..=scope.aliases.len() {
            for (name, other) in &scope.aliases {
                let rooted = names
                    .get(other)
                    .copied()
                    .or_else(|| self.held(module, index, other));
                if let Some(rooted) = rooted {
                    names.entry(name.clone()).or_insert(rooted);
                }
            }
        }

        let mut changed = false;
        let known = self.names.entry((module, index)).or_default();
        for (name, rooted) in names {
            if scope.symbol.is_none() {
                Self::record(
                    &mut self.globals,
                    (module, name.clone()),
                    rooted,
                    &mut changed,
                );
            }
            Self::record(known, name, rooted, &mut changed);
        }

        if let Some(function) = &scope.function {
            let mut provided = Vec::new();
            if scope
                .return_annotation
                .iter()
                .any(|name| self.is_client_class(module, name))
            {
                provided.push(false);
            }
            for returned in &scope.returns {
                provided.extend(match returned {
                    Returned::Name(name) => self.held(module, index, name),
                    Returned::Call(source) => self.created(module, source),
                });
            }
            if let Some(rooted) = provided.into_iter().reduce(|a, b| a && b) {
                let key = (module, function.clone());
                Self::record(&mut self.providers, key, rooted, &mut changed);
            }
        }

        for (name, used) in &scope.uses {
            let Use::Argument { callee, slot } = used else {
                continue;
            };
            let Some(rooted) = self.held(module, index, name) else {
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
                    Self::record(&mut self.parameters, key, rooted, &mut changed);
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
}

/// Replace the names in `parts` with the string constants they are, or with wildcards.
fn resolve_parts(graph: &Graph, module: ModuleId, parts: &[Part], depth: usize) -> Vec<Part> {
    let mut resolved = Vec::new();
    for part in parts {
        let Part::Name(name) = part else {
            resolved.push(part.clone());
            continue;
        };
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
    resolved
}

/// Add the dependencies between the code sending API requests and the handlers of the routes
/// serving them to the graph.
pub(super) fn add_api_edges(graph_mut: &mut Graph) {
    let graph = &*graph_mut;
    let modules = 0..graph.modules.len();
    if modules.clone().all(|module| {
        let api = &graph.modules[module].api;
        api.routes.is_empty() && api.routers.is_empty() && api.includes.is_empty()
    }) {
        return;
    }

    let mut routes = Routes {
        graph,
        includes: HashMap::new(),
        mounts: HashMap::new(),
        chains: HashMap::new(),
    };
    for module in modules.clone() {
        for (index, include) in graph.modules[module].api.includes.iter().enumerate() {
            for child in routes.routers(module, &include.child) {
                routes
                    .includes
                    .entry(child)
                    .or_default()
                    .push(((module, index), include));
            }
        }
    }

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
            let handlers = match &route.handler {
                Handler::Symbol(symbol) => vec![(module, symbol.clone())],
                Handler::Reference(name) => {
                    let handlers = graph.definitions(module, &name.0, &name.1);
                    // A handler that cannot be followed from requests stays a dependency of
                    // the code registering it.
                    if handlers.is_empty() {
                        let owner = match &route.owner {
                            Some(symbol) => NodeKey::Symbol(module, symbol.clone()),
                            None => NodeKey::Body(module),
                        };
                        references.push((owner, module, name));
                    }
                    handlers
                }
            };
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

    for module in modules.clone() {
        let api = &graph.modules[module].api;
        for (name, router) in &api.routers {
            if router.dependencies.is_empty() {
                continue;
            }
            let dependencies = NodeKey::RouterDependencies(module, name.clone());
            // Without routes to follow them from, they stay dependencies of the router.
            if !followed.contains(&dependencies) {
                edges.push((NodeKey::Symbol(module, name.clone()), dependencies.clone()));
            }
            edges.push((NodeKey::AllRoutes, dependencies.clone()));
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

    let mut clients = Clients {
        graph,
        classes: HashMap::new(),
        chains: HashMap::new(),
        names: HashMap::new(),
        providers: HashMap::new(),
        parameters: HashMap::new(),
        globals: HashMap::new(),
        changed: true,
    };
    // Clients spread through fixtures, calls and return values until nothing new is found.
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

    for module in modules.clone() {
        let api = &graph.modules[module].api;
        for (index, scope) in api.scopes.iter().enumerate() {
            let from = match &scope.symbol {
                Some(symbol) => NodeKey::Symbol(module, symbol.clone()),
                None => NodeKey::Body(module),
            };
            let mut all_routes = false;
            let mut requests = false;

            for request in &scope.requests {
                let Some(rooted) = clients.held(module, index, &request.receiver) else {
                    continue;
                };
                let method = request.method.as_deref();
                let path = match &request.url {
                    Url::RouteName(name) => {
                        requests = true;
                        for served in served.iter().filter(|served| served.route.name == *name) {
                            edges.push((
                                from.clone(),
                                NodeKey::Symbol(served.handler.0, served.handler.1.clone()),
                            ));
                        }
                        continue;
                    }
                    Url::Parts(parts) => {
                        request_path(&resolve_parts(graph, module, parts, 0), rooted)
                    }
                };
                // Requests to other hosts are not served by the application.
                let Some(path) = path else {
                    continue;
                };
                requests = true;
                if !path.rooted && path.segments.is_empty() {
                    all_routes = true;
                    continue;
                }
                for served in &served {
                    if method_matches(method, served.route.methods.as_deref())
                        && (served.paths.is_empty()
                            || served.paths.iter().any(|route| path_matches(&path, route)))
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

            // A client handed to code that is not followed may send any request.
            all_routes |= scope.uses.iter().any(|(name, used)| {
                clients.held(module, index, name).is_some()
                    && match used {
                        Use::Argument { callee, .. } => !clients.is_followed(module, callee),
                        Use::Escape => true,
                    }
            });
            all_routes |= scope
                .unbound
                .iter()
                .any(|source| clients.created(module, source).is_some());
            // Only functions at the top level are followed to their callers.
            all_routes |= scope.function.is_none()
                && scope.symbol.is_some()
                && scope.returns.iter().any(|returned| match returned {
                    Returned::Name(name) => clients.held(module, index, name).is_some(),
                    Returned::Call(source) => clients.created(module, source).is_some(),
                });
            if all_routes {
                edges.push((from, NodeKey::AllRoutes));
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
    use super::{
        Part, RequestPath, RoutePath, format_placeholders, is_client_class_name, method_matches,
        path_matches, request_path, route_segments,
    };

    fn literal(text: &str) -> Part {
        Part::Literal(text.to_string())
    }

    /// The path of a request, with `*` for segments that are not known and a leading `...`
    /// when the path may start anywhere.
    fn requested(parts: &[Part], rooted: bool) -> Option<String> {
        let RequestPath { rooted, segments } = request_path(parts, rooted)?;
        let segments: Vec<_> = segments
            .iter()
            .map(|segment| segment.as_deref().unwrap_or("*"))
            .collect();
        Some(format!(
            "{}/{}",
            if rooted { "" } else { "..." },
            segments.join("/")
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
        };
        let (rooted, path) = read(route);
        path_matches(
            &request,
            &RoutePath {
                rooted,
                segments: route_segments(&path),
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
            "starlette.testclient.TestClient",
            "fastapi.testclient.TestClient",
        ] {
            assert!(is_client_class_name(name), "{name}");
        }
        for name in ["httpx.Response", "requests.Session", "myapp.Client"] {
            assert!(!is_client_class_name(name), "{name}");
        }
    }
}
