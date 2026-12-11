# ADR-0028: Run every CI step through `cargo xtask`

- Status: Accepted
- Date: 2026-12-11

## Context

CI logic lived as bash inside `.github/workflows/*.yml` and `verus/verify.sh`:
the P9 dynamic-validation checks, the Verus build (clone, toolchain, PyPI Z3,
`source tools/activate`, vargo), the edge release packaging (tar, 7z, per-OS
branches) and the release-notes heredoc. None of it could be run locally
without copying shell out of YAML, it needed bash on Windows runners, and none
of it had tests.

## Decision

A workspace crate `xtask` (alias `cargo xtask` in `.cargo/config.toml`) owns
every CI step. Workflows keep only runner setup (checkout, toolchain, caches,
artifact upload/download) and call one `cargo xtask <task>` per step.

The scripting uses the `smop` crate with only the features it needs (`sh`,
`fs`, `glob`, `path`, `archive`, `hash`, `re`, `time`, `cli`,
`script`). Archives and SHA-256 sums are produced in Rust, so the Windows build
needs neither 7z nor bash.

Changes in behaviour:

- Verus models are discovered (`verus/omoplata_*_model.rs`) rather than listed,
  so a new model cannot silently miss CI. `verus/verify.sh` is removed in favour
  of `cargo xtask verus verify`.
- The Verus checkout defaults to `~/.cache/omoplata/verus-src`, outside the
  workspace, because cargo refuses to build vargo inside another workspace.
- A `coverage` job measures line coverage (cargo-llvm-cov), fails below 85%
  (the standing quality gate; it measured 91.9% when added) and uploads LCOV.
- `edge.yml` also runs on pull requests that touch `xtask/**`, since the
  release build now lives there.

## Consequences

- Every CI failure reproduces with the same command locally.
- xtask's own logic (argument sets, archive layout, checksums, notes, pin
  parsing, model discovery) is unit tested and linted with pedantic clippy.
- Each job compiles xtask first (a few seconds; smop is feature-trimmed).
- `edge publish` can only be exercised on `main`; its notes and checksum logic
  are tested, the `git`/`gh` calls are not.
