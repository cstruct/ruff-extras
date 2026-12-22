# `ruff-extras affected-tests`

`ruff-extras affected-tests` prints the pytest tests affected by a change: tests that changed
themselves, and tests depending on code that changed. It reads changes from git:

```bash
# Uncommitted changes: the working tree compared with HEAD, including untracked files
ruff-extras affected-tests

# The working tree compared with another revision, or with its merge base with a branch
ruff-extras affected-tests HEAD~3
ruff-extras affected-tests --base origin/main

# A range of commits; `main...HEAD` compares HEAD with its merge base with main
ruff-extras affected-tests main..HEAD
ruff-extras affected-tests v1.0.0..v1.1.0

# Or any diff, or a list of changed paths
git diff --cached | ruff-extras affected-tests --diff -
```

The output is one pytest node ID per line, relative to the current directory. A file or class is
printed instead of its tests when all of them are affected:

```
packages/billing/tests/test_invoice.py::InvoiceTests::test_total
packages/shop/tests/test_cart.py::TestDiscount
packages/shop/tests/test_pricing.py::test_tax
tests/test_smoke.py
```

Nothing is printed when no test is affected. `pytest` runs every test when it is given no
arguments, so check for that before passing the output on:

```bash
tests=$(ruff-extras affected-tests --base origin/main)
[ -z "$tests" ] || pytest $tests
```

`--output-format json` lists every affected test with whether it `changed` itself and, if not, a
`trace` of the symbols leading from the test to the change. The node IDs printed by the text
format are listed under `node_ids`, and the changed symbols under `changed_symbols`:

```json
{
  "id": "packages/shop/tests/test_cart.py::test_currency",
  "file": "/repo/packages/shop/tests/test_cart.py",
  "name": "test_currency",
  "changed": false,
  "trace": ["conftest:settings", "conftest:load_settings", "shop.config:load_settings", "shop.config:DEFAULTS"]
}
```

## How tests are selected

Changes are mapped to symbols and followed through imports and references exactly as when
[tracing imports](affected.md#tracing-imports), over the uv workspace containing the current directory (or
`--project`). Without a uv workspace, the nearest directory with a `pyproject.toml`, or else the
git repository, is treated as a single package. Code outside every workspace member, such as
tests next to a virtual workspace root, is included as well.

Tests are found the way pytest finds them: `test*` functions, and `test*` methods of `Test*`
classes and of `unittest.TestCase` subclasses, in `test_*.py` and `*_test.py` files, or what the
`python_files`, `python_classes` and `python_functions` settings say. The settings are read
from `pytest.ini`, `pyproject.toml`, `tox.ini` or `setup.cfg` in the directory of a package and
in its parent directories up to the workspace root. Which of those pytest uses depends on where
it is run, so a test is what any of them collects. Each test is traced on its own, so changing
one method of a test class, or a function only some tests call, selects only those tests.
Likewise, changing a [method](affected.md#methods) of a class selects the tests that reach a call of a
method of that name, instead of all tests using the class. Changing other code in a test class
selects the whole class, as does a change reaching its base classes, whose tests it inherits.

Besides what it references, a test depends on:

- the fixtures it requests through parameters, `usefixtures` marks (on the test, its classes or
  in `pytestmark`), `request.getfixturevalue("name")`, and `lf("name")` or
  `lazy_fixture("name")` in `parametrize`. Parameters `parametrize` gives values are not
  fixtures. Fixtures are looked up like pytest
  does: in the test's module, then in the `conftest.py` of its directory and of each parent
  directory, including fixtures imported there, fixtures named with `name=`, and fixtures
  overriding one of the same name. A fixture that is not found there is registered in a way
  that is not followed, and is taken to be the fixtures of that name in the same package, or
  else anywhere in the workspace
- the fixtures those fixtures request, and autouse fixtures
- the hooks (`pytest_*`) and module-level code of those `conftest.py` files, and everything in
  the modules listed in `pytest_plugins`
- everything that runs when the test's module and its `conftest.py` files are imported: the
  module-level code of all modules they import, directly or indirectly

The last point means a change to module-level code that binds no name, like a call registering
a plugin, selects every test importing that module, even indirectly. So does a file changed
without line information, such as an untracked or renamed file, and a change to a package's
`pyproject.toml` selects every test importing that package.

## API requests

Nothing references a [FastAPI](https://fastapi.tiangolo.com/) route handler by name: a test
reaches it by sending a request. Tests therefore also depend on the handlers of the routes
they request:

```python
@router.get("/items/{item_id}")       # changing read_item selects test_read_item,
def read_item(item_id: int): ...      # and no test requesting another route


def test_read_item(client):
    assert client.get("/items/1").status_code == 200
```

- **Routes** are functions decorated with `@router.get(...)`, `post`, `put`, `patch`, `delete`,
  `head`, `options`, `trace`, `api_route` or `websocket`, or passed to `add_api_route` and
  alike. Their paths are put together from the `prefix` of the `APIRouter` and of the
  `include_router` and `mount` calls leading from the `FastAPI` application to it.
- **Clients** are what send requests to an application in the process: instances of the
  `TestClient` of Starlette and FastAPI, of `Client` and `AsyncClient` of `httpx` (or `httpx2`)
  created with an `app` or `transport` argument or a `base_url` on a test host, and of their
  subclasses in the workspace. Clients created without those send their requests over the
  network, to other services, and are not followed. A client is followed from where it is
  created: through assignments (also by `with ... as`, `for ... in (a, b)` and
  `for client, user in ((a, bob), (b, alice))`, in statements and comprehensions), fixtures
  returning or yielding it, functions it is passed to and returned from, `cast`, and methods
  returning a client such as `client.with_token(token)`. A client in a tuple is followed too,
  when a fixture or function returns `client, token` and the tuple is unpacked, as in
  `client, token = session`, or an element of it is taken, as in `session[0]`. Parameters
  annotated as a client are clients too when they are filled in by a fixture from outside of
  the workspace.
- **Requests** are calls of `get`, `post`, `put`, `patch`, `delete`, `head`, `options`,
  `request`, `stream` and `websocket_connect` on a client. A request depends on the handlers
  of the routes its method and URL match. URLs can be string literals, f-strings,
  concatenations, `str.format` calls and `url_path_for("name")`, and may use string constants,
  local variables, and functions returning such a string, like `item_url(item_id)`. A name
  assigned more than one string is any of them, and so is `"/a" if condition else "/b"`. The variable of a loop over strings, also in
  a comprehension, is each of them in turn, when the strings are written out in the loop, or
  in a list that a name is assigned once and that is only looped over and read:
  `paths = ["/a", BASE]`, `for path in paths:` and `paths[0]`. So is a parameter given values
  by `@pytest.mark.parametrize`, when they are written out in the decorator. Such a
  parameter is not filled in with the fixture of its name, but with the fixture a value
  names as `lf("name")` or `lazy_fixture("name")`. A request can also be sent with
  `getattr(client, method)(url)`, when `method` is such a parameter or variable and each of
  its values is one of the methods above, and with `send[method](url)`, when `send` is a
  dictionary like `{"get": client.get, "post": client.post}` that is only read. A request to
  a URL a function is passed, as in `def fetch(client, url): return client.get(url)`, is
  sent by the code calling the function, with the URL it passes, unless the function is also
  used in another way than being called. Values that are not known match any
  path segment. Absolute URLs to other hosts than the test
  server are skipped.

An assert tells what a URL is when the code putting it together does not, such as a URL
taken from a response:

```python
launch = urlsplit(response.json()["launchUrl"])
assert launch.path.startswith("/v1/launch")
await client.get(f"{launch.path}?{launch.query}")    # matches the routes under /v1/launch
```

`assert name.startswith("/a")` (also with a tuple of strings), `assert name == "/a"` and
`assert name in ("/a", "/b")` are read, for a name or an attribute like `launch.path`, and
apply to the whole function. A test passes only when its asserts hold, so the URL is what
they say wherever the test passes. Only asserts that are always reached count: those at the
top level of the function or in a `with` block, about a name that is assigned once.

A client is tied to the application it is created with, when that is an application at the top
level of a module, also of a class deriving from `FastAPI`. Its requests then only match the
routes of that application, so services with the same paths are kept apart. Routes registered
with an application created inside a function are only reached through that function, like the
routes a test defines for itself.

When part of a path is not known, the rest still has to match: a route included with
`prefix=settings.API_PREFIX` matches requests ending in its path, and a request for
`f"{base}/items/1"` matches routes ending in `/items/{item_id}`. The same applies to clients
created with a `base_url` that has a path.

A test depends on the handlers of *all* routes of the application of its client when its
requests cannot be told: the URL is computed in a way that is not followed, or the client is
handed to code that is not followed, such as a class, an attribute like `self.client` or a
container other than a tuple. So is a method of it that is not called, like `client.get` in
`send = {"get": client.get}`, and a tuple holding it that is used in another way than being
unpacked or indexed. When the application is not known either, that is all routes of the
workspace. The `trace` of a test tells, with a step like `<all routes of shop:app>`. The
methods a client subclass of the workspace adds are followed: their requests are those of the tests calling
them. Middleware, exception handlers and event handlers (`@app.middleware`,
`@app.exception_handler`, `@app.on_event`) are dependencies of every test sending requests.

Dependencies declared with `Depends` are followed from the routes they apply to, so changing
one selects the tests requesting those routes:

| Declared on | Selects the tests requesting |
| --- | --- |
| a parameter of the handler, or `dependencies=[...]` of its decorator | that route |
| `APIRouter(dependencies=[...])` | the routes of the router, and of routers included into it |
| `include_router(router, dependencies=[...])` | the routes of the included router |
| `FastAPI(dependencies=[...])` | any route of the application |

This holds for routers and applications assigned to a name at the top level of a module. The
code including a router does not depend on the router or its routes either; only changing the
`include_router` call itself selects every test importing that code.

A request is matched to the routes as they are after the change. When a route decorator, a
router, or a call including a router is modified or removed, the tests that requested the
route at its old path cannot be told, so all tests sending requests are selected. Adding a
route only selects the tests requesting it.

The lines of a diff are looked up in the files on disk. When a range does not end at the commit
that is checked out, or there are uncommitted changes, the files that differ from the end of the
range are treated as changed entirely, which selects more tests than necessary.

Not everything a test depends on is visible in its code. These are not followed:

- files that are not Python, such as test data and pytest configuration. Changes to `uv.lock`
  are followed, see [Changed dependencies](affected.md#changed-dependencies).
- packages used without being imported, such as a database driver named in a URL
- names in strings, such as `mock.patch("package.module.name")`, and dynamic imports. Methods
  named by strings are followed, see [Methods](affected.md#methods).
- methods called by code outside of the workspace on a value it is passed, when the class of
  the value does not derive from a class of that code: a library calling `write` on any
  object given to it as a file
- fixtures from installed plugins
- requests sent by clients that are not created in the workspace, such as one provided by a
  fixture of an installed plugin, unless the parameter holding it is annotated as a client
- requests sent over the network to an application under test that runs as a server of its own
