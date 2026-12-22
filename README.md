# ruff-extras

Static analysis for Python projects that goes beyond linting single files. Built upon the
excellent foundation provided by [Ruff and Ty](https://github.com/astral-sh/ruff).

| Command | What it does |
| --- | --- |
| [`ruff-extras check`](docs/check.md) | Enforces exception documentation: every raised exception is in a Google-style docstring, and every documented exception is raised |
| [`ruff-extras affected`](docs/affected.md) | Lists the packages of a uv workspace affected by a change |
| [`ruff-extras affected-tests`](docs/affected-tests.md) | Lists the pytest tests affected by a change |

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
rustup toolchain install nightly-2026-12-22 --profile minimal
cargo +nightly-2026-12-22 install --locked --git https://github.com/DigitalDiabetesAnalytics/ruff-extras.git
```

## Usage

Check that raised exceptions are documented, from the root of a project
([more](docs/check.md)):

```console
> ruff-extras check --output-format concise --target-exceptions module.path.MyBaseException
src/foo.py:55:25: error[raise] Raises undocumented error MySpecificException
Found 1 diagnostic
```

![](./demo.gif)

List the workspace packages a change affects, by their dependencies or, with
`--trace imports`, by the code they reach ([more](docs/affected.md)):

```bash
ruff-extras affected --base origin/main
ruff-extras affected --trace imports --base origin/main apps/
```

List the pytest tests a change affects, and run them ([more](docs/affected-tests.md)):

```bash
tests=$(ruff-extras affected-tests --base origin/main)
[ -z "$tests" ] || pytest $tests
```

## Contributing

See [Contributing](docs/contributing.md) for the tools, the git hooks, CI and how to release.

## LLM disclosure

Large language models (LLMs) are used in the development of commits after the commit titled
`LLMs are used after this commit`. This may include assistance with design, implementation, tests,
documentation, and review. Maintainers review and remain responsible for all changes.
