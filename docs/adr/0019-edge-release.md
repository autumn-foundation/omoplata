# ADR-0019: Edge release — a rolling prebuilt `omo` for every trunk commit

**Status:** accepted.

## Context

The only way to get `omo` has been `cargo build --release` or
`cargo install --path crates/omoplata-cli`. That needs a Rust toolchain and a
clone, and it hides platform breakage: CI builds and tests on Linux only, so a
change that fails to compile on macOS or Windows goes unnoticed until someone
tries. There are no tagged versions yet, so a versioned release process would
be premature.

## Decision

`.github/workflows/edge.yml` publishes one **rolling prerelease tagged
`edge`** from `main`:

1. **Build matrix, all native runners.** `x86_64-unknown-linux-musl`
   (`ubuntu-latest`), `aarch64-unknown-linux-musl` (`ubuntu-24.04-arm`),
   `x86_64-apple-darwin` (`macos-15-intel`), `aarch64-apple-darwin`
   (`macos-latest`), `x86_64-pc-windows-msvc` (`windows-latest`). Linux builds
   link musl statically (rustls/ring need only `musl-gcc`), so one binary runs
   on any distro. Each job builds with `cargo build --release --locked`, using
   whatever `[profile.release]` the workspace defines.
2. **Smoke test before packaging.** Because every runner is native, each job
   runs `omo --version` and a clean `omo merge-file` three-way merge with the
   binary it is about to ship.
3. **Stable asset names.** `omo-<target>.tar.gz` (`.zip` on Windows), each
   holding `omo`, `README.md` and `LICENSE`, plus `SHA256SUMS`. Names carry no
   version or SHA, so
   `releases/download/edge/omo-<target>.tar.gz` always serves the newest build.
4. **Publish = move the tag, replace the assets.** The `publish` job (the only
   job with `contents: write`) force-moves the `edge` tag to the built commit,
   creates the prerelease if missing or edits its title/notes, and uploads with
   `--clobber`. The release is never deleted, so the download URLs never 404
   between builds.
5. **Triggers.** Push to `main` and `workflow_dispatch` publish. A pull request
   that changes `edge.yml` runs the full matrix and smoke test but never
   publishes.
6. **Concurrency.** Build jobs cancel a superseded build of the same target
   on the same ref. The `publish` job is in its own `edge-publish` group with
   `cancel-in-progress: false`, so a publish already moving the tag and
   replacing assets always finishes; a newer run waits for it.

## Consequences

- Every trunk commit is checked to build and run on five platforms, not one.
- `edge` is mutable by design: it is a moving tag and a prerelease, never
  marked "latest". Anyone needing a fixed binary should pin `SHA256SUMS` or
  wait for versioned releases.
- Binaries are unsigned (no macOS notarization, no Authenticode). macOS users
  may need `xattr -d com.apple.quarantine omo`.
- The `fastembed` feature is not built in; edge binaries use the deterministic
  offline embeddings (ADR-0006).
- Versioned releases (`v0.x` tags, changelog, crates.io) are future work and
  can reuse the same matrix.
