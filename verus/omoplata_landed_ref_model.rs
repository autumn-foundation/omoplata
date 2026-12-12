// Machine-checked model of the landed-ref namespace (ADR-0022, issue #50).
//
// This file is verified by the Verus binary (see `cargo xtask verus verify`), NOT by
// plain `cargo`; like the other models it lives outside the cargo workspace.
//
// A landing writes a `public/…` ref, and every reader (the `landed(q)` revset,
// the support base a landing reconciles from, the git bridge, backport) has to
// decide which queue owns it. Before ADR-0022 trunk landed at
// `public/<change>` and every other queue at `public/<queue>/<change>`, so a
// trunk landing of a change named `release/evil` wrote `public/release/evil`
// and was read as a `release` landing. ADR-0022 lands trunk at
// `public/trunk/<change>` too, keeps reading the old shape as trunk when it
// cannot be a queue's ref, and moves old-shape refs out of a queue's namespace
// when that queue is registered. This model proves:
//
//   N1  round trip: the ref any queue (trunk or registered) writes for a
//       change parses back to exactly that queue and change -> `n1_*`
//   N2  the issue: a trunk landing is owned by trunk whatever the change id is
//       and whatever queues are registered -> `n2_*`
//   N3  stability: registering or removing *other* queues never changes who
//       owns a current-layout ref -> `n3_*`
//   N4  the landing ref is injective in (queue, change), so two landings never
//       share a ref -> `n4_*`
//   N5  legacy compatibility: an old trunk ref that cannot be a queue's ref
//       still reads as that trunk change -> `n5_*`
//   N6  registration migration: after `migrate` moves the old-shape refs in a
//       new queue's namespace, registering that queue changes the owner of no
//       ref, and adds no landing to the new queue -> `n6_*`
//   N7  lookup: the trunk ref `find_trunk` returns for a change always parses
//       as that trunk change -> `n7_*`
//
// A ref name below `public/` is modelled as its sequence of '/'-separated
// segments; a segment is an opaque int and `trunk_seg()` is the segment `trunk`.
// Queue names are single segments (the shipping registry refuses a name with
// '/'), and a change id is a non-empty segment sequence.
//
// The shipping functions (`crates/omoplata-work/src/landed_ref.rs`) are not
// themselves verified; their unit and property tests check the same
// properties. No `assume`, `admit`, or `external_body` appears in this file.

use vstd::prelude::*;

verus! {

pub open spec fn trunk_seg() -> int { 0 }

pub enum Layout {
    Current,
    Legacy,
}

pub struct Owner {
    pub queue: int,
    pub change: Seq<int>,
    pub layout: Layout,
}

/// `queue_ref(q, c)`: `public/<q>/<c>` for every queue, trunk included.
pub open spec fn queue_ref(q: int, c: Seq<int>) -> Seq<int> {
    seq![q] + c
}

/// A queue that can own current-layout refs under registry `reg`.
pub open spec fn known(q: int, reg: Set<int>) -> bool {
    q == trunk_seg() || reg.contains(q)
}

/// `parse_landed_ref`: the owner of `public/<r>` under registry `reg`.
pub open spec fn parse(r: Seq<int>, reg: Set<int>) -> Owner {
    if r.len() >= 2 && r[0] == trunk_seg() {
        Owner { queue: trunk_seg(), change: r.drop_first(), layout: Layout::Current }
    } else if r.len() >= 2 && reg.contains(r[0]) {
        Owner { queue: r[0], change: r.drop_first(), layout: Layout::Current }
    } else {
        Owner { queue: trunk_seg(), change: r, layout: Layout::Legacy }
    }
}

// ===== N1 round trip ======================================================

proof fn lemma_queue_ref_parts(q: int, c: Seq<int>)
    requires c.len() >= 1,
    ensures
        queue_ref(q, c).len() >= 2,
        queue_ref(q, c)[0] == q,
        queue_ref(q, c).drop_first() =~= c,
{
    assert(queue_ref(q, c).drop_first() =~= c);
}

pub proof fn n1_round_trip(q: int, c: Seq<int>, reg: Set<int>)
    requires c.len() >= 1, known(q, reg),
    ensures
        parse(queue_ref(q, c), reg).queue == q,
        parse(queue_ref(q, c), reg).change =~= c,
        parse(queue_ref(q, c), reg).layout == Layout::Current,
{
    lemma_queue_ref_parts(q, c);
}

// ===== N2 trunk landings stay trunk's =====================================

pub proof fn n2_trunk_landing_is_trunks(c: Seq<int>, reg: Set<int>)
    requires c.len() >= 1,
    ensures
        parse(queue_ref(trunk_seg(), c), reg).queue == trunk_seg(),
        parse(queue_ref(trunk_seg(), c), reg).change =~= c,
{
    n1_round_trip(trunk_seg(), c, reg);
}

/// The exact shape of the bug: a trunk change named `<q>/x` with `q`
/// registered is still not a landing on `q`.
pub proof fn n2_queue_named_change_is_not_that_queues(q: int, x: Seq<int>, reg: Set<int>)
    requires x.len() >= 1, reg.contains(q), q != trunk_seg(),
    ensures parse(queue_ref(trunk_seg(), seq![q] + x), reg).queue != q,
{
    assert((seq![q] + x).len() >= 1);
    n2_trunk_landing_is_trunks(seq![q] + x, reg);
}

// ===== N3 stability under registry changes ================================

pub proof fn n3_owner_stable(q: int, c: Seq<int>, reg1: Set<int>, reg2: Set<int>)
    requires c.len() >= 1, known(q, reg1), known(q, reg2),
    ensures parse(queue_ref(q, c), reg1) == parse(queue_ref(q, c), reg2),
{
    n1_round_trip(q, c, reg1);
    n1_round_trip(q, c, reg2);
    assert(parse(queue_ref(q, c), reg1).change =~= parse(queue_ref(q, c), reg2).change);
}

pub proof fn n3_registering_another_queue_steals_nothing(q: int, c: Seq<int>, reg: Set<int>, q2: int)
    requires c.len() >= 1, known(q, reg),
    ensures parse(queue_ref(q, c), reg.insert(q2)) == parse(queue_ref(q, c), reg),
{
    n3_owner_stable(q, c, reg.insert(q2), reg);
}

// ===== N4 injectivity =====================================================

pub proof fn n4_queue_ref_injective(q1: int, c1: Seq<int>, q2: int, c2: Seq<int>)
    requires c1.len() >= 1, c2.len() >= 1, queue_ref(q1, c1) =~= queue_ref(q2, c2),
    ensures q1 == q2, c1 =~= c2,
{
    lemma_queue_ref_parts(q1, c1);
    lemma_queue_ref_parts(q2, c2);
}

// ===== N5 legacy compatibility ============================================

pub proof fn n5_legacy_trunk_ref_reads_as_trunk(c: Seq<int>, reg: Set<int>)
    requires c.len() >= 1, c.len() == 1 || !known(c[0], reg),
    ensures parse(c, reg) == (Owner { queue: trunk_seg(), change: c, layout: Layout::Legacy }),
{
}

// ===== N6 migration on queue registration =================================

/// The rewrite `omo queue add <nq>` applies before registering `nq`: an
/// old-shape trunk ref whose first segment is `nq` moves to `public/trunk/…`.
pub open spec fn migrate(r: Seq<int>, nq: int, reg: Set<int>) -> Seq<int> {
    if parse(r, reg).layout == Layout::Legacy && r.len() >= 2 && r[0] == nq {
        queue_ref(trunk_seg(), r)
    } else {
        r
    }
}

pub proof fn n6_registration_after_migration_preserves_owners(r: Seq<int>, nq: int, reg: Set<int>)
    requires r.len() >= 1, nq != trunk_seg(),
    ensures
        parse(migrate(r, nq, reg), reg.insert(nq)).queue == parse(r, reg).queue,
        parse(migrate(r, nq, reg), reg.insert(nq)).change =~= parse(r, reg).change,
{
    if parse(r, reg).layout == Layout::Legacy && r.len() >= 2 && r[0] == nq {
        n2_trunk_landing_is_trunks(r, reg.insert(nq));
    } else if parse(r, reg).layout == Layout::Current {
        // Current refs keep their (known) owner.
        assert(reg.insert(nq).contains(r[0]) || r[0] == trunk_seg());
    } else {
        // An old-shape ref outside `nq`'s namespace stays old-shape trunk.
        assert(r.len() < 2 || (r[0] != trunk_seg() && !reg.insert(nq).contains(r[0])));
    }
}

/// Corollary: registration adds no landing to the new queue, so the first
/// landing on it reconciles from content that was reviewed for it.
pub proof fn n6_new_queue_starts_empty(r: Seq<int>, nq: int, reg: Set<int>)
    requires r.len() >= 1, nq != trunk_seg(), !reg.contains(nq),
    ensures parse(migrate(r, nq, reg), reg.insert(nq)).queue != nq,
{
    n6_registration_after_migration_preserves_owners(r, nq, reg);
}

// ===== N7 lookup ==========================================================

pub enum Found {
    Current,
    Legacy,
    Missing,
}

/// `find_landed(refs, trunk, c)`: the current ref first, then the old shape
/// only when it really parses as trunk's change `c`.
pub open spec fn find_trunk(refs: Set<Seq<int>>, c: Seq<int>, reg: Set<int>) -> Found {
    if refs.contains(queue_ref(trunk_seg(), c)) {
        Found::Current
    } else if refs.contains(c) && parse(c, reg) == (Owner { queue: trunk_seg(), change: c, layout: Layout::Legacy }) {
        Found::Legacy
    } else {
        Found::Missing
    }
}

pub proof fn n7_found_ref_is_that_trunk_change(refs: Set<Seq<int>>, c: Seq<int>, reg: Set<int>)
    requires c.len() >= 1,
    ensures
        find_trunk(refs, c, reg) == Found::Current ==> parse(queue_ref(trunk_seg(), c), reg).queue == trunk_seg()
            && parse(queue_ref(trunk_seg(), c), reg).change =~= c,
        find_trunk(refs, c, reg) == Found::Legacy ==> parse(c, reg).queue == trunk_seg()
            && parse(c, reg).change =~= c,
{
    n2_trunk_landing_is_trunks(c, reg);
}

/// A trunk lookup never returns a queue's ref: the bug's read-side twin.
pub proof fn n7_lookup_never_returns_a_queue_ref(refs: Set<Seq<int>>, q: int, x: Seq<int>, reg: Set<int>)
    requires x.len() >= 1, reg.contains(q), q != trunk_seg(),
    ensures find_trunk(refs, seq![q] + x, reg) != Found::Legacy,
{
    let c = seq![q] + x;
    assert(c.len() >= 2 && c[0] == q);
}

fn main() {}

} // verus!
