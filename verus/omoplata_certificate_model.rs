// Machine-checked model of **merge-certificate admission** — the kernel rule
// every driver merge passes before it reaches a document or a trunk
// (`omoplata_algebra::certificate`, ADR-0013).
//
// Verified by the Verus binary via `cargo xtask verus verify`, NOT by plain `cargo`
// (this directory is outside the cargo workspace on purpose; see README.md).
//
// WHAT THIS IS. A model of `unit_admissible`, the per-unit rule the kernel
// applies to a proposer's certificate, and of a certificate level as a
// sequence of units whose texts concatenate to each side (conservation) and
// to the merged result. Texts are token sequences (`Seq<int>`); a unit absent
// on a side is `None`. The line kernel's own merge of a unit edited on both
// sides is an uninterpreted function `kmerge`: nothing here depends on how it
// merges, only on *when* the rule consults it.
//
//   * C1 (a one-sided change is never lost): if the right side left a unit as
//     it was in the base, an admitted unit's merged text is exactly the
//     left's (edit, addition, or deletion), and symmetrically.
//                                                     -> `c1_one_sided_kept`
//   * C2 (no invention): an admitted unit's merged text is the left's, the
//     right's, or — only when the unit is present on all three sides and both
//     sides changed it — the line kernel's own merge.  -> `c2_no_invention`
//   * C3 (symmetry): the rule does not depend on which side is called left,
//     provided the line kernel is symmetric.         -> `c3_symmetric`
//   * C4 (whole-level one-sided change): over a whole certificate level, if
//     every unit is admitted and the right side left every unit as in the
//     base, the merged text is exactly the left side's text — the doc-comment
//     and attribute losses fixed with this model are impossible.
//                                                     -> `c4_level_keeps_left`
//   * C5 (aligned cut keeps both sides): over a whole level in which no unit
//     is changed on both sides — the shape `align_certificate` gives a
//     Mergiraf proposal outside its joint units — the merged text is exactly
//     every unit's changed version, in order. Two insertions at one anchor
//     (one per side) both reach the result and nothing else does.
//                                                     -> `c5_level_keeps_each_change`
//                                                        `c5_twin_insertions`
//
// WHAT THIS IS NOT. The shipping `verify_certificate` also checks that each
// side's units reassemble its exact text (conservation), that emitted units
// keep every side's order, and that the merged units equal the proposal. Those
// are string equalities the Rust code checks directly; this model takes a
// level in its normalized form (units listed in every side's order) and proves
// what the per-unit rule buys on top of them. The shipping code is guarded by
// unit and property tests in `crates/omoplata-algebra/src/certificate.rs` and
// `crates/omoplata-drivers/src/tests.rs`.
//
// No `assume`, `admit`, or `external_body` is used anywhere in this file.

use vstd::prelude::*;

verus! {

type Text = Seq<int>;

/// The line kernel's merge of a unit both sides edited (uninterpreted).
uninterp spec fn kmerge(b: Text, l: Text, r: Text) -> Option<Text>;

/// The per-unit admission rule (`certificate::unit_admissible`).
spec fn admissible(b: Option<Text>, l: Option<Text>, r: Option<Text>, m: Option<Text>) -> bool {
    if l == r {
        m == l
    } else if l == b {
        m == r
    } else if r == b {
        m == l
    } else {
        &&& b.is_some()
        &&& l.is_some()
        &&& r.is_some()
        &&& m.is_some()
        &&& kmerge(b.unwrap(), l.unwrap(), r.unwrap()) == m
    }
}

/// C1: a one-sided change is never lost.
proof fn c1_one_sided_kept(b: Option<Text>, l: Option<Text>, r: Option<Text>, m: Option<Text>)
    requires
        admissible(b, l, r, m),
    ensures
        r == b ==> m == l,
        l == b ==> m == r,
{
}

/// C2: an admitted result is one side's text, or the kernel's own merge of a
/// unit present everywhere and changed on both sides.
proof fn c2_no_invention(b: Option<Text>, l: Option<Text>, r: Option<Text>, m: Option<Text>)
    requires
        admissible(b, l, r, m),
    ensures
        m == l || m == r || (b.is_some() && l.is_some() && r.is_some() && l != b && r != b && l
            != r && m == kmerge(b.unwrap(), l.unwrap(), r.unwrap())),
{
}

/// C3: swapping the sides does not change admissibility, given a symmetric
/// line kernel.
proof fn c3_symmetric(b: Option<Text>, l: Option<Text>, r: Option<Text>, m: Option<Text>)
    requires
        b.is_some() && l.is_some() && r.is_some() ==> kmerge(b.unwrap(), l.unwrap(), r.unwrap())
            == kmerge(b.unwrap(), r.unwrap(), l.unwrap()),
    ensures
        admissible(b, l, r, m) == admissible(b, r, l, m),
{
}

/// One unit of a certificate level.
struct Unit {
    b: Option<Text>,
    l: Option<Text>,
    r: Option<Text>,
    m: Option<Text>,
}

/// An absent unit contributes nothing to a side's text.
spec fn text_of(o: Option<Text>) -> Text {
    match o {
        Some(t) => t,
        None => Seq::empty(),
    }
}

/// The left side's text: its units, in order.
spec fn left_text(us: Seq<Unit>) -> Text
    decreases us.len(),
{
    if us.len() == 0 {
        Seq::empty()
    } else {
        text_of(us[0].l) + left_text(us.subrange(1, us.len() as int))
    }
}

/// The merged text: every unit's merged text, in order.
spec fn merged_text(us: Seq<Unit>) -> Text
    decreases us.len(),
{
    if us.len() == 0 {
        Seq::empty()
    } else {
        text_of(us[0].m) + merged_text(us.subrange(1, us.len() as int))
    }
}

/// C4: if every unit is admitted and the right side changed none of them, the
/// merged text is exactly the left's.
proof fn c4_level_keeps_left(us: Seq<Unit>)
    requires
        forall|i: int| 0 <= i < us.len() ==> admissible(#[trigger] us[i].b, us[i].l, us[i].r, us[i].m),
        forall|i: int| 0 <= i < us.len() ==> #[trigger] us[i].r == us[i].b,
    ensures
        merged_text(us) == left_text(us),
    decreases us.len(),
{
    if us.len() > 0 {
        let rest = us.subrange(1, us.len() as int);
        c1_one_sided_kept(us[0].b, us[0].l, us[0].r, us[0].m);
        assert forall|i: int| 0 <= i < rest.len() implies admissible(
            #[trigger] rest[i].b,
            rest[i].l,
            rest[i].r,
            rest[i].m,
        ) by {
            assert(rest[i] == us[i + 1]);
        }
        assert forall|i: int| 0 <= i < rest.len() implies #[trigger] rest[i].r == rest[i].b by {
            assert(rest[i] == us[i + 1]);
        }
        c4_level_keeps_left(rest);
    }
}

/// The version of a unit that a change on at most one side leaves: the side
/// that differs from the base, or the base when neither does.
spec fn changed_text(u: Unit) -> Text {
    if u.r == u.b {
        text_of(u.l)
    } else {
        text_of(u.r)
    }
}

/// Every unit's changed version, in order.
spec fn changed_level(us: Seq<Unit>) -> Text
    decreases us.len(),
{
    if us.len() == 0 {
        Seq::empty()
    } else {
        changed_text(us[0]) + changed_level(us.subrange(1, us.len() as int))
    }
}

/// C5: if every unit is admitted and changed on at most one side, the merged
/// text is every unit's changed version, in order.
proof fn c5_level_keeps_each_change(us: Seq<Unit>)
    requires
        forall|i: int| 0 <= i < us.len() ==> admissible(#[trigger] us[i].b, us[i].l, us[i].r, us[i].m),
        forall|i: int| 0 <= i < us.len() ==> #[trigger] us[i].l == us[i].b || us[i].r == us[i].b,
    ensures
        merged_text(us) == changed_level(us),
    decreases us.len(),
{
    if us.len() > 0 {
        let rest = us.subrange(1, us.len() as int);
        c1_one_sided_kept(us[0].b, us[0].l, us[0].r, us[0].m);
        assert forall|i: int| 0 <= i < rest.len() implies admissible(
            #[trigger] rest[i].b,
            rest[i].l,
            rest[i].r,
            rest[i].m,
        ) by {
            assert(rest[i] == us[i + 1]);
        }
        assert forall|i: int| 0 <= i < rest.len() implies #[trigger] rest[i].l == rest[i].b
            || rest[i].r == rest[i].b by {
            assert(rest[i] == us[i + 1]);
        }
        c5_level_keeps_each_change(rest);
    }
}

/// C5, the case `align_certificate` exists for: a left-only insertion and a
/// right-only insertion at one anchor, admitted as two units in either order,
/// put exactly both insertions into the result in that order.
proof fn c5_twin_insertions(x: Text, y: Text, mx: Option<Text>, my: Option<Text>)
    requires
        admissible(None, Some(x), None, mx),
        admissible(None, None, Some(y), my),
    ensures
        mx == Some(x),
        my == Some(y),
        merged_text(seq![Unit { b: None, l: Some(x), r: None, m: mx },
            Unit { b: None, l: None, r: Some(y), m: my }]) == x + y,
        merged_text(seq![Unit { b: None, l: None, r: Some(y), m: my },
            Unit { b: None, l: Some(x), r: None, m: mx }]) == y + x,
{
    let u = Unit { b: None, l: Some(x), r: None, m: mx };
    let v = Unit { b: None, l: None, r: Some(y), m: my };
    let xy = seq![u, v];
    let yx = seq![v, u];
    // Unfold `merged_text` over the two two-unit levels.
    assert(xy.subrange(1, 2) =~= seq![v]);
    assert(yx.subrange(1, 2) =~= seq![u]);
    assert(seq![v].subrange(1, 1) =~= Seq::<Unit>::empty());
    assert(seq![u].subrange(1, 1) =~= Seq::<Unit>::empty());
    assert(merged_text(Seq::<Unit>::empty()) =~= Seq::<int>::empty());
    assert(merged_text(seq![v]) =~= text_of(v.m) + merged_text(Seq::<Unit>::empty()));
    assert(merged_text(seq![u]) =~= text_of(u.m) + merged_text(Seq::<Unit>::empty()));
    assert(merged_text(seq![v]) =~= y);
    assert(merged_text(seq![u]) =~= x);
    assert(merged_text(xy) =~= text_of(u.m) + merged_text(seq![v]));
    assert(merged_text(yx) =~= text_of(v.m) + merged_text(seq![u]));
}

fn main() {
}

} // verus!
