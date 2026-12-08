#!/usr/bin/env bash
# End-to-end wall-clock benchmark of the `omo` binary on a fixed workload.
#
# Used to compare build profiles (see docs/adr/0021-release-build-profile.md):
# each scenario runs RUNS times and the median wall time in milliseconds is
# printed as `<scenario> <median_ms>`. Inputs are derived from this checkout
# (its own Rust sources and git history), so no network is needed.
#
# Usage: bench/workload.sh [path/to/omo] [runs]
#   defaults: target/release/omo, 15 runs
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OMO="${1:-$ROOT/target/release/omo}"
RUNS="${2:-15}"
[ -x "$OMO" ] || { echo "omo binary not found at $OMO" >&2; exit 1; }
OMO="$(cd "$(dirname "$OMO")" && pwd)/$(basename "$OMO")"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# ------------------------------------------------------------------ corpus
# Rust sources of the workspace, flattened (dup/defs/land inputs).
mkdir -p "$WORK/src"
find "$ROOT/crates" -name '*.rs' -path '*/src/*' | sort | while read -r f; do
  rel="${f#"$ROOT"/crates/}"
  cp "$f" "$WORK/src/${rel//\//__}"
done
BIG="$ROOT/crates/omoplata-cli/src/lib.rs"
QUEUE="$ROOT/crates/omoplata-work/src/queue.rs"

# Three-way merge inputs: left adds a definition at the top, right one at the
# bottom, so the structural driver has real work and the merge is clean.
cp "$QUEUE" "$WORK/base.rs"
{ printf 'fn bench_left_added() -> u32 {\n    1\n}\n\n'; cat "$QUEUE"; } > "$WORK/left.rs"
{ cat "$QUEUE"; printf '\nfn bench_right_added() -> u32 {\n    2\n}\n'; } > "$WORK/right.rs"
# Line-merge inputs: the same edits on a non-Rust extension.
cp "$WORK/base.rs" "$WORK/base.txt"
cp "$WORK/left.rs" "$WORK/left.txt"
cp "$WORK/right.rs" "$WORK/right.txt"

# 32 MiB blob for the hashing path.
head -c $((32 * 1024 * 1024)) /dev/urandom > "$WORK/blob.bin"

now_ns() { date +%s%N; }

# median <values...>
median() {
  printf '%s\n' "$@" | sort -n | awk '{a[NR]=$1} END {print (NR%2) ? a[(NR+1)/2] : int((a[NR/2]+a[NR/2+1])/2)}'
}

# bench <name> <setup-fn|-> <command...>: setup runs untimed before each run.
bench() {
  local name="$1" setup="$2"
  shift 2
  local times=() i t0 t1
  for ((i = 0; i < RUNS; i++)); do
    [ "$setup" = "-" ] || "$setup"
    t0=$(now_ns)
    if ! "$@" >/dev/null 2>"$WORK/err"; then
      echo "$name: command failed (run $((i + 1))): $*" >&2
      cat "$WORK/err" >&2
      exit 1
    fi
    t1=$(now_ns)
    times+=($(((t1 - t0) / 1000000)))
  done
  printf '%-22s %6s ms\n' "$name" "$(median "${times[@]}")"
}

fresh_repo() { rm -rf "$WORK/r" && "$OMO" init "$WORK/r" >/dev/null; }
fresh_ws() {
  fresh_repo
  rm -rf "$WORK/w" && mkdir -p "$WORK/w" && cp "$WORK"/src/*.rs "$WORK/w/"
}
land_flow() {
  "$OMO" workspace add w "$WORK/w" --repo "$WORK/r" &&
    "$OMO" submit s --title bench ws/w --repo "$WORK/r" &&
    "$OMO" land s --repo "$WORK/r"
}

echo "omo: $OMO  runs: $RUNS  ($(ls "$WORK"/src | wc -l) Rust files)"
bench git-import fresh_repo "$OMO" git import "$ROOT" --repo "$WORK/r"
bench hash-32MiB fresh_repo "$OMO" hash "$WORK/blob.bin" --repo "$WORK/r"
bench defs-4k-lines - "$OMO" defs "$BIG"
bench track-4k-lines - "$OMO" track "$WORK/base.rs" "$WORK/left.rs"
bench merge-file-rust - "$OMO" merge-file "$WORK/base.rs" "$WORK/left.rs" "$WORK/right.rs"
bench merge-file-line - "$OMO" merge-file "$WORK/base.txt" "$WORK/left.txt" "$WORK/right.txt"
bench dup-all-sources - "$OMO" dup "$WORK"/src/*.rs
bench workspace-submit-land fresh_ws land_flow
