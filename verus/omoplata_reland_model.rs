// Machine-checked model of re-landing an edited change (ADR-0023).
//
// This file is verified by the Verus binary (see `cargo xtask verus verify`), NOT by
// plain `cargo`; like the other models it lives outside the cargo workspace.
//
// Landing folds a change onto its queue's merged trunk as
// `merge(base, head, change)`, one file at a time. Before ADR-0023 `base` was
// always the trunk as of the change's first snapshot, so once a change had
// landed, its own earlier content sat in the head but not in the base: every
// later edit of the same change looked like a second, concurrent rewrite of
// the same text and became a false conflict. ADR-0023 takes the base from the
// change's own landed tip once it has one. This model proves, per file:
//
//   E1  re-landing unchanged content is a no-op: the head is kept exactly and
//       nothing conflicts, whatever else landed since -> `e1_*`
//   E2  re-landing an edit when nobody else touched the file since the last
//       landing yields exactly the edit, cleanly -> `e2_*`
//   E3  the trivial step never invents content: its result is the head or the
//       change -> `e3_*`
//   E4  base selection: a landed change's base is its landed content, and a
//       landing records the content the next landing of that change diffs
//       from; other changes' bases are untouched -> `e4_*`
//   E5  the bug, and its fix, on a whole trace: land v1 onto an untouched
//       head, then edit to v2 and land again. The new rule ends at v2 with no
//       driver call; the old rule hands the driver a both-sides-changed merge
//       whenever the authoring base, v1 and v2 differ -> `e5_*`
//
// File content is an opaque int. The structural merge driver is an
// uninterpreted function: the theorems hold whatever it does, because the
// cases they cover never reach it. The shipping code
// (`crates/omoplata-work/src/relanding.rs`, used by `reconcile_core` in
// `crates/omoplata-cli/src/lib.rs`) is not itself verified; its unit and
// property tests check the same properties. No `assume`, `admit`, or
// `external_body` appears in this file.

use vstd::prelude::*;

verus! {

pub struct Merged {
    pub value: int,
    pub conflict: bool,
}

/// The trivial three-way step: `Some(result)` when at most one side changed.
pub open spec fn trivial(base: int, head: int, change: int) -> Option<int> {
    if head == base || head == change {
        Some(change)
    } else if change == base {
        Some(head)
    } else {
        None
    }
}

/// The Tier-2 driver for a both-sides-changed file (opaque).
pub uninterp spec fn driver(base: int, head: int, change: int) -> Merged;

/// One file of `reconcile_core`'s fold.
pub open spec fn fold(base: int, head: int, change: int) -> Merged {
    match trivial(base, head, change) {
        Some(v) => Merged { value: v, conflict: false },
        None => driver(base, head, change),
    }
}

/// A queue's view of one file: its merged head, each landed change's landed
/// content, and each change's authoring base (the head at its first snapshot).
pub struct Queue {
    pub head: int,
    pub landed: Map<int, int>,
    pub authored: Map<int, int>,
}

/// ADR-0023 base selection (`change_base`).
pub open spec fn base_of(q: Queue, c: int) -> int {
    if q.landed.contains_key(c) { q.landed[c] } else { q.authored[c] }
}

/// The pre-ADR-0023 base: always the authoring trunk.
pub open spec fn old_base_of(q: Queue, c: int) -> int {
    q.authored[c]
}

/// Landing change `c` at content `v`: fold it onto the head and record the
/// landed ref.
pub open spec fn land(q: Queue, c: int, v: int) -> (Queue, bool) {
    let m = fold(base_of(q, c), q.head, v);
    (Queue { head: m.value, landed: q.landed.insert(c, v), authored: q.authored }, m.conflict)
}

pub open spec fn old_land(q: Queue, c: int, v: int) -> (Queue, bool) {
    let m = fold(old_base_of(q, c), q.head, v);
    (Queue { head: m.value, landed: q.landed.insert(c, v), authored: q.authored }, m.conflict)
}

// ---------------------------------------------------------------- E1

pub proof fn e1_unchanged_reland_is_a_no_op(q: Queue, c: int)
    requires
        q.landed.contains_key(c),
    ensures
        land(q, c, q.landed[c]).0.head == q.head,
        !land(q, c, q.landed[c]).1,
{
}

// ---------------------------------------------------------------- E2

pub proof fn e2_reland_applies_the_edit(q: Queue, c: int, v: int)
    requires
        q.landed.contains_key(c),
        q.head == q.landed[c],
    ensures
        land(q, c, v).0.head == v,
        !land(q, c, v).1,
{
}

// ---------------------------------------------------------------- E3

pub proof fn e3_trivial_result_is_a_side(base: int, head: int, change: int)
    ensures
        trivial(base, head, change) matches Some(v) ==> (v == head || v == change),
        trivial(base, head, change) is None ==> (head != base && change != base
            && head != change),
{
}

// ---------------------------------------------------------------- E4

pub proof fn e4_landed_change_bases_on_its_landing(q: Queue, c: int)
    requires
        q.landed.contains_key(c),
    ensures
        base_of(q, c) == q.landed[c],
{
}

pub proof fn e4_unlanded_change_bases_on_its_authoring(q: Queue, c: int)
    requires
        !q.landed.contains_key(c),
    ensures
        base_of(q, c) == q.authored[c],
{
}

pub proof fn e4_landing_records_the_next_base(q: Queue, c: int, v: int)
    ensures
        base_of(land(q, c, v).0, c) == v,
{
}

pub proof fn e4_landing_leaves_other_bases(q: Queue, c: int, v: int, d: int)
    requires
        d != c,
    ensures
        base_of(land(q, c, v).0, d) == base_of(q, d),
{
}

// ---------------------------------------------------------------- E5

pub proof fn e5_edit_then_reland_ends_at_the_edit(q: Queue, c: int, v1: int, v2: int)
    requires
        // Nobody else changed the file since `c` was based: its first landing
        // applies cleanly.
        q.head == base_of(q, c),
    ensures
        ({
            let (q1, k1) = land(q, c, v1);
            let (q2, k2) = land(q1, c, v2);
            q1.head == v1 && !k1 && q2.head == v2 && !k2
        }),
{
}

pub proof fn e5_old_rule_sends_the_reland_to_the_driver(q: Queue, c: int, v1: int, v2: int)
    requires
        !q.landed.contains_key(c),
        q.head == q.authored[c],
        q.authored[c] != v1,
        q.authored[c] != v2,
        v1 != v2,
    ensures
        ({
            let (q1, _) = old_land(q, c, v1);
            q1.head == v1 && trivial(old_base_of(q1, c), q1.head, v2) is None
        }),
{
}

fn main() {}

} // verus!
