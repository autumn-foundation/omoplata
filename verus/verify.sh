#!/usr/bin/env bash
# Machine-check the omoplata Verus models: the algebra kernel invariants and
# the git round-trip state machines.
#
# This runs the Verus binary over the verified model in this directory and
# exits non-zero if any theorem fails to verify. It is intentionally NOT part
# of `cargo build/test` — the model lives outside the cargo workspace and is
# checked only by this script (locally or by the `verus-verification` CI job).
#
# Configuration (env, with sensible defaults):
#   VERUS_BIN       path to the `verus` binary
#   VERUS_Z3_PATH   path to the Z3 4.12.5 binary Verus should use
#
# See verus/README.md for how to build Verus in this environment.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

VERUS_BIN="${VERUS_BIN:-verus}"
# If VERUS_Z3_PATH is unset, Verus falls back to the z3 next to its binary.
export VERUS_Z3_PATH="${VERUS_Z3_PATH:-}"

if ! command -v "$VERUS_BIN" >/dev/null 2>&1 && [ ! -x "$VERUS_BIN" ]; then
  echo "error: verus binary not found (set VERUS_BIN); see verus/README.md" >&2
  exit 127
fi

models=(
  "$here/omoplata_algebra_model.rs"     # I1b round-trip; I10 disjoint commutation
  "$here/omoplata_commute_model.rs"     # I5 general (length-changing) commutation; I8 commute outcomes
  "$here/omoplata_resolve_model.rs"     # R1-R4 resolution splice
  "$here/omoplata_git_bridge_model.rs"  # B1 batched publication; G1-G5 git bridge; T1-T3, M1-M2 git merge
  "$here/omoplata_certificate_model.rs" # C1-C5 merge-certificate admission
  "$here/omoplata_approval_model.rs"    # A1-A6 queue approval gate (ADR-0015)
  "$here/omoplata_attestation_model.rs" # A7-A13 attested approval gate and keyring (ADR-0018)
  "$here/omoplata_batch_model.rs"       # L1-L6 line-disjoint batch landing (ADR-0016)
  "$here/omoplata_push_model.rs"        # P1-P5 git push ref updates and pack connectivity
  "$here/omoplata_landing_queue_model.rs" # Q1-Q6 persistent landing queue (ADR-0020); D1-D6 batched runner (ADR-0025)
  "$here/omoplata_landed_ref_model.rs"  # N1-N7 landed-ref namespace (ADR-0022)
  "$here/omoplata_reland_model.rs"      # E1-E5 re-landing an edited change (ADR-0023)
  "$here/omoplata_push_queue_model.rs"  # W1-W6 queued pushes on the landing authority (ADR-0026)
  "$here/omoplata_pack_model.rs"        # K1-K6 packed object store (ADR-0024)
  "$here/omoplata_pack_codec_model.rs"  # K7-K10 compressed pack entries (ADR-0027)
)
echo "== verus $("$VERUS_BIN" --version 2>/dev/null | tr '\n' ' ')"
echo "== z3   ${VERUS_Z3_PATH:-<bundled>}"

for model in "${models[@]}"; do
  echo "== checking $model"
  # --verify-root: each model is a standalone file, not a crate.
  "$VERUS_BIN" "$model"
done
echo "verus: all theorems verified (I1b, I10; I5, I8; R1-R4; B1; G1-G5; T1-T3; M1-M2; C1-C5; A1-A13; L1-L6; P1-P5; Q1-Q6; D1-D6; N1-N7; E1-E5; K1-K10; W1-W6)"
