# ADR-0019: Release build profile and measured hot paths

**Status:** accepted.

## Context

The workspace had no `[profile.release]`: release builds used Cargo's
defaults (thin-local LTO, 16 codegen units, unwinding panics). Nothing
measured `omo`'s speed, so there was no way to tell whether a compiler setting
helped. Before tuning, we needed numbers, and we needed to know where the time
actually goes.

## Measurement

Two harnesses, both run on this repository's own sources and history so they
need no network:

* `bench/workload.sh [omo] [runs]` times whole commands (median wall time):
  `git import` of this repository, `hash` of a 32 MiB blob, `defs` and `track`
  on a 4,400-line file, `merge-file` (Rust and line drivers) on a 2,000-line
  file with an edit on each side, `dup` over every source file, and a
  `workspace add` → `submit` → `land` of all sources.
* Criterion benches: `cargo bench -p omoplata-sem --bench sem` (single-pair
  cosine, `find_duplicates` over the repository, `embed_definitions` on the
  largest file) and `cargo bench -p omoplata-drivers --bench merge` (Rust
  structural, line and kernel-admitted merges).

Numbers below are from a 4-vCPU cloud container (Linux x86-64, rustc 1.97),
user+sys CPU, median of 21 interleaved runs. Single runs on this box vary by
±10%, so differences under that are noise.

### Profile variants

| profile | binary | full build | `dup` | `merge-file` | `defs` | `hash` |
|---|---|---|---|---|---|---|
| Cargo default | 8.84 MB | 51 s | 490 ms | 75 ms | 36 ms | 94 ms |
| `lto = "thin"` | 8.79 MB | 45 s | 488 ms | 76 ms | 36 ms | 88 ms |
| `codegen-units = 1` | 7.67 MB | 51 s | 506 ms | 74 ms | 37 ms | 89 ms |
| `lto = "fat"`, `codegen-units = 1` | **7.14 MB** | 60–80 s | 469 ms | 81 ms | 35 ms | 88 ms |
| … + `panic = "abort"` | 6.27 MB | 68 s | 459 ms | 73 ms | 34 ms | 90 ms |
| … + `strip = "symbols"` | 5.65 MB | 78 s | 468 ms | 80 ms | 33 ms | 92 ms |

Compiler settings change CPU time by 0–6%, inside the noise for everything
but `dup`. The binary shrinks 19% with fat LTO and one codegen unit.

### Where the time goes

* **Repository commands are filesystem-bound.** Under `strace -c`,
  `git import` spends 68% of its syscall time in `openat` and most of the rest
  in `mkdir`/`statx`/`rename`: one file per object. `land` behaves the same
  way. No compiler flag moves these; fewer, larger writes would (a packed
  object store is the lever, out of scope here).
* **`omo dup` was CPU-bound in one loop.** Callgrind put 61% of its
  instructions in `vector::cosine`. The loop summed into single `f32`
  accumulators. Float addition is not associative, so LLVM may not reorder the
  sum and emitted one scalar add per element. It also recomputed both norms
  for every one of the n²/2 pairs.
* The rest of `dup`, and all of `defs`/`track`/`merge-file`, is tree-sitter
  parsing (C, built by `cc` at `-O3`, which Rust LTO does not reach) plus
  per-feature `String` allocation in the hashing embedder.

## Decision

1. **`[profile.release]`: `lto = "fat"`, `codegen-units = 1`.** It gives the
   19% size reduction and lets LLVM inline across crates, at the cost of
   10–30 s more per full release build. CI tests in the dev profile and is
   not affected. The edge release builds with this profile.
2. **Keep `panic = "unwind"`.** `abort` would save another 0.9 MB, but
   `omo serve` handles each request on its own thread. With unwinding, a panic
   in one handler fails that request. With `abort`, it takes down the landing
   server.
3. **Keep symbols (no `strip = "symbols"`).** Panic backtraces in bug reports
   stay readable. Cargo already strips debuginfo in release.
4. **No `target-cpu`.** Release binaries must run on any x86-64 machine.
   `sha2` already picks SHA-NI at runtime, so the hashing path gains nothing.
5. **Vectorizable cosine.** `dot`/`dot_and_norms` sum into eight independent
   lanes (`as_chunks::<8>`) and combine them in a fixed pairwise order, so the
   result is deterministic and LLVM emits packed `mulps`/`addps`.
   `find_duplicates` computes each norm once and then does one dot product
   per pair (`cosine_with_norms`).

## Results

| | before | after | change |
|---|---|---|---|
| `find_duplicates` over the repo (criterion) | 292 ms | 92 ms | **−68%** |
| `omo dup` over all sources (CPU) | 528 ms | 304 ms | **−42%** |
| `omo dup` (wall, `bench/workload.sh`) | 526 ms | 326 ms | −38% |
| release binary | 8.84 MB | 7.14 MB | −19% |
| other commands | | | within noise |

## Consequences

* Scores from the lane-ordered sum can differ from the old serial sum in the
  last bit. Property tests check agreement with an f64 reference within 1e-4,
  and `omo dup` reports the same pairs at the default threshold. A pair that
  sits within one rounding step of `--threshold`, or of a two-decimal
  boundary in the printed score, can flip. At `--threshold 0.6` over this
  repository, one of about 75,000 printed pairs changes (0.66 becomes 0.67).
* A full `cargo build --release` takes 10–30 s longer.
* Not adopted, worth revisiting: PGO (Rust only; tree-sitter's C would need a
  separate profile, and the release pipeline would need a training run);
  a different global allocator (the embedder's per-feature `String`s are the
  main allocation load, and removing them is the better fix); and a packed
  object store for the I/O-bound commands.
