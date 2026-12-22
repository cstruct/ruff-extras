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

GitHub Actions runs tests on Linux and macOS for pull requests and pushes to `main`.
The Linux job also checks formatting and runs Clippy with warnings treated as errors.
Windows CI and release binaries are currently disabled because several integration tests fail
on that platform.
The project requires nightly Rust. `rust-toolchain.toml` pins `nightly-2026-12-22`, which
`cargo` then uses for everything run inside the repository, the git hooks included. mise
reads the toolchain from that file too, and the CI and release workflows install their tools
with mise, so that file is the one place to change it. CI runs the `lint` and `test` tasks.

## Releasing

1. Update the package version in `Cargo.toml` and regenerate `Cargo.lock` with `cargo check`.
2. Commit and push the version change and wait for CI to pass.
3. Create and push a tag matching the package version, for example:

   ```bash
   git tag v0.1.0
   git push origin v0.1.0
   ```

The release workflow verifies the tag, reruns CI, and builds and smoke-tests binaries for all
platforms listed in the [README](../README.md#installation). Once every job succeeds, it publishes a GitHub release with generated
release notes, `.tar.gz` archives for Linux/macOS, and `SHA256SUMS`.
Each archive contains the executable, README, and license. Versions such as `0.2.0-rc.1` are
published as prereleases. The workflow uses the built-in `GITHUB_TOKEN`; no extra secret is needed.
