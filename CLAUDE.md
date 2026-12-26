# CLAUDE.md

omoplata is a version control system (not git) with a Rust workspace under
`crates/`, Verus models under `verus/`, and design records under `docs/adr/`.

## Commands

All CI steps run through `cargo xtask` (see `xtask/README.md`, ADR-0028).
Run the same task locally that CI runs:

- `cargo xtask ci` — fmt check, clippy (`--all-features`, `-D warnings`), tests.
  Add `--no-all-features` where the `fastembed` ONNX download is blocked.
- `cargo xtask fmt --fix` — format before committing.
- `cargo xtask coverage` — line coverage (needs cargo-llvm-cov).
- `cargo xtask validate` — P9 dynamic validation of `omo merge-file --validate`.
- `cargo xtask dogfood` — import, edit, land, bridge and publish this repo with
  `omo`. In an omo workspace, add `--git <clone>`.
- `cargo xtask fuzz` — a minute of random work, compared with a model. Run it
  after changing landing, stacks, undo, gc or the store (`--minutes`, `--replay`).
- `cargo xtask round-trip` — real repositories to `omo` and back (needs network).
- `cargo xtask mergiraf --install` — Mergiraf certificate tests (pinned 0.18.0).
- `cargo xtask verus all` — build Verus (~10 min first time) and check models.
- `cargo xtask dist --target <triple>` — release build, smoke test, archive.

## Daily workflow

Develop omoplata in omoplata: edit in an `omo` workspace started from `trunk`,
which mirrors `origin/main`, and publish it with `omo git publish . -b <branch>`,
then `git push`. Do not commit in the git clone or run `omo land` on this
repository. The commands, and what to do about conflicts and review commits, are
in `docs/daily-use.md`. If `omo` fails, file an issue and fall back to git.

## Conventions

- Keep CI logic in `xtask/` (scripted with `smop`), not in workflow YAML.
  A new CI step is a new xtask task with unit tests plus one `run:` line.
- New Verus models go in `verus/omoplata_<name>_model.rs`; xtask discovers them.
- Significant decisions get an ADR in `docs/adr/` and a row in its README.
  Check open PRs before picking an ADR number or Verus invariant letters.
- No `unwrap()` in production code; `thiserror` in libraries, `anyhow` in
  binaries; `cargo fmt` and clippy clean before every commit.
