# xtask

`cargo xtask <task>` runs every CI step of this repository locally. The
GitHub Actions workflows are thin wrappers around these tasks, so a red job
reproduces with the command in the table below. The scripting is written with
[smop](https://docs.rs/smop) (shell, files, archives, hashing), not bash, so it
runs the same on Linux, macOS and Windows runners. See ADR-0028.

| Task | What it does | CI job |
|---|---|---|
| `cargo xtask ci [--no-all-features]` | `fmt`, then `clippy`, then `test` | `ci.yml` / `build` |
| `cargo xtask fmt [--fix]` | `cargo fmt --all -- --check` (or rewrite) | part of `ci` |
| `cargo xtask clippy [--no-all-features]` | `cargo clippy --all-targets --all-features -- -D warnings` | part of `ci` |
| `cargo xtask test` | `cargo test --all` | part of `ci` |
| `cargo xtask coverage [--fail-under N] [--lcov PATH]` | line coverage via cargo-llvm-cov (xtask itself excluded) | `ci.yml` / `coverage` |
| `cargo xtask validate` | P9: a passing `--validate` accepts, a failing one demotes | `ci.yml` / `dynamic-validation` |
| `cargo xtask dogfood [--omo PATH] [--git DIR]` | import, edit, land, backport, bridge, push and publish this repository's `HEAD` with `omo`, comparing each result with git | `ci.yml` / `dogfood` |
| `cargo xtask mergiraf [--install]` | Mergiraf certificate tests against pinned Mergiraf 0.18.0 | `ci.yml` / `mergiraf` |
| `cargo xtask verus all\|setup\|verify` | build Verus and check every `verus/omoplata_*_model.rs` | `ci.yml` / `verus-verification` |
| `cargo xtask dist --target T [--install-deps]` | release build, smoke test, `dist/omo-T.{tar.gz,zip}` | `edge.yml` / `build` |
| `cargo xtask edge checksums` | `dist/SHA256SUMS` over the archives | `edge.yml` / `publish` |
| `cargo xtask edge publish [--sha S]` | move the `edge` tag, update the prerelease with `gh` | `edge.yml` / `publish` |

Notes:

- Locally, `--no-all-features` skips the `fastembed` feature, whose build
  downloads ONNX Runtime and fails behind restrictive proxies. CI lints with
  all features.
- `dogfood` works on the committed `HEAD`, in a temporary directory, and never
  changes the checkout. It fails if `omo` lands ignored files, loses an
  executable bit, symlink or deletion, or reports a conflict where there is
  none, such as in our own tests and docs that quote conflict markers. It needs
  Linux or macOS. `--omo` tests a binary you already have.
- `coverage` needs `cargo install cargo-llvm-cov` and the `llvm-tools-preview`
  rustup component.
- `edge publish` pushes a tag and edits a GitHub release; it is meant for CI
  on `main` only.
- Every task runs from the workspace root, wherever it is started.

## Adding a CI step

Add a task here (a module under `src/`, a variant in `src/main.rs`, unit tests
for its logic), then call it from the workflow with one `run:` line. Keep
logic out of the YAML.
