# ruff-extras

A static analyzer that enforces exception documentation in Python code. It verifies that all raised exceptions are documented in Google-style docstrings and flags docstring exceptions that are never actually raised. Optional extensions add framework-specific behavior. Built upon the excellent foundation provided by [Ruff and Ty](https://github.com/astral-sh/ruff).

![](./demo.gif)

## Installation

Download the archive for your platform from [GitHub Releases](https://github.com/DigitalDiabetesAnalytics/ruff-extras/releases),
extract it, and put `ruff-extras` on your `PATH`.

| Platform | Archive target |
| --- | --- |
| Linux x64 | `x86_64-unknown-linux-gnu` |
| Linux ARM64 | `aarch64-unknown-linux-gnu` |
| macOS Intel | `x86_64-apple-darwin` |
| macOS Apple Silicon | `aarch64-apple-darwin` |

Linux binaries are built on Ubuntu 22.04 and require glibc 2.35 or newer.
Each release includes `SHA256SUMS` to verify the downloaded archives.

To build from source, use nightly Rust:

```bash
rustup toolchain install nightly-2026-04-11 --profile minimal
cargo +nightly-2026-04-11 install --locked --git https://github.com/DigitalDiabetesAnalytics/ruff-extras.git
```

## Usage

To check your project simply run the CLI from the root of the project:
```console
> ruff-extras check --output-format concise --target-exceptions module.path.MyBaseException
src/foo.py:55:25: error[raise] Raises undocumented error MySpecificException
Found 1 diagnostic
```

The CLI currently only provides a `check` command that can be run to perform static analysis for a project.

Generic exception specializations are tracked independently. For example, an exception raised as
`NotFoundError[User]` must be documented as `NotFoundError[User]`, while still matching a
`NotFoundError` target-exception filter or handler.

## Configuration

Project configuration can be stored in `pyproject.toml`:

```toml
[tool.ruff-extras]
target-exceptions = ["package.errors.BaseError"]
extensions = ["fastapi"]
python = ".venv"
typeshed = "typings/typeshed"
extra-search-paths = ["packages/shared"]
output-format = "concise"
color = "auto"
show-analysis-gaps = "summary"
respect-ignore-files = true
exclude = ["generated", "tests/fixtures/**"]

[[tool.ruff-extras.context-manager-effects]]
function = "onetwo.base.error.suppress_api_error"
exception-parameter = "error_type"
effect = "optional"
```

Paths in `pyproject.toml` are relative to the project root. Command-line options take precedence
over this section, which in turn takes precedence over overlapping settings in `[tool.ty]`.
Positional check paths, `--project`, and verbosity remain command-line-only.

Context-manager effects model application-specific exception handling. `function` is the fully
qualified context-manager function and `exception-parameter` identifies the argument containing
the affected exception type. An effect of `suppress` prevents matching exceptions (including
subclasses) from propagating out of the context manager. An effect of `optional` keeps propagating
them, but does not require them to be documented.

```
Check a project for errors documenting errors

Usage: ruff-extras check [OPTIONS] [PATH]...

Arguments:
  [PATH]...
          List of files or directories to check [default: the project root]

Options:
      --project <PROJECT>
          Run the command within the given project directory.

          All `pyproject.toml` files will be discovered by walking up the directory tree from the given project directory,
          as will the project's virtual environment (`.venv`).

          Other command-line arguments (such as relative paths) will be resolved relative to the current working directory.

      --target-exceptions <FILTER>
          Set base exceptions to target when analyzing

      --extension <EXTENSION>
          Enable an analysis extension (can be passed multiple times)

          Possible values:
          - fastapi: Model FastAPI response documentation and dependency injection

      --python <PATH>
          Path to the Python environment.

          ruff-extras uses the Python environment to resolve type information and third-party dependencies.

          If not specified, ruff-extras will attempt to infer it from the `VIRTUAL_ENV` or `CONDA_PREFIX`
          environment variables, or discover a `.venv` directory in the project root or working directory.

          If a path to a Python interpreter is provided, e.g., `.venv/bin/python3`, ruff-extras will attempt to find
          an environment two directories up from the interpreter's path, e.g., `.venv`. At this time, ruff-extras
          does not invoke the interpreter to determine the location of the environment. This means that ruff-extras
          will not resolve dynamic executables such as a shim.

          ruff-extras will search in the resolved environment's `site-packages` directories for type information and
          third-party imports.

      --typeshed <PATH>
          Custom directory to use for stdlib typeshed stubs

      --extra-search-path <PATH>
          Additional path to use as a module-resolution source (can be passed multiple times)

  -v, --verbose...
          Use verbose output (or `-vv` and `-vvv` for more verbose output)

  -q, --quiet...
          Use quiet output (or `-qq` for silent output)

      --output-format <OUTPUT_FORMAT>
          The format to use for printing diagnostic messages

          Possible values:
          - full:    Print diagnostics verbosely, with context and helpful hints \[default\]
          - concise: Print diagnostics concisely, one per line

      --show-analysis-gaps[=<LEVEL>]
          Report places where exception analysis is incomplete

          Possible values:
          - summary: Print counts grouped by the reason analysis was incomplete
          - full:    Print source diagnostics as well as the summary

      --color <WHEN>
          Control when colored output is used

          Possible values:
          - auto:   Display colors if the output goes to an interactive terminal
          - always: Always display colors
          - never:  Never display colors

  -h, --help
          Print help (see a summary with '-h')

File selection:
      --respect-ignore-files
          Respect file exclusions via `.gitignore` and other standard ignore files. Use `--no-respect-gitignore` to disable

      --exclude <EXCLUDE>
          Glob patterns for files to exclude from static analysis.

          Uses gitignore-style syntax to exclude files and directories from type checking.
          Supports patterns like `tests/`, `*.tmp`, `**/__pycache__/**`.
```

## FastAPI extension

Enable FastAPI-specific analysis with `--extension fastapi`. The extension:

- Treats models in route `responses` dictionaries as exception documentation
- Propagates exceptions from `Depends(...)` and `Security(...)` parameter dependencies
- Supports dependencies declared through `Annotated`
- Supports route-level `dependencies=[Depends(...)]`
- Follows nested injected dependencies
- Resolves assignment-style and PEP 695 `type` aliases for `Annotated` dependencies
- Follows dependency factories and callable dependency objects

FastAPI behavior is disabled unless the extension is explicitly enabled.

To emit exception-documentation diagnostics only for FastAPI route handlers, select the
extension-provided entrypoint:

```bash
ruff-extras check --extension fastapi --entrypoint fastapi:route
```

The same setting can be configured in `pyproject.toml`:

```toml
[tool.ruff-extras]
extensions = ["fastapi"]
entrypoints = ["fastapi:route"]
```

Entrypoints restrict which functions start a check. Calls made by a selected route are still
followed transitively.

## Affected workspace packages

`ruff-extras affected` lists the packages in a [uv workspace](https://docs.astral.sh/uv/concepts/projects/workspaces/)
affected by a change. A package is affected when a file inside it changed, or when it depends on
an affected workspace member, directly or transitively, through `dependencies`,
`optional-dependencies`, `dependency-groups` or `tool.uv.dev-dependencies`.

```bash
# Compare the working tree with the merge base of origin/main
ruff-extras affected --base origin/main

# Or pipe in any diff, or a list of changed paths
git diff origin/main...HEAD | ruff-extras affected
git diff --name-only HEAD~1 | ruff-extras affected --output-format json
```

The workspace is found by walking up from the current directory (or `--project`) to the first
`pyproject.toml` declaring `[tool.uv.workspace]`. Paths in the diff are resolved relative to the
git repository root. Each changed file belongs to the member with the deepest directory
containing it; files outside every member, such as a virtual root's `uv.lock`, are listed under
`unowned_files` in the JSON output.

Pass files or directories to only list the packages affected through them: the packages inside
a directory, and the package a file or directory belongs to. Nothing is printed when none of
them is affected, which makes this a check of whether something needs to be rebuilt or deployed:

```bash
# Only the affected packages under apps/
ruff-extras affected --base origin/main apps/

# Is apps/api affected?
[ -n "$(ruff-extras affected --base origin/main apps/api)" ] && echo "deploy api"
```

### Tracing imports

By default any change to a package affects everything depending on it. With `--trace imports`,
packages are instead affected only when their code reaches a changed symbol:

```bash
ruff-extras affected --trace imports --base origin/main
```

Each changed line is mapped to the top-level statement containing it, which marks the names that
statement binds (`def`, `class`, assignments, imports) as changed, e.g. `core.math:multiply`.
Changes to other module-level code mark the module body as changed, which affects everything
importing that module. The code under `if __name__ == "__main__":` is not run by importing
the module, and only affects code using everything in the module. Starting from every module of a package, the trace follows:

- `from module import name` to that symbol, including re-exports through `__init__.py`
- `import module` to the names of the module that are used, as in `module.name`, or to
  everything in the module when it is used in another way, like being passed to a function
- `from module import *` to everything in the module
- references from a top-level definition to other top-level names in the same module
- imports inside functions and classes, which belong to the definition containing them. A
  module imported there with `from package import module` is followed to the names of it
  that are used, like one imported at the top level.
- the module bodies of parent packages, which run on import

Modules are found under each member's `src/` directory, or the member directory itself, and
imports are resolved within the workspace only. A module can also be imported by its path from
the first parent directory without an `__init__.py`, so `tests/helpers.py` is found as `helpers`
when `tests/` is not a package. A file is treated as entirely changed when the
diff has no line information for it (lists of paths, deleted or renamed-away files), and a
change to a member's `pyproject.toml` changes all of its modules. The JSON output lists the
changed symbols under `changed_symbols`.

#### Methods

The methods of a class are symbols of their own, like `core.shapes:Circle.area`, so a change
to one method does not affect everything using the class. Code does not reference a method by
a name that can be looked up: it accesses an attribute of some value. So a method is reached
by code that reaches both:

- the class of the method, or a class deriving from it, and
- an access of an attribute with the name of the method, on any value, anywhere in what the
  code depends on.

```python
class Cart:
    def add(self, price): ...     # reached by test_add
    def total(self): ...          # reached by nothing here

def test_add(cart):               # a fixture returning a Cart
    cart.add(10)
```

The class is not looked up from the value the attribute is accessed on, so a call of `add` on
anything reaches the `add` methods of all classes the code reaches. Attributes named by
strings count as accessed: `getattr(value, "add")`, `monkeypatch.setattr(value, "add", ...)`,
`patch.object(value, "add")`, `patch("package.module.Cart.add")` and `methodcaller("add")`.
When the name is not known, as in `getattr(value, name)`, every method of the classes `value`
may be an instance of is reached. Those are told from `self`, the annotation of a parameter,
the return annotation of the function `value` is assigned from, or the class it is created
from. Otherwise the methods of all classes the code reaches are. Reading fields, as in
`getattr(value, field.name) for field in dataclasses.fields(value)`, reaches no methods.

A method is part of its class instead, and affects everything using the class, when it may be
called without being named in the workspace:

- it has a name like `__init__` or `__eq__`
- it has a decorator other than `staticmethod`, `classmethod`, `property`, `cached_property`,
  `abstractmethod`, `override`, `overload`, `final`, `contextmanager`, `asynccontextmanager`,
  `cache`, `lru_cache`, the `setter` of a property, or a function of the workspace that only
  wraps the method: one that calls it, returns it or reads its attributes, like a decorator
  running the method in a transaction. Other decorators may register the method to be called
  later, like `@router.get("/")` or `@pytest.fixture`.
- its class has a metaclass other than `ABCMeta`, or a decorator other than `dataclass`,
  `final`, `runtime_checkable` or `total_ordering`
- a class outside of the workspace is a base of its class, or of a class deriving from its
  class: such a class may call the methods it expects, as `logging.Handler` calls `emit`.
  `object`, `ABC`, `Generic` and `Protocol` are not taken to.
- a test class derives from its class, as pytest calls the tests and fixtures it inherits
- the class uses it by its plain name, as in `run = start`

Removing a method changes its class. Classes defined inside functions or other classes are
part of the definition containing them.

Paths narrow the trace to the code inside them. A package is then only affected by what its
modules in the paths reach, and by changes to its files in them, so a path can single out part
of a package:

```bash
# Packages under apps/ whose code reaches a changed symbol
ruff-extras affected --trace imports --base origin/main apps/

# Is the code in this directory affected, wherever in the workspace the change is?
ruff-extras affected --trace imports --base origin/main packages/core/src/core/billing/
```

Imports that cannot be seen statically, such as `importlib.import_module`, entry points or data
files read at runtime, are not followed.

## Affected tests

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

### How tests are selected

Changes are mapped to symbols and followed through imports and references exactly as when
[tracing imports](#tracing-imports), over the uv workspace containing the current directory (or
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
Likewise, changing a [method](#methods) of a class selects the tests that reach a call of a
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

### API requests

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

- files that are not Python, such as test data, `uv.lock` and pytest configuration
- names in strings, such as `mock.patch("package.module.name")`, and dynamic imports. Methods
  named by strings are followed, see [Methods](#methods).
- methods called by code outside of the workspace on a value it is passed, when the class of
  the value does not derive from a class of that code: a library calling `write` on any
  object given to it as a file
- fixtures from installed plugins
- requests sent by clients that are not created in the workspace, such as one provided by a
  fixture of an installed plugin, unless the parameter holding it is annotated as a client
- requests sent over the network to an application under test that runs as a server of its own

## Known Limitations

Use `--show-analysis-gaps` to print a summary of code the analyzer could not fully model, or
`--show-analysis-gaps=full` to include source diagnostics. Analysis gaps are informational and do
not change the command's exit status.

This tool currently doesn't support:
- Higher-order calls through `*args`, `**kwargs`, or dynamically stored and returned callables
- Class-based decorators and decorators that return dynamically constructed callables
- Dynamically determined `__(a)exit__` suppression
- Docstring formats other than Google style
- Dynamic exception types
- FastAPI application-, router-, and `include_router`-level dependencies

## Future Work

- Preserve exception effects through deferred callables such as `functools.partial` and `functools.partialmethod`

## Contributing

Before contributing, install the git hooks:

```bash
cargo install hk
hk install
```

This ensures all commits pass linting and tests.

GitHub Actions runs tests on Linux and macOS for pull requests and pushes to `main`.
The Linux job also checks formatting and runs Clippy with warnings treated as errors.
Windows CI and release binaries are currently disabled because several integration tests fail
on that platform.
CI and release builds use `nightly-2026-04-11`, since the project requires nightly Rust.
Keep the toolchain versions in both workflows in sync when updating them.

## Releasing

1. Update the package version in `Cargo.toml` and regenerate `Cargo.lock` with `cargo check`.
2. Commit and push the version change and wait for CI to pass.
3. Create and push a tag matching the package version, for example:

   ```bash
   git tag v0.1.0
   git push origin v0.1.0
   ```

The release workflow verifies the tag, reruns CI, and builds and smoke-tests binaries for all
platforms listed above. Once every job succeeds, it publishes a GitHub release with generated
release notes, `.tar.gz` archives for Linux/macOS, and `SHA256SUMS`.
Each archive contains the executable, README, and license. Versions such as `0.2.0-rc.1` are
published as prereleases. The workflow uses the built-in `GITHUB_TOKEN`; no extra secret is needed.

## LLM disclosure

Large language models (LLMs) are used in the development of commits after the commit titled
`LLMs are used after this commit`. This may include assistance with design, implementation, tests,
documentation, and review. Maintainers review and remain responsible for all changes.
