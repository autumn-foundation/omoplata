// Machine-checked model of carried-conflict **resolution** (`omo resolve`,
// issue #33, ADR-0011).
//
// Verified by the Verus binary via `cargo xtask verus verify`, NOT by plain `cargo`
// (this directory is outside the cargo workspace on purpose; see README.md).
//
// WHAT THIS IS. A model of the splice that `omoplata_drivers::resolve::resolve_value`
// performs when a resolver accepts one carried conflict value (§5.4): the
// value, lines `[s, e)` of the document, is replaced by the chosen resolution
// `r`, and nothing else moves. Since ADR-0032 a value is stored as one typed
// line, so `e == s + 1` and its start-marker token stands for the whole value;
// text that looks like a marker is an ordinary token. The theorems hold for any
// block length, so they cover the older marker blocks too. The theorems are the
// invariants the resolve verb relies on to be safe to run against a landed
// (`reconciled/<queue>`) state:
//
//   * R1 (locality): every line before the block is unchanged at the same index,
//     and every line after it is unchanged, shifted by exactly
//     `|r| - (e - s)`.                                  -> `r1_locality`
//   * R2 (exactly one value removed): if the block holds exactly one start
//     marker and the resolution holds none, the resolved document carries
//     exactly one fewer value — the other values are untouched.
//                                                       -> `r2_one_value_removed`
//   * R3 (taking a side is a resolution): a well-formed block's left/right
//     sides contain no start marker, so `take left` / `take right` satisfy
//     R2's precondition.                                -> `r3_sides_are_marker_free`
//   * R4 (no accidental deletion): the executable guard admits an empty
//     resolution only when the caller explicitly allows it.
//                                                       -> `accept_resolution`
//
// Lines are opaque integer tokens (`Seq<int>`), as in the algebra model; the
// marker lines are three distinguished tokens. Line content is invisible to
// the splice, so this abstraction is faithful.
//
// WHAT THIS IS NOT. The shipping `resolve_value` is not itself verified; it is
// guarded by unit tests in `crates/omoplata-drivers/src/tests.rs` that check
// R1-R4 on concrete documents (including whole-definition and line-granular
// value shapes). This module is its machine-checked twin.
//
// No `assume`, `admit`, or `external_body` is used anywhere in this file.

// The marker tokens read best as constants; Verus lowers them to functions.
#![allow(non_snake_case)]

use vstd::prelude::*;

verus! {

type Doc = Seq<int>;

// The three marker tokens: `<<<<<<<`, `=======`, `>>>>>>>`.
spec const START: int = -1;
spec const SEP: int = -2;
spec const END: int = -3;

spec fn is_marker(t: int) -> bool {
    t == START || t == SEP || t == END
}

/// Replace lines `[s, e)` of `doc` with `r`.
spec fn splice(doc: Doc, s: int, e: int, r: Seq<int>) -> Doc
    recommends
        0 <= s <= e <= doc.len(),
{
    doc.subrange(0, s) + r + doc.subrange(e, doc.len() as int)
}

/// How many start markers (= carried values) a sequence holds.
spec fn starts(d: Seq<int>) -> nat
    decreases d.len(),
{
    if d.len() == 0 {
        0
    } else {
        (if d[0] == START { 1nat } else { 0nat }) + starts(d.subrange(1, d.len() as int))
    }
}

/// A well-formed value block occupying `[s, e)` with its separator at `m`:
/// `START left.. SEP right.. END`, and no marker inside either side.
spec fn well_formed_block(doc: Doc, s: int, m: int, e: int) -> bool {
    &&& 0 <= s < m < e - 1
    &&& e <= doc.len()
    &&& doc[s] == START
    &&& doc[m] == SEP
    &&& doc[e - 1] == END
    &&& forall|k: int| s < k < e - 1 && k != m ==> !is_marker(#[trigger] doc[k])
}

spec fn left_side(doc: Doc, s: int, m: int) -> Seq<int> {
    doc.subrange(s + 1, m)
}

spec fn right_side(doc: Doc, m: int, e: int) -> Seq<int> {
    doc.subrange(m + 1, e - 1)
}

// ---- starts() is additive over concatenation -----------------------------

proof fn starts_concat(a: Seq<int>, b: Seq<int>)
    ensures
        starts(a + b) == starts(a) + starts(b),
    decreases a.len(),
{
    if a.len() == 0 {
        assert(a + b =~= b);
    } else {
        let ab = a + b;
        assert(ab[0] == a[0]);
        assert(ab.subrange(1, ab.len() as int) =~= a.subrange(1, a.len() as int) + b);
        starts_concat(a.subrange(1, a.len() as int), b);
    }
}

/// A sequence with no START token at any index counts zero values.
proof fn starts_zero(d: Seq<int>)
    requires
        forall|k: int| 0 <= k < d.len() ==> #[trigger] d[k] != START,
    ensures
        starts(d) == 0,
    decreases d.len(),
{
    if d.len() > 0 {
        let tail = d.subrange(1, d.len() as int);
        assert forall|k: int| 0 <= k < tail.len() implies #[trigger] tail[k] != START by {
            assert(tail[k] == d[k + 1]);
        }
        starts_zero(tail);
    }
}

proof fn subrange_split(d: Seq<int>, i: int, j: int, k: int)
    requires
        0 <= i <= j <= k <= d.len(),
    ensures
        d.subrange(i, k) =~= d.subrange(i, j) + d.subrange(j, k),
{
}

// ---- R1: locality ---------------------------------------------------------

/// R1: the splice touches only `[s, e)`. Lines before the block keep their
/// index; lines after it keep their content, shifted by `|r| - (e - s)`.
proof fn r1_locality(doc: Doc, s: int, e: int, r: Seq<int>)
    requires
        0 <= s <= e <= doc.len(),
    ensures
        splice(doc, s, e, r).len() == doc.len() - (e - s) + r.len(),
        forall|k: int| 0 <= k < s ==> #[trigger] splice(doc, s, e, r)[k] == doc[k],
        forall|k: int|
            e <= k < doc.len() ==> splice(doc, s, e, r)[k + r.len() - (e - s)] == #[trigger] doc[k],
        forall|k: int| 0 <= k < r.len() ==> splice(doc, s, e, r)[s + k] == #[trigger] r[k],
{
    let out = splice(doc, s, e, r);
    assert forall|k: int| e <= k < doc.len() implies out[k + r.len() - (e - s)] == #[trigger] doc[k] by {
        let idx = k + r.len() - (e - s);
        assert(idx >= s + r.len());
        assert(out[idx] == doc.subrange(e, doc.len() as int)[idx - s - r.len()]);
    }
}

// ---- R2: exactly one value removed ------------------------------------------

/// R2: resolving a block that holds exactly one start marker with a
/// marker-free resolution removes exactly one carried value; every other
/// value (before or after the block) survives.
proof fn r2_one_value_removed(doc: Doc, s: int, e: int, r: Seq<int>)
    requires
        0 <= s <= e <= doc.len(),
        starts(doc.subrange(s, e)) == 1,
        starts(r) == 0,
    ensures
        starts(splice(doc, s, e, r)) + 1 == starts(doc),
{
    let pre = doc.subrange(0, s);
    let blk = doc.subrange(s, e);
    let post = doc.subrange(e, doc.len() as int);
    subrange_split(doc, 0, s, doc.len() as int);
    subrange_split(doc, s, e, doc.len() as int);
    assert(doc =~= doc.subrange(0, doc.len() as int));
    starts_concat(pre, doc.subrange(s, doc.len() as int));
    starts_concat(blk, post);
    starts_concat(pre, r);
    starts_concat(pre + r, post);
}

// ---- R3: a well-formed block's sides are resolutions --------------------------

/// R3: a well-formed block counts exactly one value, and both of its sides are
/// marker-free — so `take left` and `take right` each satisfy R2.
proof fn r3_sides_are_marker_free(doc: Doc, s: int, m: int, e: int)
    requires
        well_formed_block(doc, s, m, e),
    ensures
        starts(doc.subrange(s, e)) == 1,
        starts(left_side(doc, s, m)) == 0,
        starts(right_side(doc, m, e)) == 0,
{
    let l = left_side(doc, s, m);
    let rt = right_side(doc, m, e);
    assert forall|k: int| 0 <= k < l.len() implies #[trigger] l[k] != START by {
        assert(l[k] == doc[s + 1 + k]);
    }
    assert forall|k: int| 0 <= k < rt.len() implies #[trigger] rt[k] != START by {
        assert(rt[k] == doc[m + 1 + k]);
    }
    starts_zero(l);
    starts_zero(rt);

    // The block's tail after its START holds no START either.
    let blk = doc.subrange(s, e);
    let tail = blk.subrange(1, blk.len() as int);
    assert forall|k: int| 0 <= k < tail.len() implies #[trigger] tail[k] != START by {
        assert(tail[k] == doc[s + 1 + k]);
        assert(s < s + 1 + k <= e - 1);
    }
    starts_zero(tail);
    assert(blk[0] == START);
}

/// Taking either side of a well-formed block resolves exactly that one value.
proof fn take_side_removes_one(doc: Doc, s: int, m: int, e: int, take_left: bool)
    requires
        well_formed_block(doc, s, m, e),
    ensures
        starts(splice(doc, s, e, if take_left { left_side(doc, s, m) } else { right_side(doc, m, e) })) + 1
            == starts(doc),
{
    r3_sides_are_marker_free(doc, s, m, e);
    let r = if take_left { left_side(doc, s, m) } else { right_side(doc, m, e) };
    r2_one_value_removed(doc, s, e, r);
}

// ---- R4: the no-accidental-deletion guard (executable) ------------------------

/// R4: accept a resolution only if it is non-empty, or the caller explicitly
/// allowed deleting the value outright. Mirrors the guard in
/// `omoplata_drivers::rust::resolve_value`.
fn accept_resolution(len: usize, allow_empty: bool) -> (ok: bool)
    ensures
        ok <==> (len > 0 || allow_empty),
{
    len > 0 || allow_empty
}

fn main() {
}

} // verus!
