// Machine-checked model of general (length-changing) commutation: I5.
//
// This file is verified by the Verus binary (see `cargo xtask verus verify` and
// `verus/README.md`), NOT by plain `cargo`. Like the other models it lives in
// the top-level `verus/` directory, outside the cargo workspace.
//
// WHAT THIS IS. A machine-checked twin of the multi-hunk line layer in
// `crates/omoplata-algebra/src/{patch.rs,commute.rs}`:
//
//   * `Hunk`, `apply`              <-> `patch::Hunk`, `patch::apply`
//                                      (overlap, range and context checks)
//   * `delta_before`               <-> `Patch::delta_before`
//   * `rebase`                     <-> `commute::rebase` (including the clamp)
//   * `hunks_conflict`, `commute`  <-> `commute::hunks_conflict`, `commute::commute`
//
// and proves, for patches with ANY number of hunks and ANY line-count change:
//
//   * I5 (commutation soundness): if `commute(p, q)` returns the witness
//     `(p_rebased, q_rebased)` and both patches apply to `base`, then
//       apply(apply(base, p), q_rebased) == apply(apply(base, q), p_rebased)
//     and both applications succeed  -> proof fn `i5_commutation_sound`.
//     Both sides equal the single "merged" document that applies every hunk of
//     p and q to `base` in position order (`merged`), which is what
//     `commute::combine` is documented to return.
//   * I8 (admission, two outcomes): `commute` is the witness exactly when
//     every hunk pair is cleanly separable, and `Overlap` otherwise; it is
//     symmetric in its arguments  -> proof fn `i8_commute_symmetric`.
//
// This discharges the coordinate-rebase "diamond" that ADR-0003 left open; the
// length-preserving `i10_disjoint_commute` in `omoplata_algebra_model.rs` is
// the special case in which every delta is zero.
//
// WHAT THIS IS NOT. The shipping Rust is still not itself Verus-verified. The
// `disjoint_commutes_both_orders` proptest in
// `crates/omoplata-algebra/src/tests.rs` stays as the differential oracle that
// ties the shipping code to this model.
//
// No `assume`, `admit`, or `external_body` is used anywhere in this file.

use vstd::prelude::*;

verus! {

// A line is an opaque token; a document is a sequence of lines (see the note
// in `omoplata_algebra_model.rs` on why this abstraction is faithful).
type Doc = Seq<int>;

// ---- hunks and patches --------------------------------------------------

// `patch::Hunk`: at base line `start`, remove `remove`, insert `insert`.
pub struct Hunk {
    pub start: nat,
    pub remove: Seq<int>,
    pub insert: Seq<int>,
}

// A patch is its ordered hunk list (`Patch { hunks: Vec<Hunk> }`).
type Patch = Seq<Hunk>;

// End of the support interval [start, start + remove.len()).
pub open spec fn hend(h: Hunk) -> nat {
    h.start + h.remove.len()
}

// `Hunk::delta`: inserted minus removed.
pub open spec fn hdelta(h: Hunk) -> int {
    h.insert.len() - h.remove.len()
}

// ---- apply: production `patch::apply` -----------------------------------
// Walk the hunks from index `i` with the base cursor at `pos`. A hunk that
// starts before the cursor (overlap), runs past the end of the base (range),
// or whose `remove` does not match the base (context) is refused with `None`,
// exactly where production returns `Err`. Otherwise copy the untouched base
// lines before the hunk, emit `insert`, and continue after the support.
pub open spec fn apply_at(hs: Patch, i: int, b: Doc, pos: nat) -> Option<Doc>
    decreases hs.len() - i,
{
    if i < 0 || pos > b.len() {
        None
    } else if i >= hs.len() {
        Some(b.subrange(pos as int, b.len() as int))
    } else {
        let h = hs[i];
        if h.start < pos || hend(h) > b.len() || b.subrange(h.start as int, hend(h) as int)
            != h.remove {
            None
        } else {
            match apply_at(hs, i + 1, b, hend(h)) {
                Some(rest) => Some(b.subrange(pos as int, h.start as int) + h.insert + rest),
                None => None,
            }
        }
    }
}

pub open spec fn apply(hs: Patch, b: Doc) -> Option<Doc> {
    apply_at(hs, 0, b, 0)
}

// ---- delta_before and rebase: production `commute::rebase` --------------
// Sum of deltas of the first `n` hunks whose support ends at or before `x`.
pub open spec fn delta_upto(hs: Patch, n: int, x: nat) -> int
    decreases n,
{
    if n <= 0 {
        0
    } else {
        delta_upto(hs, n - 1, x) + if hend(hs[n - 1]) <= x {
            hdelta(hs[n - 1])
        } else {
            0
        }
    }
}

// `Patch::delta_before(pos)`: net delta of every hunk ending at or before pos.
pub open spec fn delta_before(hs: Patch, x: nat) -> int {
    delta_upto(hs, hs.len() as int, x)
}

// `(base_start as isize + shift).max(0) as usize`.
pub open spec fn clamp(v: int) -> nat {
    if v < 0 {
        0
    } else {
        v as nat
    }
}

// `commute::rebase(p, other)`: shift every hunk of `p` by `other`'s net delta
// accumulated strictly before it.
pub open spec fn rebase(p: Patch, other: Patch) -> Patch {
    Seq::new(
        p.len(),
        |k: int|
            Hunk {
                start: clamp(p[k].start + delta_before(other, p[k].start)),
                remove: p[k].remove,
                insert: p[k].insert,
            },
    )
}

// ---- commute: production `commute::commute` -----------------------------
// `hunks_conflict`: not cleanly ordered (overlap, or two insertions at the
// same base point).
pub open spec fn hunks_conflict(h: Hunk, k: Hunk) -> bool {
    (hend(h) <= k.start) == (hend(k) <= h.start)
}

// Tier 0: no hunk of p conflicts with any hunk of q.
pub open spec fn independent(p: Patch, q: Patch) -> bool {
    forall|a: int, c: int|
        0 <= a < p.len() && 0 <= c < q.len() ==> !#[trigger] hunks_conflict(p[a], q[c])
}

// `Commutation`: `Some((p_rebased, q_rebased))` is `Independent`, `None` is
// `Overlap`. There is no third outcome (I8).
pub open spec fn commute(p: Patch, q: Patch) -> Option<(Patch, Patch)> {
    if independent(p, q) {
        Some((rebase(p, q), rebase(q, p)))
    } else {
        None
    }
}

// ---- the merged document -----------------------------------------------
// Apply every hunk of p (from i) and q (from j) to the base in position
// order, taking p's hunk when it lies wholly before q's. This is the single
// "fully-merged document" that both application orders must produce.
pub open spec fn merged(p: Patch, i: int, q: Patch, j: int, b: Doc, pos: nat) -> Option<Doc>
    decreases (p.len() - i) + (q.len() - j),
{
    if i < 0 || j < 0 || i > p.len() || j > q.len() || pos > b.len() {
        None
    } else if i >= p.len() && j >= q.len() {
        Some(b.subrange(pos as int, b.len() as int))
    } else {
        let take_p = j >= q.len() || (i < p.len() && hend(p[i]) <= q[j].start);
        let h = if take_p {
            p[i]
        } else {
            q[j]
        };
        if h.start < pos || hend(h) > b.len() || b.subrange(h.start as int, hend(h) as int)
            != h.remove {
            None
        } else {
            let rest = if take_p {
                merged(p, i + 1, q, j, b, hend(h))
            } else {
                merged(p, i, q, j + 1, b, hend(h))
            };
            match rest {
                Some(r) => Some(b.subrange(pos as int, h.start as int) + h.insert + r),
                None => None,
            }
        }
    }
}

// Prefix sum of deltas.
pub open spec fn psum(hs: Patch, n: int) -> int
    decreases n,
{
    if n <= 0 {
        0
    } else {
        psum(hs, n - 1) + hdelta(hs[n - 1])
    }
}

// ---- lemmas -------------------------------------------------------------

// A patch that applies from (i, pos) is sorted, in range, and after `pos`.
proof fn lemma_apply_shape(hs: Patch, i: int, b: Doc, pos: nat)
    requires
        apply_at(hs, i, b, pos) is Some,
    ensures
        0 <= i,
        pos <= b.len(),
        forall|k: int| i <= k < hs.len() ==> pos <= #[trigger] hs[k].start,
        forall|k: int| i <= k < hs.len() ==> #[trigger] hend(hs[k]) <= b.len(),
        forall|k1: int, k2: int|
            i <= k1 < k2 < hs.len() ==> hend(#[trigger] hs[k1]) <= #[trigger] hs[k2].start,
    decreases hs.len() - i,
{
    if i < hs.len() {
        lemma_apply_shape(hs, i + 1, b, hend(hs[i]));
    }
}

// Every hunk ending at or before x contributes, none after: the delta equals
// the prefix sum up to the split point.
proof fn lemma_delta_split(hs: Patch, n: int, i: int, x: nat)
    requires
        0 <= i <= n <= hs.len(),
        forall|k: int| 0 <= k < i ==> #[trigger] hend(hs[k]) <= x,
        forall|k: int| i <= k < n ==> #[trigger] hend(hs[k]) > x,
    ensures
        delta_upto(hs, n, x) == psum(hs, i),
    decreases n,
{
    if n > i {
        lemma_delta_split(hs, n - 1, i, x);
    } else if n > 0 {
        lemma_delta_split(hs, n - 1, n - 1, x);
    }
}

// `merged` is symmetric when the patches are independent: at every step the
// non-conflict of the two head hunks makes exactly one of them "first".
proof fn lemma_merged_symmetric(p: Patch, i: int, q: Patch, j: int, b: Doc, pos: nat)
    requires
        independent(p, q),
    ensures
        merged(p, i, q, j, b, pos) == merged(q, j, p, i, b, pos),
    decreases (p.len() - i) + (q.len() - j),
{
    if i < 0 || j < 0 || i > p.len() || j > q.len() || pos > b.len() {
    } else if i >= p.len() && j >= q.len() {
    } else {
        if i < p.len() && j < q.len() {
            assert(!hunks_conflict(p[i], q[j]));
        }
        let take_p = j >= q.len() || (i < p.len() && hend(p[i]) <= q[j].start);
        if take_p {
            if hend(p[i]) <= b.len() {
                lemma_merged_symmetric(p, i + 1, q, j, b, hend(p[i]));
            }
        } else {
            if hend(q[j]) <= b.len() {
                lemma_merged_symmetric(p, i, q, j + 1, b, hend(q[j]));
            }
        }
    }
}

// The core diamond. Let `d` be any document whose suffix from `pd` is what is
// left of applying p from (i, pos), where `pd = pos + psum(p, i)` tracks how
// far p's already-applied hunks have shifted the coordinates. Then applying
// q's rebased hunks from (j, pd) on `d` yields the merged document from
// (i, j, pos), and that merged document exists.
proof fn lemma_rebased_is_merged(
    p: Patch,
    i: int,
    q: Patch,
    j: int,
    b: Doc,
    pos: nat,
    d: Doc,
    pd: nat,
)
    requires
        independent(p, q),
        0 <= i <= p.len(),
        0 <= j <= q.len(),
        apply_at(p, i, b, pos) is Some,
        apply_at(q, j, b, pos) is Some,
        forall|k: int| 0 <= k < i ==> #[trigger] hend(p[k]) <= pos,
        pd == pos + psum(p, i),
        pd <= d.len(),
        d.subrange(pd as int, d.len() as int) == apply_at(p, i, b, pos).unwrap(),
    ensures
        merged(p, i, q, j, b, pos) is Some,
        apply_at(rebase(q, p), j, d, pd) == merged(p, i, q, j, b, pos),
    decreases (p.len() - i) + (q.len() - j),
{
    let rq = rebase(q, p);
    lemma_apply_shape(p, i, b, pos);
    lemma_apply_shape(q, j, b, pos);
    let tp = apply_at(p, i, b, pos).unwrap();
    if i >= p.len() && j >= q.len() {
        assert(apply_at(rq, j, d, pd) == Some(d.subrange(pd as int, d.len() as int)));
    } else if j >= q.len() || (i < p.len() && hend(p[i]) <= q[j].start) {
        // p's hunk comes first: it is already applied in `d`; step over it.
        let h = p[i];
        let pe = hend(h);
        let rest_p = apply_at(p, i + 1, b, pe).unwrap();
        assert(tp == b.subrange(pos as int, h.start as int) + h.insert + rest_p);
        let pd2: nat = (pd + (h.start - pos) + h.insert.len()) as nat;
        assert(psum(p, i + 1) == psum(p, i) + hdelta(h));
        assert(pd2 == pe + psum(p, i + 1));
        let seg = b.subrange(pos as int, h.start as int) + h.insert;
        assert(tp.len() == seg.len() + rest_p.len());
        assert(pd2 <= d.len());
        assert(d.subrange(pd as int, pd2 as int) =~= seg) by {
            assert forall|t: int| #![trigger seg[t]] 0 <= t < seg.len() implies d.subrange(
                pd as int,
                pd2 as int,
            )[t] == seg[t] by {
                assert(d.subrange(pd as int, d.len() as int)[t] == tp[t]);
            }
        }
        assert(d.subrange(pd2 as int, d.len() as int) =~= rest_p) by {
            assert forall|t: int| #![trigger rest_p[t]] 0 <= t < rest_p.len() implies d.subrange(
                pd2 as int,
                d.len() as int,
            )[t] == rest_p[t] by {
                assert(d.subrange(pd as int, d.len() as int)[t + seg.len()] == tp[t + seg.len()]);
            }
        }
        if j < q.len() {
            lemma_apply_skip(q, j, b, pos, pe);
        }
        lemma_rebased_is_merged(p, i + 1, q, j, b, pe, d, pd2);
        let m2 = merged(p, i + 1, q, j, b, pe).unwrap();
        assert(merged(p, i, q, j, b, pos) == Some(seg + m2));
        // Now relate apply_at(rq, j, d, pd) to apply_at(rq, j, d, pd2).
        if j >= q.len() {
            assert(d.subrange(pd as int, d.len() as int) =~= d.subrange(pd as int, pd2 as int)
                + d.subrange(pd2 as int, d.len() as int));
        } else {
            let k = rq[j];
            // The IH result is Some, so the rebased hunk starts after pd2.
            assert(k.start >= pd2);
            let r2 = apply_at(rq, j + 1, d, hend(k));
            assert(d.subrange(pd as int, k.start as int) =~= d.subrange(pd as int, pd2 as int)
                + d.subrange(pd2 as int, k.start as int));
            assert(apply_at(rq, j, d, pd) == Some(
                d.subrange(pd as int, k.start as int) + k.insert + r2.unwrap(),
            ));
            assert(apply_at(rq, j, d, pd).unwrap() =~= seg + (d.subrange(
                pd2 as int,
                k.start as int,
            ) + k.insert + r2.unwrap()));
        }
    } else {
        // q's hunk comes first: it lies in the untouched gap before p's next
        // hunk, shifted by exactly psum(p, i).
        let h = q[j];
        let qe = hend(h);
        if i < p.len() {
            assert(!hunks_conflict(p[i], q[j]));
            assert(qe <= p[i].start);
            assert(hend(p[i]) > h.start);
            assert forall|k: int| i <= k < p.len() implies #[trigger] hend(p[k]) > h.start by {
                if k > i {
                    assert(hend(p[i]) <= p[k].start);
                }
            }
        }
        assert forall|k: int| 0 <= k < i implies #[trigger] hend(p[k]) <= h.start by {}
        lemma_delta_split(p, p.len() as int, i, h.start);
        let c = psum(p, i);
        let k = rq[j];
        assert(k.start == h.start + c);
        assert(hend(k) == qe + c);
        // `tp` agrees with the base on [pos, qe).
        assert forall|t: int| pos <= t < qe implies tp[t - pos] == b[t] by {
            if i < p.len() {
                let rest_p = apply_at(p, i + 1, b, hend(p[i])).unwrap();
                assert(tp == b.subrange(pos as int, p[i].start as int) + p[i].insert + rest_p);
            }
        }
        assert(tp.len() >= qe - pos) by {
            if i < p.len() {
                let rest_p = apply_at(p, i + 1, b, hend(p[i])).unwrap();
                assert(tp == b.subrange(pos as int, p[i].start as int) + p[i].insert + rest_p);
            }
        }
        assert(hend(k) <= d.len());
        assert forall|t: int| 0 <= t < qe - pd + c implies d[pd + t] == tp[t] by {
            assert(d.subrange(pd as int, d.len() as int)[t] == tp[t]);
        }
        assert(d.subrange(k.start as int, hend(k) as int) =~= k.remove) by {
            assert forall|t: int| #![trigger k.remove[t]] 0 <= t < k.remove.len() implies d.subrange(
                k.start as int,
                hend(k) as int,
            )[t] == k.remove[t] by {
                assert(d[pd + (h.start - pos) + t] == tp[h.start - pos + t]);
                assert(b.subrange(h.start as int, qe as int)[t] == b[h.start + t]);
            }
        }
        let pd2: nat = (qe + c) as nat;
        // Advance p's suffix past the gap [pos, qe).
        lemma_apply_skip(p, i, b, pos, qe);
        let tp2 = apply_at(p, i, b, qe).unwrap();
        assert(tp =~= b.subrange(pos as int, qe as int) + tp2);
        assert(d.subrange(pd2 as int, d.len() as int) =~= tp2) by {
            assert forall|t: int| #![trigger tp2[t]] 0 <= t < tp2.len() implies d.subrange(
                pd2 as int,
                d.len() as int,
            )[t] == tp2[t] by {
                assert(d.subrange(pd as int, d.len() as int)[t + (qe - pos)] == tp[t + (qe
                    - pos)]);
            }
        }
        assert forall|kk: int| 0 <= kk < i implies #[trigger] hend(p[kk]) <= qe by {}
        lemma_rebased_is_merged(p, i, q, j + 1, b, qe, d, pd2);
        let m2 = merged(p, i, q, j + 1, b, qe).unwrap();
        assert(d.subrange(pd as int, k.start as int) =~= b.subrange(pos as int, h.start as int))
            by {
            assert forall|t: int| 0 <= t < h.start - pos implies d.subrange(
                pd as int,
                k.start as int,
            )[t] == b.subrange(pos as int, h.start as int)[t] by {
                assert(d[pd + t] == tp[t]);
            }
        }
        assert(merged(p, i, q, j, b, pos) == Some(
            b.subrange(pos as int, h.start as int) + h.insert + m2,
        ));
    }
}

// Skipping untouched base lines: if no remaining hunk starts before `x`, then
// applying from `pos` is the base gap [pos, x) followed by applying from `x`.
proof fn lemma_apply_skip(hs: Patch, i: int, b: Doc, pos: nat, x: nat)
    requires
        apply_at(hs, i, b, pos) is Some,
        pos <= x <= b.len(),
        i < hs.len() ==> x <= hs[i].start,
    ensures
        apply_at(hs, i, b, x) is Some,
        apply_at(hs, i, b, pos).unwrap() =~= b.subrange(pos as int, x as int) + apply_at(
            hs,
            i,
            b,
            x,
        ).unwrap(),
{
    lemma_apply_shape(hs, i, b, pos);
    if i >= hs.len() {
    } else {
        let h = hs[i];
        let rest = apply_at(hs, i + 1, b, hend(h)).unwrap();
        assert(b.subrange(pos as int, h.start as int) =~= b.subrange(pos as int, x as int)
            + b.subrange(x as int, h.start as int));
    }
}

// ---- headline theorems --------------------------------------------------

// I8: `commute` has exactly two outcomes, decided by pairwise separability,
// and is symmetric (production `commute_is_symmetric`).
proof fn i8_commute_symmetric(p: Patch, q: Patch)
    ensures
        commute(p, q) is Some <==> commute(q, p) is Some,
        commute(p, q) is Some <==> independent(p, q),
{
    assert(independent(p, q) <==> independent(q, p)) by {
        if independent(p, q) {
            assert forall|a: int, c: int|
                0 <= a < q.len() && 0 <= c < p.len() implies !#[trigger] hunks_conflict(
                q[a],
                p[c],
            ) by {
                assert(!hunks_conflict(p[c], q[a]));
            }
        }
        if independent(q, p) {
            assert forall|a: int, c: int|
                0 <= a < p.len() && 0 <= c < q.len() implies !#[trigger] hunks_conflict(
                p[a],
                q[c],
            ) by {
                assert(!hunks_conflict(q[c], p[a]));
            }
        }
    }
}

// I5: general, length-changing commutation soundness. For any two patches
// that apply to `base` and that `commute` admits, both application orders
// succeed and produce the identical document — the merged document.
proof fn i5_commutation_sound(base: Doc, p: Patch, q: Patch)
    requires
        apply(p, base) is Some,
        apply(q, base) is Some,
        commute(p, q) is Some,
    ensures
        ({
            let (p_rebased, q_rebased) = commute(p, q).unwrap();
            let one = apply(q_rebased, apply(p, base).unwrap());
            let two = apply(p_rebased, apply(q, base).unwrap());
            &&& one is Some
            &&& two is Some
            &&& one == two
            &&& one == merged(p, 0, q, 0, base, 0)
        }),
{
    i8_commute_symmetric(p, q);
    let dp = apply(p, base).unwrap();
    let dq = apply(q, base).unwrap();
    assert(dp.subrange(0, dp.len() as int) =~= dp);
    assert(dq.subrange(0, dq.len() as int) =~= dq);
    lemma_rebased_is_merged(p, 0, q, 0, base, 0, dp, 0);
    lemma_rebased_is_merged(q, 0, p, 0, base, 0, dq, 0);
    lemma_merged_symmetric(p, 0, q, 0, base, 0);
}

// Non-vacuity: a concrete pair of length-changing patches meets every
// precondition of `i5_commutation_sound`, so the theorem is not vacuous.
// base = [1,2,3,4]; p replaces line 0 with three lines (+2); q deletes line 3
// (-1). The two hunks are separable, so `commute` admits them.
proof fn i5_nonvacuous() {
    let base = seq![1int, 2, 3, 4];
    let p = seq![Hunk { start: 0, remove: seq![1int], insert: seq![7int, 8, 9] }];
    let q = seq![Hunk { start: 3, remove: seq![4int], insert: Seq::<int>::empty() }];
    assert(base.subrange(0, 1) =~= seq![1int]);
    assert(base.subrange(3, 4) =~= seq![4int]);
    assert(apply_at(p, 1, base, 1) is Some);
    assert(apply(p, base) is Some);
    assert(apply_at(q, 1, base, 4) is Some);
    assert(apply(q, base) is Some);
    assert(!hunks_conflict(p[0], q[0]));
    assert(independent(p, q));
    assert(commute(p, q) is Some);
    i5_commutation_sound(base, p, q);
    assert(apply(p, base).unwrap() =~= seq![7int, 8, 9, 2, 3, 4]);
    // q rebased past p's +2 now deletes line 5 of [7,8,9,2,3,4].
    assert(delta_upto(p, 0, 3) == 0);
    assert(delta_before(p, 3) == 2);
    assert(rebase(q, p)[0].start == 5);
}

fn main() {
}

} // verus!
