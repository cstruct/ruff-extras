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

### Tracing imports

By default any change to a package affects everything depending on it. With `--trace imports`,
packages are instead affected only when their code reaches a changed symbol:

```bash
ruff-extras affected --trace imports --base origin/main
```

Each changed line is mapped to the top-level statement containing it, which marks the names that
statement binds (`def`, `class`, assignments, imports) as changed, e.g. `core.math:multiply`.
Changes to other module-level code mark the module body as changed, which affects everything
importing that module. Starting from every module of a package, the trace follows:

- `from module import name` to that symbol, including re-exports through `__init__.py`
- `import module` and `from module import *` to everything in the module
- references from a top-level definition to other top-level names in the same module
- the module bodies of parent packages, which run on import

Modules are found under each member's `src/` directory, or the member directory itself, and
imports are resolved within the workspace only. A file is treated as entirely changed when the
diff has no line information for it (lists of paths, deleted or renamed-away files), and a
change to a member's `pyproject.toml` changes all of its modules. The JSON output lists the
changed symbols under `changed_symbols`.

Imports that cannot be seen statically, such as `importlib.import_module`, entry points or data
files read at runtime, are not followed.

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
