# Machine-checked model of `omoplata-algebra` (Verus)

This directory holds a [Verus](https://github.com/verus-lang/verus)-verified
model of the `omoplata-algebra` value layer. It is the machine-checked twin of
the algorithm shape in `crates/omoplata-algebra/src/{patch.rs,commute.rs}` and
discharges the design doc's highest-value kernel invariants as proofs, not just
property tests.

It is **outside the cargo workspace on purpose**: the root `Cargo.toml` uses an
explicit `members` list that does not include `verus/`, so `cargo build`,
`cargo test --all`, and `cargo clippy` never compile these files. They are
checked only by the Verus binary via `cargo xtask verus` (locally, or the isolated
`verus-verification` CI job).

## What is proven

`omoplata_algebra_model.rs` — verified as **`7 verified, 0 errors`**, with no
`assume` / `admit` / `external_body` anywhere:

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **I1b** diff faithfulness (round-trip) | `i1b_roundtrip`: `apply(base, diff(base,target)) == target` | fully proven |
| **I10** disjoint-support commutation (the enabling lemma the doc says makes I5 "fall out") | `i10_disjoint_commute`: disjoint-support patches commute | proven for the **length-preserving** core (the general case is I5 below) |

`omoplata_commute_model.rs` — verified as **`13 verified, 0 errors`**, with no
`assume` / `admit` / `external_body`. It models the multi-hunk line layer of
`patch.rs`/`commute.rs` hunk for hunk: `apply` with its overlap, range and
context checks; `Patch::delta_before`; `rebase` (including its clamp at 0);
`hunks_conflict`; and `commute`'s two outcomes. Patches may have any number of
hunks and any line-count change.

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **I5** commutation soundness, general length-changing case: if both patches apply to `base` and `commute(p, q)` returns `(p_rebased, q_rebased)`, then `apply(apply(base,p), q_rebased)` and `apply(apply(base,q), p_rebased)` both succeed and are equal, and both equal the merged document (every hunk of p and q applied in position order) | `i5_commutation_sound` (via `lemma_rebased_is_merged`, `lemma_merged_symmetric`) | fully proven |
| **I8** (commute half) `commute` has exactly two outcomes, decided by pairwise separability, and is symmetric | `i8_commute_symmetric` | fully proven |
| non-vacuity: a concrete `+2`/`-1` pair meets every precondition of `i5_commutation_sound` | `i5_nonvacuous` | fully proven |

Mutating the model breaks the proof: dropping the `delta_before` shift from
`rebase`, or letting two insertions at the same base point count as
separable, each makes `i5_commutation_sound` fail to verify.

`omoplata_git_bridge_model.rs` — verified as **`29 verified, 0 errors`**, also
with no `assume` / `admit` / `external_body`. It models the two state machines
of the git round trip (ADR-0012):

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **B1** batched publication: every object visible at its content address is durable, in every reachable state including after a crash | `batch_invariant_{initial,stage,barrier,publish,crash}`, `commit_one` | fully proven |
| **G1** the bridge only fast-forwards its git branch | `fold_extends`, `bridge_runs_compose` | fully proven |
| **G2** after a run, the branch tip is trunk's latest state | `fold_tip` | fully proven |
| **G3** no bridged commit repeats its parent's tree | `fold_no_stutter` | fully proven |
| **G4** bridging incrementally equals bridging once | `fold_concat`, `bridge_runs_compose` | fully proven |
| **G5** a run with nothing new changes nothing | `bridge_idempotent` | fully proven |
| **T1** merging diverged git work (ADR-0014): a path only one side changed takes that side's content; a change either side made reaches the result whenever no driver is needed | `t1_one_sided`, `t1_changes_reach_the_result` | fully proven |
| **T2** the per-path merge decision is symmetric in ours/theirs | `t2_symmetric` | fully proven |
| **T3** a side with nothing new leaves the other tree unchanged on every path | `t3_nothing_new` | fully proven |
| **M1** a bridged merge commit fast-forwards both its parents' branches | `m1_merge_fast_forwards_both` | fully proven |
| **M2** with merge states the bridge still only appends and ends at trunk's latest state; without them it is exactly the G1-G5 bridge | `fold_m_extends`, `fold_m_tip`, `fold_m_without_merges` | fully proven |

As with the algebra model, the shipping `ObjectBatch` and `git bridge` code is
tested against these properties rather than verified itself.

`Doc` is modeled as `Seq<int>` — one opaque integer token per line. The algebra
never inspects a line's bytes (`diff`/`apply`/`commute` compare whole lines with
`==`), so token equality is exactly the equality the real algorithm uses; the
abstraction is faithful because line-internal structure is invisible to the
value layer.

`omoplata_end_of_file_model.rs` — verified as **`8 verified, 0 errors`**, with no `assume` / `admit` /
`external_body`. It models how `lcs_matches` treats the end of a file, which `Doc::from_str` holds as a
last, empty line (issue #86).

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **EF1** the end of a file matches nothing but the other end | `ef1_the_end_is_not_a_blank_line` | fully proven |
| **EF2** what a side adds at the end, or to an empty file, is one gap right before the end, so what two sides add there meets in one region | `ef2_what_is_added_at_the_end_is_one_gap` | fully proven |
| **EF3** with plain equality, an empty base matches the blank line that a file starts with | `ef3_plain_equality_matches_a_blank_line` | fully proven |

The shipping code (`crates/omoplata-algebra/src/patch.rs`) is guarded by `blank_lines_are_not_special`, which
merges random texts with and without their blank lines spelled out.

`omoplata_head_lock_model.rs` — verified as **`7 verified, 0 errors`**, with no `assume` / `admit` /
`external_body`. It models processes that land on one queue at the same moment, and the repository
lock (ADR-0039).

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **HL1** for any processes and any order of their steps, the head is the landings in log order, each merged onto the one before | `hl1_every_run_folds_the_log` | fully proven |
| **HL2** a process that dies while landing changes nothing | `hl2_a_crash_changes_nothing` | fully proven |
| **HL3** with reads outside the lock, two landings can end at a head without the first | `hl3_a_read_before_the_lock_loses_a_landing` | fully proven |

The merge is opaque. The shipping code (`advance_head` in `crates/omoplata-cli/src/lib.rs`) is guarded
by `crates/omoplata-cli/tests/concurrency.rs`, which races real processes, and by `cargo xtask fuzz`.

### Scope, stated honestly

- **I1b is fully machine-checked** on a faithful single-hunk diff (common-prefix
  context preserved, remaining suffix replaced) through an `apply` model that
  carries the same range check and context check as production `apply`. The diff
  need not be *minimal* (minimality is I1a, a separate invariant); it is
  *faithful* (round-trips), which is what I1b asserts.
- **I10 is proven for the length-preserving disjoint case** — the composable
  core in which the doc's non-rebased statement
  `apply(apply(base,p),q) == apply(apply(base,q),p)` literally holds, because no
  hunk shifts the other's coordinates. The **general length-changing I5** (the
  coordinate-rebase diamond in `commute.rs`) is discharged separately in
  `omoplata_commute_model.rs` (`i5_commutation_sound`), for multi-hunk patches.
  The `disjoint_commutes_both_orders` proptest stays as the differential oracle
  tying the shipping code to that model. See ADR-0003.
- The **shipping** `diff`/`apply`/`commute` are *not themselves* Verus-verified.
  They stay trusted-by-testing (proptests `diff_apply_roundtrip`,
  `disjoint_commutes_both_orders`). This module is their machine-checked
  companion and a differential oracle for the same algorithm shape.

`omoplata_resolve_model.rs` — verified as **`13 verified, 0 errors`**, also with
no `assume` / `admit` / `external_body`. It models the splice that `omo resolve
apply` performs on a carried conflict value (issue #33, ADR-0011):

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **R1** locality: only the value's block changes; text after it only shifts | `r1_locality` | fully proven |
| **R2** exactly one value removed; every other value survives | `r2_one_value_removed` | fully proven |
| **R3** either side of a well-formed block is a marker-free resolution | `r3_sides_are_marker_free`, `take_side_removes_one` | fully proven |
| **R4** an empty resolution is admitted only when explicitly allowed | `accept_resolution` (exec) | fully proven |

The shipping `omoplata_drivers::resolve::resolve_value` is its tested twin
(unit tests check R1-R4 on concrete whole-definition and line-granular values).

`omoplata_certificate_model.rs` — verified as **`10 verified, 0 errors`**, with
no `assume` / `admit` / `external_body`. It models the per-unit rule the kernel
applies to a proposer's merge certificate (ADR-0013), with the line kernel's
merge of a both-sides-edited unit left uninterpreted:

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **C1** a one-sided change (edit, add, delete) is never lost | `c1_one_sided_kept` | fully proven |
| **C2** no invention: the result is a side's text, or the kernel's own merge of a unit both sides changed | `c2_no_invention` | fully proven |
| **C3** the rule is symmetric in left and right (given a symmetric line kernel) | `c3_symmetric` | fully proven |
| **C4** over a whole level, if only the left changed anything, the result is exactly the left | `c4_level_keeps_left` | fully proven |
| **C5** over a level where no unit changed on both sides (the aligned Mergiraf cut), the result is every unit's changed version in order; two insertions at one anchor are both kept, in either order | `c5_level_keeps_each_change`, `c5_twin_insertions` | fully proven |

Conservation, order and the exact-result check are string equalities the
shipping `verify_certificate` performs directly; they are guarded by the unit
and property tests in `crates/omoplata-algebra/src/certificate.rs` and the gate
tests in `crates/omoplata-drivers/src/tests.rs`. The aligned cut that derives a
certificate for Mergiraf is an untrusted proposer; its property tests are in
`crates/omoplata-drivers/src/align_tests.rs`.

`omoplata_approval_model.rs` — verified as **`18 verified, 0 errors`**, with no
`assume` / `admit` / `external_body`. It models `Submission::approve` and the
queue approval gate `QueuePolicy::check_approval` (ADR-0015) over opaque
reviewer tokens:

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **A1** approvals are distinct; approving twice is approving once | `a1_approve_distinct`, `a1_approve_idempotent` | fully proven |
| **A2** a pass with threshold N means N distinct, recorded, eligible reviewers (never the excluded author) | `a2_threshold_sound` | fully proven |
| **A3** another approval never refuses what the gate admitted | `a3_monotone` | fully proven |
| **A4** the default policy is exactly "approved by somebody" | `a4_legacy_equivalence` | fully proven |
| **A5** with author exclusion, the author alone never passes | `a5_author_alone_refused` | fully proven |
| **A6** the executable gate computes exactly the spec gate | `check_approval` (exec) | fully proven |

The shipping gate is guarded by unit tests and proptests in
`crates/omoplata-work/src/queue.rs` and CLI tests in
`crates/omoplata-cli/tests/approvals.rs`.

`omoplata_attestation_model.rs` — verified as **`22 verified, 0 errors`**, with
no `assume` / `admit` / `external_body`. It models the attested approval gate
of ADR-0018: `AttestedReviewers::verify` (the reviewers witnessed by an
attestation that is trusted for them and verifies), `ReviewerKeyring::add`, and
`QueuePolicy::check_approval_with`. ed25519 itself is not modelled; each
attestation carries the verdict of verifying it over the current statement.

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **A7** an attested pass with threshold N means N distinct, recorded, eligible reviewers, each witnessed by a trusted, verifying attestation | `a7_attested_sound` (+ `a7_nonvacuous`) | fully proven |
| **A8** the attested gate implies the ADR-0015 gate, for any evidence | `a8_attested_implies_plain` | fully proven |
| **A9** without `require_attested` the evidence is ignored | `a9_unattested_is_plain` | fully proven |
| **A10** an untrusted or non-verifying attestation never changes the attested set or a verdict | `a10_forgery_inert`, `a10_forgery_cannot_change_verdict` | fully proven |
| **A11** no evidence means refusal on an attested queue | `a11_no_evidence_refuses` | fully proven |
| **A12** the keyring keeps one key per reviewer, so distinct attested reviewers used distinct keys | `a12_keyring_add_unique`, `a12_distinct_signers` | fully proven |
| **A13** the executable attested gate computes exactly the spec gate | `check_approval_attested` (exec) | fully proven |

Dropping the trust check from the witness, or the attestation clause from the
executable named-reviewer check, each makes the module fail to verify. The
shipping code is guarded by tests in `crates/omoplata-identity/src/attest.rs`,
`crates/omoplata-work/src/keyring.rs`, `crates/omoplata-work/src/queue.rs`
(including the `attested_gate_is_stricter_than_plain` and
`forged_attestations_change_nothing` proptests) and
`crates/omoplata-cli/tests/attested.rs`.

`omoplata_batch_model.rs` — verified as **`17 verified, 0 errors`**, with no
`assume` / `admit` / `external_body`. It models the Tier-0 batch collision
check of `land_batch_in_queue` after ADR-0016 sharpened it from "changed the
same definition" to "changed the same definition on lines that are not
separated by an unchanged base line":

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **L1** the collision test (and the hunk test under it) is symmetric | `l1_hunks_conflict_symmetric`, `l1_pair_collides_symmetric` | fully proven |
| **L2** every batch the old definition-only rule admitted is still admitted | `l2_sharpening_monotone` | fully proven |
| **L3** in an admitted batch, two submissions sharing a definition have separated line edits there, and separated edits commute (the I10 premise) | `l3_admitted_pairs_commute` | fully proven |
| **L4** any reordering of an admitted batch is admitted | `l4_permutation_admitted` | fully proven |
| **L5** with no line edits recorded, the rule is exactly the old definition rule | `l5_no_lines_is_definition_rule` | fully proven |
| **L6** the executable separation test computes exactly the spec | `lines_separated_exec` (exec) | fully proven |

The shipping check is guarded by unit tests and a proptest (admitted pairs
commute and `merge3` merges them cleanly) in `crates/omoplata-work/src/queue.rs`,
and by CLI tests in `crates/omoplata-cli/tests/cli.rs`.

`omoplata_push_model.rs` — verified as **`15 verified, 0 errors`**, with no
`assume` / `admit` / `external_body`. It models `omo git push` over
`receive-pack` (ADR-0005): the per-ref update rule (`decide_update`) and the
object walk that chooses the pack (`objects_to_send`). Objects are ints and
`edges(o)` is what `o` points to; content addressing makes that one function on
both sides of the wire.

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **P1** no lost work: an unforced move of an existing ref is sent only as a fast-forward of a branch; a tag needs force | `p1_no_lost_work`, `p1_tags_need_force` | fully proven |
| **P2** a sent update always changes the ref; "up to date" sends nothing; deleting a missing ref is refused | `p2_send_changes_the_ref`, `p2_delete_and_create` | fully proven |
| **P3** any run of unforced pushes only moves the branch forward | `p3_unforced_runs_fast_forward` | fully proven |
| **P4** the walk from the remote's refs stays inside the remote's store, and nothing it reached is resent | `p4_haves_walk_initial`, `p4_haves_walk_step`, `p4_tips_walk_skips_haves` | fully proven |
| **P5** connectivity: a closed remote store plus the pack is closed and holds every new tip | `p5_tips_walk_initial`, `p5_tips_walk_step`, `p5_pushed_store_is_connected` | fully proven |

P4/P5 are loop invariants of the walk, proven step by step, so they hold
whatever order the stack is drained in. The shipping code is tested against
them in `crates/omoplata-git/tests/push.rs`, which runs `git fsck --full
--strict` on every remote it pushes to.

`omoplata_landing_queue_model.rs` — verified as **`24 verified, 0 errors`**,
with no `assume` / `admit` / `external_body`. It models the persistent landing
queue (`LandingQueue`, ADR-0020): a monotonic seq counter, the pending entries,
and the seqs that have left the queue (completed by the runner or withdrawn).
Submissions and queue names are opaque ints.

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **Q1** enqueue, complete and dequeue keep pending seqs strictly increasing and below the counter | `q1_enqueue_preserves_wf`, `q1_complete_preserves_wf`, `q1_dequeue_preserves_wf` | fully proven |
| **Q2** a submission waits in a given queue at most once; enqueue of a non-member keeps it so | part of `wf`; `q2_enqueue_refuses_member` | fully proven |
| **Q3** the runner's head is the oldest entry its filter selects (FIFO) | `q3_head_is_oldest` | fully proven |
| **Q4** a retired seq is never pending again after any later operation | `q4_retired_never_pending` | fully proven |
| **Q5** a matching entry implies a head, and completing it shrinks the queue (a drain terminates) | `q5_head_exists`, `q5_complete_shrinks` | fully proven |
| **Q6** the executable head computes exactly the spec head | `head_exec` (exec) | fully proven |
| **D1** a batch is empty exactly when nothing matches, and starts at the head (ADR-0025) | `batch_exec` (exec), `d1_batch_starts_at_head` | fully proven |
| **D2** a batch is a prefix of the filtered order: no older matching entry is skipped | `batch_exec` (via `fifo_batch`), `d2_no_overtaking` | fully proven |
| **D3** every batch member targets the head's queue | `batch_exec` (via `fifo_batch`) | fully proven |
| **D4** at most max(1, N) members, and maximal (ended at the queue's end or another queue's entry) | `batch_exec` (exec) | fully proven |
| **D5** every non-empty prefix of a batch is a batch; completing one keeps `wf` and strictly shrinks the queue | `d5_prefix_is_fifo_batch`, `d5_complete_all_preserves_wf`, `d5_complete_prefix_shrinks` | fully proven |
| **D6** bisection ends in an admitted batch of 2..=n or the head alone, the only attempt that can refuse | `d6_bisection` | fully proven |

The shipping code is guarded by unit tests and a proptest that replays
arbitrary enqueue/dequeue/complete/batch sequences against Q1-Q5 and D1-D5 in
`crates/omoplata-work/src/landing_tests.rs`, and by CLI tests (including an
exclusive `--watch` runner) in `crates/omoplata-cli/tests/landing_queue.rs`.

`omoplata_landed_ref_model.rs` — verified as **`13 verified, 0 errors`**,
with no `assume` / `admit` / `external_body`. It models the landed-ref
namespace (ADR-0022, issue #50): a ref name below `public/` is a sequence of
opaque segments, `queue_ref(q, c)` is `[q] + c` for every queue (trunk
included), and `parse` reads a ref back as `(queue, change, layout)` under a
registry of queue names, with the pre-ADR-0022 trunk shape as the fallback.

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **N1** a queue's landing ref parses back to that queue and change | `n1_round_trip` | fully proven |
| **N2** a trunk landing is trunk's whatever the change id and registry; a trunk change `<q>/x` is never `q`'s | `n2_trunk_landing_is_trunks`, `n2_queue_named_change_is_not_that_queues` | fully proven |
| **N3** registering or removing other queues never changes a current-layout ref's owner | `n3_owner_stable`, `n3_registering_another_queue_steals_nothing` | fully proven |
| **N4** `queue_ref` is injective in `(queue, change)` | `n4_queue_ref_injective` | fully proven |
| **N5** an old trunk ref that cannot be a queue's reads as that trunk change | `n5_legacy_trunk_ref_reads_as_trunk` | fully proven |
| **N6** after `omo queue add`'s migration, registering the queue preserves every owner and gives it no landing | `n6_registration_after_migration_preserves_owners`, `n6_new_queue_starts_empty` | fully proven |
| **N7** a trunk lookup returns a ref that parses as that trunk change, never a queue's | `n7_found_ref_is_that_trunk_change`, `n7_lookup_never_returns_a_queue_ref` | fully proven |

The shipping code (`crates/omoplata-work/src/landed_ref.rs`) is guarded by unit
tests and proptests of N1-N4 and N6, and by CLI tests of the push path through
`sync::respond` and of the migration in `crates/omoplata-cli/tests/hosted_remote.rs`.

`omoplata_reland_model.rs` — verified as **`10 verified, 0 errors`**, with no `assume` / `admit` /
`external_body`. It models one file of the landing fold (ADR-0023): content is
an opaque int, the structural driver is uninterpreted, and a queue holds its
head, each landed change's landed content, and each change's authoring base.

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **E1** re-landing unchanged content keeps the head, with no conflict | `e1_unchanged_reland_is_a_no_op` | fully proven |
| **E2** re-landing an edit onto an untouched head yields the edit cleanly | `e2_reland_applies_the_edit` | fully proven |
| **E3** the trivial step's result is the head or the change | `e3_trivial_result_is_a_side` | fully proven |
| **E4** a landed change bases on its landing; a landing records the next base and leaves others | `e4_landed_change_bases_on_its_landing`, `e4_unlanded_change_bases_on_its_authoring`, `e4_landing_records_the_next_base`, `e4_landing_leaves_other_bases` | fully proven |
| **E5** land v1 then v2 ends at v2 cleanly; the old rule sends the re-land to the driver | `e5_edit_then_reland_ends_at_the_edit`, `e5_old_rule_sends_the_reland_to_the_driver` | fully proven |

The shipping code (`crates/omoplata-work/src/relanding.rs`) is guarded by unit
tests and proptests of E1-E3, and by CLI tests in
`crates/omoplata-cli/tests/reland.rs`.

## Running the proofs

```bash
cargo xtask verus all      # clone + build Verus if needed, then check every model
cargo xtask verus setup    # only build; prints VERUS_BIN and VERUS_Z3_PATH
cargo xtask verus verify   # only check, with an existing Verus
```

`verify` checks every `verus/omoplata_*_model.rs` (discovered, so a new model
needs no registration) and exits non-zero if any theorem fails. It uses
`--verus`, else `VERUS_BIN`, else the build under `--src`, else `verus` on
`PATH`; and `--z3`, else `VERUS_Z3_PATH`, else the Z3 next to the Verus binary.

## Building Verus in this environment

Verus `0.2026.07.21.1beb0fa` (Z3 4.12.5, Rust toolchain 1.96.0) builds cleanly
here. The one host that returns 403 from this environment is the **Z3 GitHub
releases** page; that is bypassed by installing the *identical* pinned Z3 binary
from PyPI (`z3-solver`). `git clone` and `static.rust-lang.org` work.

`cargo xtask verus setup` does the whole build (~6-10 min). It clones
`github.com/madmax983/verus` into `--src` (default `~/.cache/omoplata/verus-src`,
or `VERUS_SRC`; it must be outside this workspace), installs the Rust toolchain
pinned in its `rust-toolchain.toml` with `rustc-dev`, installs the Z3 version
pinned in `source/tools/get-z3.sh` with `pip install --user z3-solver==<v>`,
builds vargo, and runs `vargo build --release`. The binary lands at
`<src>/source/target-verus/release/verus`.

On a normal CI runner (with unrestricted internet), the Z3 GitHub-release 403 is
not a factor; the `verus-verification` job in `.github/workflows/ci.yml` uses the
same PyPI-Z3 path anyway for reproducibility.

`omoplata_pack_model.rs` — verified as **`32 verified, 0 errors`**, with no `assume` / `admit` /
`external_body`. It models the packed object store (ADR-0024): an index is a
sequence of `(key, offset, len)` entries with keys abstracted as `u64`, and the
store is loose objects plus packs whose contents are immutable, some durable,
some published.

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **K1** the executable index check accepts exactly the indexes with strictly ascending keys and in-bounds ranges | `validate_index` (verified exec) | fully proven |
| **K2** binary search finds a key iff the index lists it | `search` (verified exec), `k2_valid_index_keys_sorted` | fully proven |
| **K3** only durable packs are published, so every visible packed object is durable, including after a crash | `k3_*`, `k3_visible_packed_is_durable` | fully proven |
| **K4** no store step loses a visible object; repack and unpack order meet every retirement's precondition | `k4_*`, `k4_repack_may_retire`, `k4_unpack_may_retire` | fully proven |
| **K5** a lookup round that saw an unchanged pack set cannot miss a visible object | `k5_unchanged_round_cannot_miss`, `k5_miss_is_true` | fully proven |
| **K6** staging changes no visibility; commit publishes every staged object | `k6_staging_is_invisible`, `k6_commit_publishes_all` | fully proven |

Dropping `q != p` from `retire_pre`, or searching with `<=` for `<`, each makes
verification fail. The shipping code (`crates/omoplata-store/src/{pack,repack,lib}.rs`)
is guarded by unit tests, the op-sequence proptest and the concurrent
repack-while-reading test in `crates/omoplata-store/tests/packs.rs`.

`omoplata_pack_codec_model.rs` — verified as **`22 verified, 0 errors`**, with no `assume` / `admit` /
`external_body`. It models compressed pack entries (ADR-0027): a version-2 index entry is
`(key, offset, len, raw)`, `len == raw` stored as is and `len < raw` raw-deflated; the hash and
the codec (`encode`, `decode`) are uninterpreted, so nothing assumes deflate is correct.

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **K7** the executable v2 index check accepts exactly sorted, in-bounds indexes whose entries meet `len <= raw <= len * 1032 + 64`; v1 entries meet it; every decode buffer is bounded by the pack's size | `check_codec`, `validate_index_v2` (verified exec), `k7_*` | fully proven |
| **K8** the decoder accepts only a stream that ends exactly at `raw` with all input consumed; no outcome yields more than `raw` bytes | `decode_accepts` (verified exec), `k8_*` | fully proven |
| **K9** a read returns bytes only if they hash to the key, whatever the codec does; a round-tripping codec returns exactly what was written | `k9_read_is_sound`, `k9_round_trip` | fully proven |
| **K10** the writer's choice of form always meets the codec bound; an entry is deflated iff it is shorter | `choose_form` (verified exec), `k10_*` | fully proven |

Dropping the codec check from the validation loop makes verification fail. The shipping
`codec_bound`, `inflate_exact` and `deflate_if_smaller` in `crates/omoplata-store/src/pack.rs` are
guarded by the round-trip proptest, the wrong-length/trailing-byte and byte-flip tests there, and
the compressible-object mix in the op-sequence proptest.

`omoplata_push_queue_model.rs` — verified as **`7 verified, 0 errors`**, with no `assume` / `admit` /
`external_body`. It models queued pushes on the landing authority (ADR-0026): the authority's change
refs, stored submission records and landing queue, and `admit_push` plus the locked transaction that
stores, moves refs and enqueues as one step.

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **W1** no push moves a change of a submission waiting in any queue | `w1_pending_tips_frozen` | fully proven |
| **W2** a refused push and an identical retry change nothing | `w2_not_enqueued_is_noop` | fully proven |
| **W3** an admitted push moves only the pushed changes' refs | `w3_only_pushed_refs_move` | fully proven |
| **W4** the queue stays well formed (Q1, Q2) and every waiting submission has a record | `w4_step_preserves_wf` | fully proven |
| **W5** an admitted push waits in its queue at its pushed tips under its pushed record | `w5_admitted_push_is_queued` | fully proven |
| **W6** no push changes a waiting submission's stored record | `w6_pending_records_stable` | fully proven |

Dropping the frozen-tip check from `decide` makes W1 and W5 fail. The shipping code
(`crates/omoplata-work/src/push_admission.rs`, `enqueue_pushed` in `crates/omoplata-cli/src/lib.rs`) is
guarded by unit tests and `crates/omoplata-cli/tests/push_enqueue.rs`, over a path and over HTTP.

`omoplata_gc_model.rs` — verified as **`32 verified, 0 errors`**, with no `assume` / `admit` /
`external_body`. It models op-log expiry and object collection (ADR-0029): the op log is a sequence
of ref updates and undos (every ref-moving operation kind is one `Set`), undo status is the
mutually recursive `active`/`undos` pair that mirrors `OpLog::is_active`, and the object store is a
graph of tree edges over `0..n`.

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **H1** at or after a safe horizon, a checkpoint holding `refs_at(h - 1)` plus the kept operations folds to exactly the refs of the whole log | `h1_checkpoint_preserves_refs`, `h1_active_frozen` | fully proven |
| **H2** whether an operation is in effect depends only on later operations | `h2_active_reads_later` | fully proven |
| **H3** `safe_horizon` returns a horizon no kept undo crosses, no higher than requested, and the request itself when that was safe | `safe_horizon` (verified exec), `h3_exec_safe_is_safe` | fully proven |
| **S1** the worklist mark returns a set holding every root and every marked tree's entries | `mark` (verified exec) | fully proven |
| **S2** a closed set holds every object reachable from the roots | `s2_closed_holds_reachable` | fully proven |
| **S3** the sweep keeps every reachable stored object, so no reachable edge dangles | `s3_sweep_keeps_reachable`, `s3_no_dangling_after_sweep` | fully proven |
| **S4** young objects survive the sweep; the sweep only removes | `s4_young_survive`, `s4_sweep_only_removes` | fully proven |

Dropping `safe(ops, h)` from H1, or the horizon update from `safe_horizon`, each makes verification
fail. Which ids count as roots (every 64-hex run in a control file) is not modelled. The shipping
code (`crates/omoplata-work/src/{oplog,gc}.rs`, `crates/omoplata-store/src/collect.rs`) is guarded by
unit tests, the `expire_changes_no_kept_answer` proptest (H1 against `OpLog`), and
`crates/omoplata-cli/tests/gc.rs`.

`omoplata_ignore_model.rs` — verified as **`14 verified, 0 errors`**, with no `assume` / `admit` /
`external_body`. It models ignore rules in workspace snapshots (ADR-0030): a working copy and a tree
are maps from path to content, and the patterns are an uninterpreted predicate on a path and whether
it is a directory.

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **U1** an ignored file the change does not track never enters a snapshot | `u1_ignored_untracked_never_recorded` | fully proven |
| **U2** every other file present is recorded with its current content | `u2_admitted_recorded_with_content` | fully proven |
| **U3** the walk that skips ignored directories with no tracked file below records exactly the U1/U2 files | `u3_pruned_walk_is_exact` | fully proven |
| **U4** over any history of edits and snapshots, a path that stays ignored and starts untracked is never recorded | `u4_never_enters_a_history` | fully proven |
| **U5** a checkout holds the target, deletes only recorded files, and keeps an ignored untracked file unless the target needs its path | `u5_*` | fully proven |
| **U6** a snapshot right after a checkout is the target, if the leftovers are still ignored | `u6_checkout_is_clean` | fully proven |

Dropping the tracked-file exception from the walk makes U3 fail, and a checkout that wipes the whole
directory makes U5 fail. Glob matching and empty directories are not modelled. The shipping code
(`crates/omoplata-work/src/{ignore_rules,workspace}.rs`) is guarded by
`crates/omoplata-work/tests/ignore_rules.rs`, which compares snapshots with `git add -A`, and by
`crates/omoplata-cli/tests/ignored_files.rs`.

`omoplata_file_kind_model.rs` — verified as **`17 verified, 0 errors`**, with no `assume` / `admit` /
`external_body`. It models file kinds in trees (ADR-0031): plain, executable, symlink or directory,
through encoding, merging, scan and checkout, and the git bridge.

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **X1** kind words and git modes read back as written; a tree of plain files and directories keeps its old bytes | `x1_*` | fully proven |
| **X2** a merge keeps every one-sided change to the executable bit and to the content | `x2_one_sided_changes_survive`, `x2_chmod_meets_edit` | fully proven |
| **X3** the executable bit always merges, and swapping the sides changes nothing | `x3_bit_always_merges` | fully proven |
| **X4** a scan right after a checkout records the tree's kinds on every filesystem; one that shows kinds is believed | `x4_*` | fully proven |
| **X5** the bridge writes the kind's git mode; only a mode the parent's record lost is inherited | `x5_*` | fully proven |
| **X6** restoring kinds from a fresh import repairs exactly the files whose kind was lost | `x6_*` | fully proven |

Always keeping our side's bit makes X2, X3 and X6 fail; ignoring the previous kind of a symlink in the
scan makes X4 fail; always inheriting the parent's mode makes X5 fail. The model takes one parent and
one path at a time, and merging text is left to the kernel models. The shipping code is guarded by its
unit tests and by `crates/omoplata-cli/tests/file_kinds.rs`.

`omoplata_conflict_term_model.rs` — verified as **`25 verified, 0 errors`**, with no `assume` /
`admit` / `external_body`. It models files that hold conflicts as values (ADR-0032): a file is a
list of text lines and conflicts whose sides are files again, written with one tag per line.

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **V1** escaping a text line and unescaping it gives the same line | `v1_escape_round_trips`, `v1_escape_is_injective` | fully proven |
| **V2** an escaped line is never a marker, and a file made from text carries no conflict | `v2_escaped_is_no_marker`, `v2_text_carries_nothing`, `v2_text_has_no_structure` | fully proven |
| **V3** a written file reads back as itself, so one file has one stored form | `v3_round_trip`, `v3_injective` | fully proven |
| **V4** a value's token names that value for as long as the table grows | `v4_token_names_its_value`, `v4_tokens_are_stable` | fully proven |
| **V5** the chosen marker length is one no text line has, so rendered lines read back as what they were; reading the same copy again gives the same lines | `v5_marker_length_is_free`, `v5_lines_read_back`, `v5_rereading_is_stable` | fully proven |
| **V6** a file is stored as a conflict object exactly when it carries a conflict, and a strict queue admits a tree exactly when no file does | `v6_storage_is_canonical`, `v6_strict_gate_is_exact` | fully proven |

The shipping code (`crates/omoplata-algebra/src/term.rs`, `crates/omoplata-drivers/src/terms.rs`) is
guarded by unit and property tests and `crates/omoplata-cli/tests/conflict_values.rs`.

`omoplata_changes_model.rs` — verified as **`9 verified, 0 errors`**, with no `assume` / `admit` /
`external_body`. It models what `omo status` and `omo diff` report for a workspace (ADR-0033): a tree
is a map from path to content, compared with the change's landing base.

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **Y1** nothing is reported exactly when the working copy equals the base, up to base files the workspace never held | `y1_*` | fully proven |
| **Y2** applying the report to the base, and dropping the never-held files, gives the working copy | `y2_report_rebuilds_the_working_copy` | fully proven |
| **Y3** skipping a directory whose two subtrees have one id loses no change | `y3_equal_subtrees_hide_no_change` | fully proven, given that equal ids mean equal content |
| **Y4** a missing base file is reported as deleted or counted as never held, exactly one of the two | `y4_*` | fully proven |
| **Y5** right after a landing the report is empty, and after one edit it is exactly that edit | `y5_*` | fully proven |

Reporting every missing base file as deleted makes Y4 fail. Empty directories are not modelled. The
shipping code (`crates/omoplata-work/src/changes.rs`) is guarded by its property tests, which check
Y1, Y2 and Y4 on generated trees, and by `crates/omoplata-cli/tests/status_diff.rs`.

`omoplata_deletion_model.rs` — verified as **`17 verified, 0 errors`**, with no `assume` / `admit` /
`external_body`. It models how a landing tells a deleted file from one the change never had
(ADR-0034), one path at a time, and what the op log knows after any sequence of checkouts, snapshots,
landings and pushes.

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **F1** a deleted file leaves the head when nobody else changed it | `f1_a_deletion_lands` | fully proven |
| **F2** a file the working copy never held stays as the head has it | `f2_a_file_never_held_stays` | fully proven |
| **F3** a file one side deleted and the other changed is refused, both ways, and only that is | `f3_*` | fully proven |
| **F4** re-landing the change, or landing a stale copy, does not bring the file back | `f4_*` | fully proven |
| **F5** only a file that was in the current working copy can be deleted, over every history | `f5_*` | fully proven |
| **F6** `omo status` lists exactly what a landing deletes, finds already gone, or refuses | `f6_status_lists_what_landing_deletes` | fully proven |
| **F7** a backport carries an approval over a deletion only when a landing took the file away | `f7_*` | fully proven |

The merge driver is opaque. The shipping code (`crates/omoplata-work/src/relanding.rs`,
`crates/omoplata-work/src/oplog.rs`, `reconcile_core` in `crates/omoplata-cli/src/lib.rs`) is guarded by
unit and property tests and by `crates/omoplata-cli/tests/deletions.rs`.

`omoplata_stack_model.rs` — verified as **`32 verified, 0 errors`**, with no `assume` / `admit` /
`external_body`. It models stacks of changes, the change graph saved in the op log, landing one change
of a stack, and undoing back to an operation (ADR-0035). Stacks and landings are modelled one path at a
time.

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **J1** (I6) a replaced or folded revision names a newer one that exists | `j1_*` | fully proven |
| **J2** the parents form separate chains: no cycle, no two children of one change | `j2_every_rewrite_keeps_the_chains` | fully proven |
| **J3** every verb leaves the stack in step, with the right changes in it | `j3_*` | fully proven |
| **J4** no verb changes the tree at the top, or the changes above those it works on | `j4_*` | fully proven |
| **J5** swapping two independent changes twice is the identity | `j5_*` | fully proven |
| **J6** a stack depends only on what its authors wrote, so taking an amend back restores it | `j6_*` | fully proven |
| **J7** a change lands none of the edits below it, either landing order gives the top tree, and a change that only moved lands nothing | `j7_*` | fully proven |
| **J8** undoing to an operation restores the state right after it, for every log | `j8_*` | fully proven |

The merge driver is opaque. The shipping code (`stack.rs`, `change_graph.rs` and `oplog.rs` in
`crates/omoplata-work/src/`, `crates/omoplata-cli/src/stack.rs`) is guarded by property tests of J1-J6
and J8, and by `crates/omoplata-cli/tests/stacks.rs`.

`omoplata_stats_model.rs` — verified as **`22 verified, 0 errors`**, with no `assume` / `admit` /
`external_body`. It models how the trial journal is counted and judged (ADR-0036): the journal is a
sequence of events and the tally is a fold over it.

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **Z1** every counted merge is in exactly one tier, and one git would have made never raises the judged share | `z1_*` | fully proven |
| **Z2** recording a merge or flag again changes nothing | `z2_recording_again_changes_nothing` | fully proven |
| **Z3** a flag's verdict is the last one given, and correct flags are among the judged ones | `z3_*` | fully proven |
| **Z4** corruption found and not dismissed always means stop; without a check the answer is never "continue" | `z4_*` | fully proven |
| **Z5** a share is never both good enough and bad enough, a better one never gets a worse verdict, and the arithmetic does not overflow | `z5_*`, `judge_exec` (exec) | fully proven |

Keys and ids are opaque. The shipping code (`crates/omoplata-work/src/stats.rs`) is guarded by unit and
property tests of Z1-Z5, and by `crates/omoplata-cli/tests/stats.rs`.

`omoplata_reach_model.rs` — verified as **`6 verified, 0 errors`**, with no `assume` / `admit` /
`external_body`. It models the walk with which `omo verify --git` looks for lost git objects
(ADR-0036, issue #77).

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **Z6** when the walk ends, an object is reported if and only if the repository lacks it and a ref needs it | `z6_*` | fully proven |

That the walk ends is not modelled: each object is expanded once. The shipping code
(`crates/omoplata-git/src/reach.rs`) is guarded by `crates/omoplata-git/tests/reach.rs`, which removes
each object of a repository in turn.

`omoplata_publish_model.rs` — verified as **`18 verified, 0 errors`**, with no `assume` / `admit` /
`external_body`. It models publishing changes to pull request branches that others commit to as well
(ADR-0037).

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **O1** a publish builds on a branch only if omo holds its content or main has it | `o1_*` | fully proven |
| **O2** a branch only moves forward, over every history | `o2_*` | fully proven |
| **O3** a publish replaces only content omo had taken in, over every history with pulls, undos and other people's commits | `o3_*` | fully proven |
| **O4** a refused publish changes nothing, and a pull ends the refusal | `o4_*` | fully proven |
| **O5** the published content is main with the changes' edits and nothing else | `o5_*` | fully proven |
| **O6** after an update, the workspace is what gets published | `o6_*` | fully proven |
| **O7** a checked pull publishes what others committed, and one into the top of a stack passes the check | `o7_*` | fully proven |

The merge driver is opaque, and so is the set of changes a branch was published from. The shipping code
(`crates/omoplata-cli/src/publish.rs`, `rebase_onto` in `crates/omoplata-work/src/stack.rs`) is guarded
by a property test, by `crates/omoplata-cli/tests/publish.rs` and by `cargo xtask dogfood`.

`omoplata_additions_model.rs` — verified as **`13 verified, 0 errors`**, with no `assume` / `admit` /
`external_body`. It models how the Markdown driver keeps what two sides added at one place
(ADR-0040): each side's additions are a sequence of named entries.

| Invariant | Theorem | Status |
|-----------|---------|--------|
| **MD1** each side's additions are all in the result, in that side's order, and nothing else is | `md1_additions_survive` | fully proven |
| **MD2** no name is in the result twice, and one name with two contents always refuses the merge | `md2_*` | fully proven |
| **MD3** swapping the sides changes at most the order | `md3_same_entries_either_way` | fully proven |

Comparing only the names of entries that both sides have makes MD1 fail. Which entries have names, and
which places are clear enough, is not modelled. The shipping code
(`crates/omoplata-drivers/src/markdown/entries.rs`) is guarded by the unit and property tests next to it.
