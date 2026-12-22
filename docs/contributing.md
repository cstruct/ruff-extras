# Contributing

The tools the project needs are managed with [mise](https://mise.jdx.dev): the Rust toolchain
and [prek](https://prek.j178.dev), which runs the git hooks in `prek.toml`. Install them and
the hooks with:

```bash
mise install
prek install
```

The hooks format the code, run Clippy and run the tests before each commit and push that
changes Rust code, the manifest, the lock or the toolchain. A commit is stopped when
formatting changed files, to stage them again. The same checks are tasks of mise:

| Task | What it does |
| --- | --- |
| `mise run check` | Runs what CI runs: formatting, Clippy and the tests |
| `mise run lint` | Checks formatting and runs Clippy, with warnings as errors |
| `mise run test` | Runs the tests |
| `mise run fmt` | Formats the code |
| `mise run install` | Installs `ruff-extras` from the checkout |
| `mise run release:bump <version>` | Sets the version and commits it, see [Releasing](#releasing) |
| `mise run release:tag` | Tags the merged release commit, which starts the release |

GitHub Actions runs tests on Linux and macOS for pull requests and pushes to `main`.
The Linux job also checks formatting and runs Clippy with warnings treated as errors.
Windows CI and release binaries are currently disabled because several integration tests fail
on that platform.
The project requires nightly Rust. `rust-toolchain.toml` pins `nightly-2026-12-22`, which
`cargo` then uses for everything run inside the repository, the git hooks included. mise
reads the toolchain from that file too, and the CI and release workflows install their tools
with mise, so that file is the one place to change it. CI runs the `lint` and `test` tasks.

## Releasing

A release is the commit on `main` that sets the version in `Cargo.toml`, tagged `v<version>`.
With a clean working tree, run `mise run release:bump <version>`, with a version such as
`0.2.0` or `0.2.0-rc.1`. It refuses to run with uncommitted changes or for the version the
package already has, then:

1. Sets `version` in `Cargo.toml` and refreshes `Cargo.lock`.
2. Commits that as "Release <version>". On `main` it first pulls `main` and commits on a new
   `release/v<version>` branch, then pushes the branch, opens a pull request for it with
   `gh` and switches back to `main`. On any other branch it commits there and pushes nothing,
   so the bump is released with the rest of that branch's pull request.

Once the pull request with the bump is merged, run `mise run release:tag` on `main` with a
clean working tree. It pulls `main`, reads the version from `Cargo.toml`, refuses if that
version is already tagged (as it is until the pull request is merged), then tags the commit
`v<version>` with an annotated tag and pushes the tag.

The release workflow verifies the tag, reruns CI, and builds and smoke-tests binaries for all
platforms listed in the [README](../README.md#installation). Once every job succeeds, it publishes a GitHub release with generated
release notes, `.tar.gz` archives for Linux/macOS, and `SHA256SUMS`.
Each archive contains the executable, README, and license. Versions such as `0.2.0-rc.1` are
published as prereleases. The workflow uses the built-in `GITHUB_TOKEN`; no extra secret is needed.
