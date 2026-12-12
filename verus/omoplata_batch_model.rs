// Machine-checked model of **line-disjoint batch landing** (ADR-0016,
// ADR-0009 future work): the Tier-0 batch admission rule after it is sharpened
// from "changed the same definition" to "changed the same definition on
// overlapping lines".
//
// Verified by the Verus binary via `cargo xtask verus verify`, NOT by plain `cargo`
// (this directory is outside the cargo workspace on purpose; see README.md).
//
// WHAT THIS IS. A model of `land_batch_in_queue`'s pairwise collision check in
// `crates/omoplata-work/src/queue.rs`. Each submission carries, per path, its
// definition support (the `rust_support` set, or the whole-file token) and,
// optionally, its line edit against the queue's landed base (a `Patch`, whose
// hunks are modelled by their half-open base support `[start, start + len)`).
// Two submissions collide on a path iff their definition supports intersect
// AND their line edits are not known to be *separated* (some pair of hunks has
// no unchanged base line between them, or a line edit is missing).
// Separation is deliberately stricter than the algebra's `commute` test: two
// touching hunks commute, but the line merge (diff3) conflicts on them, and an
// admitted batch must also reconcile cleanly. The theorems are what a fleet relies
// on when it lands several submissions as one batch:
//
//   * L1 (symmetric): whether two submissions collide does not depend on which
//     is "first"; nor does the hunk conflict test.
//                                     -> `l1_hunks_conflict_symmetric`,
//                                        `l1_pair_collides_symmetric`
//   * L2 (sharpening only admits more): every batch the old definition-only
//     rule admitted is still admitted, so no batch that landed before this
//     change is refused after it.     -> `l2_sharpening_monotone`
//   * L3 (soundness): in an admitted batch, every pair that shares a
//     definition on a path has separated line edits there, and separated
//     edits commute — exactly the I10 premise (disjoint support ⇒ both application orders agree), so the
//     merged content is order-independent.
//                                     -> `l3_admitted_pairs_commute`
//   * L4 (order independence): any permutation of an admitted batch is
//     admitted, so the landing order inside a batch carries no meaning.
//                                     -> `l4_permutation_admitted`
//   * L5 (conservative fallback): with no line edits anywhere the rule is
//     exactly the old definition rule — missing line information can only
//     refuse, never admit.            -> `l5_no_lines_is_definition_rule`
//   * L6 (executable check): `lines_separated_exec` computes exactly the spec
//     separation test on concrete hunks, with no arithmetic overflow.
//                                     -> `hunks_separated_exec`,
//                                        `lines_separated_exec`
//
// The commutation itself — disjoint hunks applied in either order give the
// same document — is I10 in `omoplata_algebra_model.rs` (proven for the
// length-preserving core; the general length-changing diamond is ADR-0003's
// I5 item). L3 is what connects batch admission to that lemma.
//
// Definitions and paths are opaque integer tokens; only equality is used,
// which is all the shipping code uses on definition keys and paths.
//
// WHAT THIS IS NOT. The shipping check is not itself verified; it is guarded
// by unit and property tests in `crates/omoplata-work/src/queue.rs` and CLI
// tests in `crates/omoplata-cli/tests/cli.rs`. This module is its
// machine-checked twin.
//
// No `assume`, `admit`, or `external_body` is used anywhere in this file.

use vstd::prelude::*;

verus! {

/// One hunk of a line edit, by its base support `[start, start + len)`.
/// A pure insertion has `len == 0`.
pub struct Hunk {
    pub start: nat,
    pub len: nat,
}

/// `hunks_conflict` in `commute.rs`: two hunks are cleanly ordered iff exactly
/// one of `before`/`after` holds. Both failing is an overlap; both holding is
/// two insertions at the same base point (ambiguous order).
pub open spec fn hunks_conflict(h: Hunk, k: Hunk) -> bool {
    let before = h.start + h.len <= k.start;
    let after = k.start + k.len <= h.start;
    before == after
}

/// The batch rule's test (`hunks_separated` in `queue.rs`): at least one
/// unchanged base line lies strictly between the two hunks. Stricter than
/// `!hunks_conflict` so that the line merge (diff3) is also clean.
pub open spec fn hunks_separated(h: Hunk, k: Hunk) -> bool {
    h.start + h.len < k.start || k.start + k.len < h.start
}

/// Every hunk of `p` is separated from every hunk of `q`.
pub open spec fn lines_separated(p: Seq<Hunk>, q: Seq<Hunk>) -> bool {
    forall|i: int, j: int|
        0 <= i < p.len() && 0 <= j < q.len() ==> hunks_separated(#[trigger] p[i], #[trigger] q[j])
}

/// `commute(p, q)` is `Independent`: no hunk of `p` conflicts with any of `q`.
pub open spec fn lines_commute(p: Seq<Hunk>, q: Seq<Hunk>) -> bool {
    forall|i: int, j: int|
        0 <= i < p.len() && 0 <= j < q.len() ==> !hunks_conflict(
            #[trigger] p[i],
            #[trigger] q[j],
        )
}

/// What one submission did to one path: its definition support and, when the
/// observer computed it, its line edit against the landed base.
pub struct PathEdit {
    pub defs: Set<int>,
    pub lines: Option<Seq<Hunk>>,
}

/// A submission's support manifest: path -> what it did there.
pub type Manifest = Map<int, PathEdit>;

pub open spec fn shares_def(a: PathEdit, b: PathEdit) -> bool {
    exists|d: int| a.defs.contains(d) && b.defs.contains(d)
}

pub open spec fn line_disjoint(a: PathEdit, b: PathEdit) -> bool {
    &&& a.lines is Some
    &&& b.lines is Some
    &&& lines_separated(a.lines->Some_0, b.lines->Some_0)
}

/// The sharpened per-path rule.
pub open spec fn path_collides(a: PathEdit, b: PathEdit) -> bool {
    shares_def(a, b) && !line_disjoint(a, b)
}

pub open spec fn pair_collides(ma: Manifest, mb: Manifest) -> bool {
    exists|p: int| #![auto] ma.contains_key(p) && mb.contains_key(p) && path_collides(ma[p], mb[p])
}

/// The pre-ADR-0016 definition-only rule.
pub open spec fn old_pair_collides(ma: Manifest, mb: Manifest) -> bool {
    exists|p: int| #![auto] ma.contains_key(p) && mb.contains_key(p) && shares_def(ma[p], mb[p])
}

/// `land_batch_in_queue` admits the batch: no ordered pair collides.
pub open spec fn admits(s: Seq<Manifest>) -> bool {
    forall|i: int, j: int| 0 <= i < j < s.len() ==> !pair_collides(#[trigger] s[i], #[trigger] s[j])
}

pub open spec fn old_admits(s: Seq<Manifest>) -> bool {
    forall|i: int, j: int|
        0 <= i < j < s.len() ==> !old_pair_collides(#[trigger] s[i], #[trigger] s[j])
}

/// No edit carries line information.
pub open spec fn no_lines(s: Seq<Manifest>) -> bool {
    forall|i: int, p: int| 0 <= i < s.len() && #[trigger] s[i].contains_key(p) ==> s[i][p].lines is None
}

/// L1: the hunk conflict test is symmetric.
pub proof fn l1_hunks_conflict_symmetric(h: Hunk, k: Hunk)
    ensures
        hunks_conflict(h, k) == hunks_conflict(k, h),
{
}

proof fn lemma_lines_commute_symmetric(p: Seq<Hunk>, q: Seq<Hunk>)
    ensures
        lines_commute(p, q) == lines_commute(q, p),
{
    if lines_commute(p, q) {
        assert forall|i: int, j: int| 0 <= i < q.len() && 0 <= j < p.len() implies !hunks_conflict(
            #[trigger] q[i],
            #[trigger] p[j],
        ) by {
            l1_hunks_conflict_symmetric(p[j], q[i]);
        }
    }
    if lines_commute(q, p) {
        assert forall|i: int, j: int| 0 <= i < p.len() && 0 <= j < q.len() implies !hunks_conflict(
            #[trigger] p[i],
            #[trigger] q[j],
        ) by {
            l1_hunks_conflict_symmetric(q[j], p[i]);
        }
    }
}

proof fn lemma_lines_separated_symmetric(p: Seq<Hunk>, q: Seq<Hunk>)
    ensures
        lines_separated(p, q) == lines_separated(q, p),
{
    if lines_separated(p, q) {
        assert forall|i: int, j: int| 0 <= i < q.len() && 0 <= j < p.len() implies hunks_separated(
            #[trigger] q[i],
            #[trigger] p[j],
        ) by {
            assert(hunks_separated(p[j], q[i]));
        }
    }
    if lines_separated(q, p) {
        assert forall|i: int, j: int| 0 <= i < p.len() && 0 <= j < q.len() implies hunks_separated(
            #[trigger] p[i],
            #[trigger] q[j],
        ) by {
            assert(hunks_separated(q[j], p[i]));
        }
    }
}

/// Separation implies the algebra's commutation test (I10's premise).
pub proof fn lemma_separated_commute(p: Seq<Hunk>, q: Seq<Hunk>)
    requires
        lines_separated(p, q),
    ensures
        lines_commute(p, q),
{
    assert forall|i: int, j: int| 0 <= i < p.len() && 0 <= j < q.len() implies !hunks_conflict(
        #[trigger] p[i],
        #[trigger] q[j],
    ) by {
        assert(hunks_separated(p[i], q[j]));
    }
}

proof fn lemma_path_collides_symmetric(a: PathEdit, b: PathEdit)
    ensures
        path_collides(a, b) == path_collides(b, a),
{
    if a.lines is Some && b.lines is Some {
        lemma_lines_separated_symmetric(a.lines->Some_0, b.lines->Some_0);
    }
    if shares_def(a, b) {
        let d = choose|d: int| a.defs.contains(d) && b.defs.contains(d);
        assert(b.defs.contains(d) && a.defs.contains(d));
    }
    if shares_def(b, a) {
        let d = choose|d: int| b.defs.contains(d) && a.defs.contains(d);
        assert(a.defs.contains(d) && b.defs.contains(d));
    }
}

/// L1: whether two submissions collide is independent of their order.
pub proof fn l1_pair_collides_symmetric(ma: Manifest, mb: Manifest)
    ensures
        pair_collides(ma, mb) == pair_collides(mb, ma),
{
    if pair_collides(ma, mb) {
        let p = choose|p: int|
            #![auto] ma.contains_key(p) && mb.contains_key(p) && path_collides(ma[p], mb[p]);
        lemma_path_collides_symmetric(ma[p], mb[p]);
        assert(mb.contains_key(p) && ma.contains_key(p) && path_collides(mb[p], ma[p]));
    }
    if pair_collides(mb, ma) {
        let p = choose|p: int|
            #![auto] mb.contains_key(p) && ma.contains_key(p) && path_collides(mb[p], ma[p]);
        lemma_path_collides_symmetric(mb[p], ma[p]);
        assert(ma.contains_key(p) && mb.contains_key(p) && path_collides(ma[p], mb[p]));
    }
}

/// A sharpened collision is always an old collision.
proof fn lemma_collides_implies_old(ma: Manifest, mb: Manifest)
    ensures
        pair_collides(ma, mb) ==> old_pair_collides(ma, mb),
{
    if pair_collides(ma, mb) {
        let p = choose|p: int|
            #![auto] ma.contains_key(p) && mb.contains_key(p) && path_collides(ma[p], mb[p]);
        assert(ma.contains_key(p) && mb.contains_key(p) && shares_def(ma[p], mb[p]));
    }
}

/// L2: the sharpened rule admits every batch the old rule admitted.
pub proof fn l2_sharpening_monotone(s: Seq<Manifest>)
    requires
        old_admits(s),
    ensures
        admits(s),
{
    assert forall|i: int, j: int| 0 <= i < j < s.len() implies !pair_collides(
        #[trigger] s[i],
        #[trigger] s[j],
    ) by {
        lemma_collides_implies_old(s[i], s[j]);
    }
}

/// L3: in an admitted batch, any two submissions that share a definition on a
/// path have commuting line edits there (the I10 premise).
pub proof fn l3_admitted_pairs_commute(s: Seq<Manifest>, i: int, j: int, p: int)
    requires
        admits(s),
        0 <= i < s.len(),
        0 <= j < s.len(),
        i != j,
        s[i].contains_key(p),
        s[j].contains_key(p),
        shares_def(s[i][p], s[j][p]),
    ensures
        s[i][p].lines is Some,
        s[j][p].lines is Some,
        lines_separated(s[i][p].lines->Some_0, s[j][p].lines->Some_0),
        lines_commute(s[i][p].lines->Some_0, s[j][p].lines->Some_0),
{
    if i < j {
        assert(!pair_collides(s[i], s[j]));
        assert(!path_collides(s[i][p], s[j][p]));
    } else {
        assert(!pair_collides(s[j], s[i]));
        lemma_path_collides_symmetric(s[j][p], s[i][p]);
        assert(!path_collides(s[i][p], s[j][p]));
    }
    lemma_separated_commute(s[i][p].lines->Some_0, s[j][p].lines->Some_0);
}

/// Admission over ordered pairs equals admission over all distinct pairs.
proof fn lemma_admits_all_pairs(s: Seq<Manifest>, i: int, j: int)
    requires
        admits(s),
        0 <= i < s.len(),
        0 <= j < s.len(),
        i != j,
    ensures
        !pair_collides(s[i], s[j]),
{
    if j < i {
        assert(!pair_collides(s[j], s[i]));
        l1_pair_collides_symmetric(s[j], s[i]);
    }
}

/// `perm` is a permutation of `0..n`.
pub open spec fn is_permutation(perm: Seq<int>, n: int) -> bool {
    &&& perm.len() == n
    &&& forall|k: int| 0 <= k < n ==> 0 <= #[trigger] perm[k] < n
    &&& forall|a: int, b: int| 0 <= a < n && 0 <= b < n && a != b ==> #[trigger] perm[a] != #[trigger] perm[b]
}

/// L4: any reordering of an admitted batch is admitted.
pub proof fn l4_permutation_admitted(s: Seq<Manifest>, perm: Seq<int>)
    requires
        admits(s),
        is_permutation(perm, s.len() as int),
    ensures
        admits(Seq::new(s.len(), |k: int| s[perm[k]])),
{
    let t = Seq::new(s.len(), |k: int| s[perm[k]]);
    assert forall|a: int, b: int| 0 <= a < b < t.len() implies !pair_collides(
        #[trigger] t[a],
        #[trigger] t[b],
    ) by {
        assert(perm[a] != perm[b]);
        lemma_admits_all_pairs(s, perm[a], perm[b]);
    }
}

/// L5: without line information the sharpened rule is exactly the old rule.
pub proof fn l5_no_lines_is_definition_rule(s: Seq<Manifest>)
    requires
        no_lines(s),
    ensures
        admits(s) == old_admits(s),
{
    if admits(s) {
        assert forall|i: int, j: int| 0 <= i < j < s.len() implies !old_pair_collides(
            #[trigger] s[i],
            #[trigger] s[j],
        ) by {
            if old_pair_collides(s[i], s[j]) {
                let p = choose|p: int|
                    #![auto] s[i].contains_key(p) && s[j].contains_key(p) && shares_def(s[i][p], s[j][p]);
                assert(s[i][p].lines is None);
                assert(!line_disjoint(s[i][p], s[j][p]));
                assert(path_collides(s[i][p], s[j][p]));
                assert(pair_collides(s[i], s[j]));
            }
        }
    }
    if old_admits(s) {
        l2_sharpening_monotone(s);
    }
}

/// The view of a concrete hunk `(start, len)`.
pub open spec fn hview(h: (u64, u64)) -> Hunk {
    Hunk { start: h.0 as nat, len: h.1 as nat }
}

pub open spec fn pview(p: Seq<(u64, u64)>) -> Seq<Hunk> {
    p.map_values(|h: (u64, u64)| hview(h))
}

/// L6: the executable separation test (`hunks_separated` in `queue.rs`).
pub fn hunks_separated_exec(h: (u64, u64), k: (u64, u64)) -> (r: bool)
    ensures
        r == hunks_separated(hview(h), hview(k)),
{
    (h.0 as u128) + (h.1 as u128) < k.0 as u128 || (k.0 as u128) + (k.1 as u128) < h.0 as u128
}

/// L6: the executable batch line test (`line_overlap(..).is_none()`) equals
/// the spec.
pub fn lines_separated_exec(p: &Vec<(u64, u64)>, q: &Vec<(u64, u64)>) -> (r: bool)
    ensures
        r == lines_separated(pview(p@), pview(q@)),
{
    let mut i: usize = 0;
    while i < p.len()
        invariant
            0 <= i <= p.len(),
            forall|a: int, b: int|
                0 <= a < i && 0 <= b < q.len() ==> hunks_separated(
                    #[trigger] pview(p@)[a],
                    #[trigger] pview(q@)[b],
                ),
        decreases p.len() - i,
    {
        let mut j: usize = 0;
        while j < q.len()
            invariant
                0 <= i < p.len(),
                0 <= j <= q.len(),
                forall|a: int, b: int|
                    0 <= a < i && 0 <= b < q.len() ==> hunks_separated(
                        #[trigger] pview(p@)[a],
                        #[trigger] pview(q@)[b],
                    ),
                forall|b: int| 0 <= b < j ==> hunks_separated(pview(p@)[i as int], #[trigger] pview(q@)[b]),
            decreases q.len() - j,
        {
            if !hunks_separated_exec(p[i], q[j]) {
                assert(pview(p@)[i as int] == hview(p@[i as int]));
                assert(pview(q@)[j as int] == hview(q@[j as int]));
                assert(!hunks_separated(pview(p@)[i as int], pview(q@)[j as int]));
                return false;
            }
            assert(pview(p@)[i as int] == hview(p@[i as int]));
            assert(pview(q@)[j as int] == hview(q@[j as int]));
            j += 1;
        }
        i += 1;
    }
    true
}

fn main() {
}

} // verus!
