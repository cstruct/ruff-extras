//! Tests for following API requests made by tests to FastAPI route handlers.

use std::path::PathBuf;

use ruff_extras::affected::{AffectedTests, ChangedFile, FileChanges, Removal, Workspace};

const ITEMS: &str = "src/shopapi/routers/items.py";
const USERS: &str = "src/shopapi/routers/users.py";
const MAIN: &str = "src/shopapi/main.py";

/// Tests whose requests cannot be told: `test_any_path` requests a computed URL, and
/// `test_wrapped` hands its client to a class.
const ANY_ROUTE: [&str; 2] = [
    "tests/test_misc.py::test_any_path",
    "tests/test_misc.py::test_wrapped",
];

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join(name)
        .canonicalize()
        .unwrap()
}

/// The tests of a fixture project affected by adding or modifying `line` of `path`.
fn affected_by_line(fixture: &str, path: &str, line: u32) -> (AffectedTests, Vec<String>) {
    let root = fixture_path(fixture);
    let workspace = Workspace::discover_project(&root).unwrap();
    let result = workspace.affected_tests(&[ChangedFile {
        path: root.join(path),
        changes: Some(FileChanges {
            added_lines: vec![line],
            removals: Vec::new(),
        }),
    }]);
    let node_ids = result
        .selectors
        .iter()
        .map(|selector| selector.node_id(&root))
        .collect();
    (result, node_ids)
}

/// The tests of the `fastapi_project` fixture affected by a change, without those sending
/// requests that cannot be told, which are affected by every route.
fn requesting(path: &str, line: u32) -> Vec<String> {
    let (_, mut node_ids) = affected_by_line("fastapi_project", path, line);
    for any in ANY_ROUTE {
        let position = node_ids.iter().position(|id| id == any);
        node_ids.remove(position.unwrap_or_else(|| panic!("{any} is not affected")));
    }
    node_ids
}

#[test]
fn requests_select_the_handler_of_the_matching_route() {
    // The body of `read_item`, serving `GET /items/{item_id}`.
    let (result, node_ids) = affected_by_line("fastapi_project", ITEMS, 18);
    assert_eq!(result.changed_symbols, ["shopapi.routers.items:read_item"]);
    assert_eq!(
        node_ids,
        [
            // `client.get("/items/1")`
            "tests/test_items.py::test_read_item",
            // `client.get(f"/items/{item_id}")`
            "tests/test_items.py::test_missing_item",
            "tests/test_misc.py::test_any_path",
            "tests/test_misc.py::test_wrapped",
        ]
    );
    let test = &result.tests[0];
    assert!(!test.changed);
    assert_eq!(test.trace, ["shopapi.routers.items:read_item"]);
}

#[test]
fn requests_match_the_method_of_the_route() {
    // `GET /items`, `POST /items` and `DELETE /items/{item_id}`.
    assert_eq!(
        requesting(ITEMS, 10),
        ["tests/test_items.py::test_list_items"]
    );
    assert_eq!(
        requesting(ITEMS, 23),
        ["tests/test_items.py::test_create_item"]
    );
    // Sent with `client.request("DELETE", url)`, where `url` is a local string, by the only
    // test of `TestDelete`.
    assert_eq!(requesting(ITEMS, 28), ["tests/test_items.py::TestDelete"]);
}

#[test]
fn requests_depend_on_what_the_handler_uses() {
    // `services.item_names` is only used by `list_items`. `read_item` uses another function
    // of the `services` module.
    assert_eq!(
        requesting("src/shopapi/services.py", 9),
        ["tests/test_items.py::test_list_items"]
    );
}

#[test]
fn clients_are_followed_into_the_functions_they_are_passed_to() {
    // `test_create_item` passes its client to `helpers.add_item`, which sends the request.
    let (result, _) = affected_by_line("fastapi_project", ITEMS, 23);
    let test = result
        .tests
        .iter()
        .find(|test| test.name == "test_create_item")
        .unwrap();
    assert_eq!(
        test.trace,
        [
            "tests.test_items:add_item",
            "tests.helpers:add_item",
            "shopapi.routers.items:create_item"
        ]
    );
}

#[test]
fn requests_of_fixtures_affect_the_tests_using_them() {
    // The `auth_client` fixture logs in with `client.post("/api/users/login")`.
    assert_eq!(
        requesting(USERS, 8),
        ["tests/test_users.py::test_authorized"]
    );
}

#[test]
fn prefixes_and_urls_are_resolved_through_constants() {
    // The users router is included with `prefix=API_PREFIX`, and the tests request
    // `f"{API_PREFIX}/users/7"` and `API_PREFIX + "/users/7/orders"` with an `AsyncClient`.
    assert_eq!(
        requesting(USERS, 13),
        ["tests/test_users.py::test_read_user"]
    );
    assert_eq!(
        requesting(USERS, 18),
        ["tests/test_users.py::test_read_orders"]
    );
}

#[test]
fn clients_at_the_top_level_of_modules_are_followed() {
    // `test_misc.py` has `client = TestClient(app)` at its top level, and the `auth_client`
    // fixture returns the client it requests.
    assert_eq!(
        requesting(MAIN, 13),
        [
            "tests/test_misc.py::test_health",
            "tests/test_users.py::test_authorized"
        ]
    );
}

#[test]
fn middleware_affects_all_tests_sending_requests() {
    let (_, node_ids) = affected_by_line("fastapi_project", MAIN, 19);
    assert_eq!(
        node_ids,
        [
            "tests/test_items.py",
            // Not `test_no_request`, and not `test_other_host`, which sends its request to
            // another host.
            "tests/test_misc.py::test_health",
            "tests/test_misc.py::test_any_path",
            "tests/test_misc.py::test_wrapped",
            "tests/test_users.py",
        ]
    );
}

#[test]
fn including_routers_affects_all_tests_importing_the_application() {
    let (_, node_ids) = affected_by_line("fastapi_project", MAIN, 7);
    assert_eq!(
        node_ids,
        [
            "tests/test_items.py",
            "tests/test_misc.py",
            "tests/test_users.py"
        ]
    );
}

#[test]
fn routes_of_application_factories_match_the_end_of_requests() {
    // The orders router is included with a prefix that is not a constant, in an application
    // created by a function. `read_order` serves `GET .../api/orders/{order_id}`.
    let (_, node_ids) = affected_by_line("fastapi_factory", "app/orders.py", 8);
    assert_eq!(
        node_ids,
        [
            // `client.get("/v1/api/orders/5")`, with a client from a fixture that yields a
            // subclass of `TestClient`.
            "tests/test_orders.py::test_read",
            // `client.get(app.url_path_for("order-detail", order_id=5))`
            "tests/test_orders.py::test_named",
            // Passes the client to a function with a parameter annotated as a client.
            "tests/test_orders.py::test_typed",
            // Keeps a client in `self.client`, which is not followed.
            "tests/test_orders.py::TestUnittest",
            // Not `test_unknown_route`, which requests `/v1/api/users/5`, and not
            // `test_custom_method`, which calls a method the subclass adds.
        ]
    );

    // `create_order` serves `POST .../api/orders/`, which the `create_order` method of the
    // client subclass requests.
    let (_, node_ids) = affected_by_line("fastapi_factory", "app/orders.py", 13);
    assert_eq!(
        node_ids,
        [
            "tests/test_orders.py::test_custom_method",
            "tests/test_orders.py::TestUnittest",
        ]
    );
}

const DEPENDENCIES: &str = "app/deps.py";

/// The tests of the `fastapi_dependencies` fixture affected by changes to a file.
fn affected_by_changes(
    path: &str,
    added_lines: &[u32],
    removed: Option<(u32, &str)>,
) -> Vec<String> {
    let root = fixture_path("fastapi_dependencies");
    let workspace = Workspace::discover_project(&root).unwrap();
    let result = workspace.affected_tests(&[ChangedFile {
        path: root.join(path),
        changes: Some(FileChanges {
            added_lines: added_lines.to_vec(),
            removals: removed
                .into_iter()
                .map(|(before_line, text)| Removal {
                    before_line,
                    text: text.to_string(),
                })
                .collect(),
        }),
    }]);
    result
        .selectors
        .iter()
        .map(|selector| selector.node_id(&root))
        .collect()
}

/// All tests of the `fastapi_dependencies` fixture sending requests. `test_no_request` uses
/// the client without sending one.
const REQUESTING: [&str; 5] = [
    "tests/api/test_api.py::test_read",
    "tests/api/test_api.py::test_list",
    "tests/api/test_api.py::test_other",
    "tests/api/test_api.py::test_ping",
    "tests/api/test_api.py::test_missing",
];

#[test]
fn route_dependencies_select_the_tests_requesting_the_route() {
    let read = ["tests/api/test_api.py::test_read"];
    // `db=Depends(get_db)`, which a unit test calls as well.
    assert_eq!(
        affected_by_changes(DEPENDENCIES, &[5], None),
        [read[0], "tests/unit/test_pure.py::test_direct"]
    );
    // `get_user(token=Depends(get_token))`, which `read_item` depends on.
    assert_eq!(affected_by_changes(DEPENDENCIES, &[9], None), read);
    // `@router.get(..., dependencies=[Depends(verify_route)])`
    assert_eq!(affected_by_changes(DEPENDENCIES, &[17], None), read);
    // `SettingsDep = Annotated[str, Depends(get_settings)]`
    assert_eq!(affected_by_changes(DEPENDENCIES, &[33], None), read);
    // `page: Pagination = Depends()` of `list_items`.
    assert_eq!(
        affected_by_changes(DEPENDENCIES, &[38], None),
        ["tests/api/test_api.py::test_list"]
    );
}

#[test]
fn router_dependencies_select_the_tests_requesting_its_routes() {
    let items = [
        "tests/api/test_api.py::test_read",
        "tests/api/test_api.py::test_list",
    ];
    // `APIRouter(prefix="/items", dependencies=[Depends(verify_router)])`
    assert_eq!(affected_by_changes(DEPENDENCIES, &[21], None), items);
    // `app.include_router(items.router, dependencies=[Depends(verify_include)])`
    assert_eq!(affected_by_changes(DEPENDENCIES, &[25], None), items);
}

#[test]
fn application_dependencies_select_the_tests_requesting_any_route() {
    // `FastAPI(dependencies=[Depends(verify_app)])`. `test_missing` requests a path without a
    // route, for which no dependencies run.
    assert_eq!(
        affected_by_changes(DEPENDENCIES, &[29], None),
        REQUESTING[..4]
    );
}

#[test]
fn routes_added_by_calls_are_followed() {
    // `router.add_api_route("/ping", ping)`
    assert_eq!(
        affected_by_changes("app/other.py", &[12], None),
        ["tests/api/test_api.py::test_ping"]
    );
}

#[test]
fn added_routes_select_the_tests_requesting_them() {
    // All lines of `list_items` and its decorator are new.
    assert_eq!(
        affected_by_changes("app/items.py", &[18, 19, 20], None),
        ["tests/api/test_api.py::test_list"]
    );
}

#[test]
fn modified_and_removed_routes_select_all_tests_sending_requests() {
    // The tests that requested a route at its old path cannot be told from the new one.
    let modified =
        affected_by_changes("app/items.py", &[18], Some((18, "@router.get(\"/all\")\n")));
    assert_eq!(modified, REQUESTING);

    let removed = affected_by_changes(
        "app/items.py",
        &[],
        Some((
            21,
            "\n\n@router.delete(\"/{item_id}\")\ndef delete_item(item_id: int):\n    return None\n",
        )),
    );
    assert_eq!(removed, REQUESTING);

    // A router with another prefix, and a router included with another prefix.
    let router = affected_by_changes(
        "app/items.py",
        &[8],
        Some((8, "router = APIRouter(prefix=\"/things\")\n")),
    );
    assert_eq!(router, REQUESTING);
    let included = affected_by_changes(
        "app/main.py",
        &[8],
        Some((8, "app.include_router(other.router, prefix=\"/v1\")\n")),
    );
    // Including a router is code at the top level of the module, which every test importing
    // the application depends on.
    assert_eq!(included, ["tests/api/test_api.py"]);
}

#[test]
fn changes_to_handlers_do_not_select_other_requests() {
    // The body of `list_items`, modified.
    assert_eq!(
        affected_by_changes("app/items.py", &[20], Some((20, "    return None\n"))),
        ["tests/api/test_api.py::test_list"]
    );
}

/// The tests of the `fastapi_apps` fixture affected by adding or modifying `line` of `path`.
/// The fixture has two applications of a class deriving from `FastAPI`, tests in files found
/// by the `python_files` setting, and a client class deriving from `httpx.AsyncClient`.
fn apps(path: &str, line: u32) -> Vec<String> {
    affected_by_line("fastapi_apps", path, line).1
}

#[test]
fn requests_match_the_routes_of_the_application_of_the_client() {
    // Both applications serve `GET /items/{item_id}`. The clients are created with
    // `ApiClient(app)`, and `test_local_app` requests the path from an application it creates.
    assert_eq!(
        apps("shop/items.py", 8)[0],
        "shop_tests/items.py::test_read_item"
    );
    assert_eq!(
        apps("admin/__init__.py", 8),
        ["admin_tests/items.py", "admin_tests/pairs.py"]
    );
}

#[test]
fn methods_of_a_client_that_are_not_called_may_request_anything() {
    // `send = client.get if method == "get" else client.head` and `send("/health")`: the
    // test depends on all routes of the application of the client, and on no other.
    assert_eq!(
        apps("admin/__init__.py", 13)[0],
        "admin_tests/items.py::test_methods"
    );
    let (result, _) = affected_by_line("fastapi_apps", "admin/__init__.py", 13);
    assert_eq!(
        result.tests[0].trace,
        ["<all routes of admin:app>", "admin:health"]
    );
}

#[test]
fn clients_are_followed_through_tuples() {
    // The `session` fixture returns `base_client, "secret"`. `test_unpacked` requests with
    // `client` of `client, token = session`, and `test_returned` with `client` of
    // `client, item = await pair(base_client)`, where `pair` returns `client, 1`.
    assert_eq!(
        apps("shop/items.py", 18)[..2],
        [
            "shop_tests/pairs.py::test_unpacked",
            "shop_tests/pairs.py::test_returned"
        ]
    );
    let (result, _) = affected_by_line("fastapi_apps", "shop/items.py", 18);
    assert_eq!(result.tests[0].trace, ["shop.items:delete_item"]);
    // `session[0].put("/items/1")` in `test_indexed`.
    assert_eq!(
        apps("shop/items.py", 23)[0],
        "shop_tests/pairs.py::test_indexed"
    );
}

#[test]
fn clients_are_followed_through_loops_over_pairs() {
    // `for client, item in ((await login(base_client), 1), (base_client, 2)):` and
    // `client.put(f"/items/{item}")` in `test_looped`.
    let (result, node_ids) = affected_by_line("fastapi_apps", "shop/items.py", 23);
    assert_eq!(
        node_ids[..2],
        [
            "shop_tests/pairs.py::test_indexed",
            "shop_tests/pairs.py::test_looped"
        ]
    );
    assert_eq!(result.tests[1].trace, ["shop.items:put_item"]);
    // The test requests no other route of the application.
    assert!(
        !apps("shop/items.py", 18)
            .iter()
            .any(|id| id == "shop_tests/pairs.py::test_looped")
    );
}

#[test]
fn requests_in_loops_over_lists_of_urls_match_each_url() {
    // `paths = ["/health", "/items/1"]` and `for path in paths: base_client.get(path)` in
    // `test_paths`, which requests the two routes and no other.
    let selected = |path: &str, line: u32| {
        apps(path, line)
            .iter()
            .any(|id| id == "shop_tests/pairs.py::test_paths")
    };
    assert!(selected("shop/__init__.py", 15));
    assert!(selected("shop/items.py", 8));
    assert!(!selected("shop/items.py", 13));
    assert!(!selected("shop/items.py", 18));
    assert!(!selected("shop/__init__.py", 10));
    let (result, _) = affected_by_line("fastapi_apps", "shop/__init__.py", 15);
    let test = result.tests.iter().find(|test| test.name == "test_paths");
    assert_eq!(test.unwrap().trace, ["shop:health"]);
}

#[test]
fn requests_of_parametrized_tests_match_each_value() {
    // `test_parametrized` is given `("delete", "/items/1")` and `("put", "/items/2")` as
    // `method` and `path`, and sends `getattr(base_client, method)(path)`.
    let selected = |path: &str, line: u32| {
        apps(path, line)
            .iter()
            .any(|id| id == "shop_tests/pairs.py::test_parametrized")
    };
    assert!(selected("shop/items.py", 18));
    assert!(selected("shop/items.py", 23));
    // It requests no route with another method or path.
    assert!(!selected("shop/items.py", 8));
    assert!(!selected("shop/items.py", 13));
    assert!(!selected("shop/__init__.py", 15));
    let (result, _) = affected_by_line("fastapi_apps", "shop/items.py", 18);
    let test = result
        .tests
        .iter()
        .find(|test| test.name == "test_parametrized");
    assert_eq!(test.unwrap().trace, ["shop.items:delete_item"]);
}

#[test]
fn clients_and_urls_are_followed_through_comprehensions() {
    // `[await client.get(TAGS) for client in (base_client, base_client)]`
    assert_eq!(
        apps("shop/items.py", 28)[..2],
        [
            "shop_tests/urls.py::test_comprehension",
            "shop_tests/urls.py::test_constant_in_list"
        ]
    );
}

#[test]
fn a_name_assigned_several_urls_is_any_of_them() {
    // `test_constant_in_list` loops over `(TAGS, "/items/1/price")` with `path`, a constant
    // of the module among the strings, and assigns `path = "/items/1/stock"` afterwards.
    // `test_indexed_list` loops over a list of the price and stock URLs, which it also reads
    // with `paths[0]` and `len(paths)`.
    let both = [
        "shop_tests/urls.py::test_constant_in_list",
        "shop_tests/urls.py::test_indexed_list",
    ];
    assert_eq!(apps("shop/items.py", 33)[..2], both);
    assert_eq!(apps("shop/items.py", 38)[..2], both);
    // None of them requests a route that cannot be told.
    for line in [8, 13, 18, 23] {
        let selected = apps("shop/items.py", line);
        assert!(
            selected.iter().all(|test| !test.contains("urls.py")),
            "{selected:?}"
        );
    }
}

/// The tests of `shop_tests/urls.py` requesting the tags, price and stock of an item, by the
/// lines of the handlers in `shop/items.py`.
fn url_tests(line: u32) -> Vec<String> {
    apps("shop/items.py", line)
        .into_iter()
        .filter_map(|id| Some(id.strip_prefix("shop_tests/urls.py::")?.to_string()))
        .collect()
}

#[test]
fn a_url_chosen_by_a_condition_is_either_of_the_urls() {
    // `path = "/items/1/price" if cheap else "/items/1/stock"` in `test_conditional`.
    let conditional = "test_conditional".to_string();
    assert!(url_tests(33).contains(&conditional));
    assert!(url_tests(38).contains(&conditional));
    assert!(!url_tests(28).contains(&conditional));
}

#[test]
fn requests_to_urls_passed_to_functions_are_sent_by_their_callers() {
    // `test_helper_url` calls `fetch_first(base_client, TAGS)`, which passes the URL on to
    // `fetch`, which requests it with `client.get(url)`.
    let helper = "test_helper_url".to_string();
    assert!(url_tests(28).contains(&helper));
    assert!(!url_tests(33).contains(&helper));
    assert!(!url_tests(38).contains(&helper));
    let (result, _) = affected_by_line("fastapi_apps", "shop/items.py", 28);
    let test = result.tests.iter().find(|test| test.name == helper);
    assert_eq!(test.unwrap().trace, ["shop.items:read_tags"]);
}

#[test]
fn parametrized_values_may_be_constants_and_sent_with_a_dictionary_of_methods() {
    // `test_parametrized_constants` is given `("get", TAGS)` and `("get", price_url())`, and
    // sends `send[method](url)` with `send = {"get": base_client.get, "head": ...}`.
    let parametrized = "test_parametrized_constants".to_string();
    assert!(url_tests(28).contains(&parametrized));
    assert!(url_tests(33).contains(&parametrized));
    assert!(!url_tests(38).contains(&parametrized));
}

#[test]
fn parametrized_arguments_given_as_lazy_fixtures_are_those_fixtures() {
    // `test_lazy_fixture` is given `lf("base_client")` as `session`, and requests the stock
    // of an item with it.
    let lazy = "test_lazy_fixture".to_string();
    assert!(url_tests(38).contains(&lazy));
    assert!(!url_tests(33).contains(&lazy));
    // It depends on the fixture, and so on the class of the client it creates.
    let (_, node_ids) = affected_by_line("fastapi_apps", "lib/testing.py", 8);
    assert!(
        node_ids.contains(&format!("shop_tests/urls.py::{lazy}")),
        "{node_ids:?}"
    );
}

#[test]
fn asserts_tell_what_a_url_that_is_put_together_may_be() {
    // `path = built("items", "1", "price")` is not known, and
    // `assert path.startswith("/items/1/pr")` tells how it starts.
    let start = "test_asserted_start".to_string();
    assert!(url_tests(33).contains(&start));
    assert!(!url_tests(38).contains(&start));
    assert!(!url_tests(28).contains(&start));
    // `assert path == "/items/1/stock"`
    let equal = "test_asserted_equal".to_string();
    assert!(url_tests(38).contains(&equal));
    assert!(!url_tests(33).contains(&equal));
}

#[test]
fn parametrized_arguments_are_not_fixtures() {
    // `test_not_a_fixture` is given `client` by `parametrize`, so it does not use the
    // fixture of that name, which requests `POST /login`.
    let selected = apps("shop/__init__.py", 10);
    assert!(
        selected
            .iter()
            .any(|id| id == "shop_tests/items.py::test_read_item")
    );
    assert!(
        selected.iter().all(|test| !test.contains("urls.py")),
        "{selected:?}"
    );
}

#[test]
fn tuples_with_clients_used_in_other_ways_may_request_anything() {
    // `sessions = [session]`, where the `session` fixture returns `client, "secret"`.
    let (result, node_ids) = affected_by_line("fastapi_apps", "admin/__init__.py", 13);
    assert_eq!(
        node_ids,
        ["admin_tests/items.py::test_methods", "admin_tests/pairs.py"]
    );
    assert_eq!(
        result.tests[1].trace,
        ["<all routes of admin:app>", "admin:health"]
    );
}

#[test]
fn urls_are_followed_into_the_functions_returning_them() {
    // `test_read_item` requests `item_url(1)`.
    let (result, _) = affected_by_line("fastapi_apps", "shop/items.py", 8);
    assert_eq!(result.tests[0].trace, ["shop.items:read_item"]);
    assert_eq!(
        apps("shop_tests/util.py", 13),
        ["shop_tests/items.py::test_read_item"]
    );
}

#[test]
fn clients_are_followed_through_methods_returning_a_client() {
    // `client.with_token("other").patch("/items/1")`
    assert_eq!(
        apps("shop/items.py", 13),
        ["shop_tests/items.py::test_patch_item"]
    );
}

#[test]
fn clients_are_followed_through_fixtures_and_helpers() {
    // The fixture `client` is defined by a function of another name, and returns what
    // `login` returns: the client it is passed, through `with_token` and `cast`. `login`
    // requests `POST /login`.
    assert_eq!(
        apps("shop/__init__.py", 10),
        [
            "shop_tests/items.py::test_read_item",
            "shop_tests/items.py::test_patch_item",
            "shop_tests/items.py::test_sessions",
            "shop_tests/pairs.py::test_looped",
        ]
    );
    // `for session in (owner, base_client): session.get("/health")`
    assert_eq!(
        apps("shop/__init__.py", 15)[0],
        "shop_tests/items.py::test_sessions"
    );
}

#[test]
fn clients_sending_requests_over_the_network_are_not_followed() {
    // `fetch_rates` requests a URL that is not known with a plain `httpx.AsyncClient`.
    // It is only affected by its own changes, and by no route.
    assert_eq!(
        apps("shop/rates.py", 6),
        ["shop_tests/items.py::test_rates"]
    );
}

#[test]
fn methods_of_client_classes_affect_the_tests_calling_them() {
    let (result, node_ids) = affected_by_line("fastapi_apps", "lib/testing.py", 14);
    // The method is part of the class, which every test with a client depends on. That is
    // all tests but `test_not_a_fixture`.
    assert_eq!(node_ids.len(), 16);
    assert!(
        node_ids
            .iter()
            .all(|id| !id.ends_with("test_not_a_fixture"))
    );
    let patch = result
        .tests
        .iter()
        .find(|test| test.name == "test_patch_item")
        .unwrap();
    assert_eq!(patch.trace, ["lib.testing:ApiClient.with_token"]);
}
