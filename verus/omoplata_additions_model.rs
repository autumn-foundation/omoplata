// Machine-checked model of how the Markdown driver keeps what two sides added at
// one place (ADR-0040).
//
// This file is verified by the Verus binary (see `cargo xtask verus verify`), NOT by
// plain `cargo`; like the other models it lives outside the cargo workspace.
//
// Both sides add named entries (table rows, list items, sections) at one place.
// `keep` walks the two runs: an entry only one side has is taken, one that both
// have next with the same content is taken once, and anything else refuses the
// merge. The kernel's certificate (C1-C5) already checks that every entry is
// placed. What it does not know is that two entries can be two versions of one:
//
//   MD1  each side's entries are all in the result, in that side's order, and
//        nothing else is -> `md1_*`
//   MD2  no name is in the result twice, and a name that the sides gave to
//        different content always refuses -> `md2_*`
//   MD3  swapping the sides gives the same entries, if neither order refuses
//        -> `md3_*`
//
// Names and contents are opaque ints. `first` stands for the order of a sorted
// table and can be any function. The shipping function (`keep_both` in
// `crates/omoplata-drivers/src/markdown/entries.rs`) is not itself verified; the
// property tests in `crates/omoplata-drivers/src/markdown/tests.rs` run it.
// No `assume`, `admit`, or `external_body` appears in this file.

use vstd::prelude::*;

verus! {

pub struct Entry {
    pub name: int,
    pub content: int,
}

pub type Order = spec_fn(Entry, Entry) -> bool;

pub open spec fn named(s: Seq<Entry>, name: int) -> bool {
    exists|i: int| 0 <= i < s.len() && #[trigger] s[i].name == name
}

/// `keep_both` checks this first, and refuses without it.
pub open spec fn unique(s: Seq<Entry>) -> bool {
    forall|i: int, j: int|
        0 <= i < s.len() && 0 <= j < s.len() && #[trigger] s[i].name == #[trigger] s[j].name
            ==> i == j
}

/// The merge from entry `i` of the left and `j` of the right on.
pub open spec fn keep(l: Seq<Entry>, r: Seq<Entry>, first: Order, i: int, j: int) -> Option<
    Seq<Entry>,
>
    decreases l.len() - i + r.len() - j,
    when 0 <= i <= l.len() && 0 <= j <= r.len()
{
    let left_only = i < l.len() && !named(r, l[i].name);
    let right_only = j < r.len() && !named(l, r[j].name);
    if i == l.len() && j == r.len() {
        Some(Seq::empty())
    } else if left_only && !(right_only && !first(l[i], r[j])) {
        match keep(l, r, first, i + 1, j) {
            Some(rest) => Some(seq![l[i]] + rest),
            None => None,
        }
    } else if right_only {
        match keep(l, r, first, i, j + 1) {
            Some(rest) => Some(seq![r[j]] + rest),
            None => None,
        }
    } else if i < l.len() && j < r.len() && l[i] == r[j] {
        match keep(l, r, first, i + 1, j + 1) {
            Some(rest) => Some(seq![l[i]] + rest),
            None => None,
        }
    } else {
        None
    }
}

/// The entries of `s` whose names `side` has.
pub open spec fn of_side(s: Seq<Entry>, side: Seq<Entry>) -> Seq<Entry>
    decreases s.len(),
{
    if s.len() == 0 {
        s
    } else if named(side, s[0].name) {
        seq![s[0]] + of_side(s.drop_first(), side)
    } else {
        of_side(s.drop_first(), side)
    }
}

proof fn of_side_step(e: Entry, rest: Seq<Entry>, side: Seq<Entry>)
    ensures
        of_side(seq![e] + rest, side) == if named(side, e.name) {
            seq![e] + of_side(rest, side)
        } else {
            of_side(rest, side)
        },
{
    let s = seq![e] + rest;
    assert(s.drop_first() =~= rest);
    assert(s[0] == e);
}

proof fn keeps_from(l: Seq<Entry>, r: Seq<Entry>, first: Order, i: int, j: int)
    requires
        0 <= i <= l.len(),
        0 <= j <= r.len(),
        keep(l, r, first, i, j) is Some,
    ensures
        of_side(keep(l, r, first, i, j).unwrap(), l) == l.skip(i),
        of_side(keep(l, r, first, i, j).unwrap(), r) == r.skip(j),
        forall|k: int|
            0 <= k < keep(l, r, first, i, j).unwrap().len() ==> named(
                l,
                (#[trigger] keep(l, r, first, i, j).unwrap()[k]).name,
            ) || named(r, keep(l, r, first, i, j).unwrap()[k].name),
    decreases l.len() - i + r.len() - j,
{
    let s = keep(l, r, first, i, j).unwrap();
    let left_only = i < l.len() && !named(r, l[i].name);
    let right_only = j < r.len() && !named(l, r[j].name);
    if i < l.len() {
        assert(named(l, l[i].name));
        assert(l.skip(i) =~= seq![l[i]] + l.skip(i + 1));
    }
    if j < r.len() {
        assert(named(r, r[j].name));
        assert(r.skip(j) =~= seq![r[j]] + r.skip(j + 1));
    }
    if i == l.len() && j == r.len() {
        assert(l.skip(i) =~= Seq::empty());
        assert(r.skip(j) =~= Seq::empty());
    } else {
        let (a, b, e) = if left_only && !(right_only && !first(l[i], r[j])) {
            (i + 1, j, l[i])
        } else if right_only {
            (i, j + 1, r[j])
        } else {
            (i + 1, j + 1, l[i])
        };
        keeps_from(l, r, first, a, b);
        let rest = keep(l, r, first, a, b).unwrap();
        assert(s == seq![e] + rest);
        of_side_step(e, rest, l);
        of_side_step(e, rest, r);
        assert forall|k: int| 0 <= k < s.len() implies named(l, (#[trigger] s[k]).name) || named(
            r,
            s[k].name,
        ) by {
            if k > 0 {
                assert(s[k] == rest[k - 1]);
            }
        }
    }
}

/// MD1: what one side added is in the result whole and in order, and every entry
/// of the result is from a side.
pub proof fn md1_additions_survive(l: Seq<Entry>, r: Seq<Entry>, first: Order)
    requires
        keep(l, r, first, 0, 0) is Some,
    ensures
        of_side(keep(l, r, first, 0, 0).unwrap(), l) == l,
        of_side(keep(l, r, first, 0, 0).unwrap(), r) == r,
        forall|k: int|
            0 <= k < keep(l, r, first, 0, 0).unwrap().len() ==> l.contains(
                #[trigger] keep(l, r, first, 0, 0).unwrap()[k],
            ) || r.contains(keep(l, r, first, 0, 0).unwrap()[k]),
{
    keeps_from(l, r, first, 0, 0);
    assert(l.skip(0) =~= l);
    assert(r.skip(0) =~= r);
    let s = keep(l, r, first, 0, 0).unwrap();
    assert forall|k: int| 0 <= k < s.len() implies l.contains(#[trigger] s[k]) || r.contains(
        s[k],
    ) by {
        if named(l, s[k].name) {
            of_side_has(s, l, k);
        } else {
            of_side_has(s, r, k);
        }
    }
}

proof fn of_side_has(s: Seq<Entry>, side: Seq<Entry>, k: int)
    requires
        0 <= k < s.len(),
        named(side, s[k].name),
    ensures
        of_side(s, side).contains(s[k]),
    decreases s.len(),
{
    let tail = of_side(s.drop_first(), side);
    if k == 0 {
        assert(of_side(s, side)[0] == s[0]);
    } else {
        of_side_has(s.drop_first(), side, k - 1);
        let at = choose|at: int| 0 <= at < tail.len() && tail[at] == s[k];
        if named(side, s[0].name) {
            assert(of_side(s, side)[at + 1] == s[k]);
        } else {
            assert(of_side(s, side)[at] == s[k]);
        }
    }
}

/// An entry of `of_side` is an entry of `s`.
proof fn of_side_from(s: Seq<Entry>, side: Seq<Entry>, at: int) -> (k: int)
    requires
        0 <= at < of_side(s, side).len(),
    ensures
        0 <= k < s.len(),
        s[k] == of_side(s, side)[at],
    decreases s.len(),
{
    if named(side, s[0].name) {
        if at == 0 {
            0
        } else {
            of_side_from(s.drop_first(), side, at - 1) + 1
        }
    } else {
        of_side_from(s.drop_first(), side, at) + 1
    }
}

/// Two places in `s` with a name of `side` are two places in `of_side`.
proof fn of_side_twice(s: Seq<Entry>, side: Seq<Entry>, a: int, b: int) -> (at: (int, int))
    requires
        0 <= a < b < s.len(),
        named(side, s[a].name),
        named(side, s[b].name),
    ensures
        0 <= at.0 < at.1 < of_side(s, side).len(),
        of_side(s, side)[at.0] == s[a],
        of_side(s, side)[at.1] == s[b],
    decreases s.len(),
{
    let shift: int = if named(side, s[0].name) { 1 } else { 0 };
    if a == 0 {
        of_side_has(s.drop_first(), side, b - 1);
        let tail = of_side(s.drop_first(), side);
        let at = choose|at: int| 0 <= at < tail.len() && tail[at] == s[b];
        (0, at + 1)
    } else {
        let (x, y) = of_side_twice(s.drop_first(), side, a - 1, b - 1);
        (x + shift, y + shift)
    }
}

/// MD2: a name is in the result once.
pub proof fn md2_no_name_twice(l: Seq<Entry>, r: Seq<Entry>, first: Order)
    requires
        unique(l),
        unique(r),
        keep(l, r, first, 0, 0) is Some,
    ensures
        unique(keep(l, r, first, 0, 0).unwrap()),
{
    let s = keep(l, r, first, 0, 0).unwrap();
    md1_additions_survive(l, r, first);
    assert forall|a: int, b: int|
        0 <= a < s.len() && 0 <= b < s.len() && #[trigger] s[a].name
            == #[trigger] s[b].name implies a == b by {
        if a != b {
            let (x, y) = if a < b { (a, b) } else { (b, a) };
            keeps_from(l, r, first, 0, 0);
            let side = if named(l, s[x].name) { l } else { r };
            assert(named(side, s[x].name));
            assert(named(side, s[y].name));
            let (p, q) = of_side_twice(s, side, x, y);
            assert(side[p].name == side[q].name);
        }
    }
}

/// MD2: one name for two contents refuses the merge.
pub proof fn md2_two_versions_refuse(l: Seq<Entry>, r: Seq<Entry>, first: Order, i: int, j: int)
    requires
        unique(l),
        unique(r),
        0 <= i < l.len(),
        0 <= j < r.len(),
        l[i].name == r[j].name,
        l[i].content != r[j].content,
    ensures
        keep(l, r, first, 0, 0) is None,
{
    if keep(l, r, first, 0, 0) is Some {
        let s = keep(l, r, first, 0, 0).unwrap();
        md1_additions_survive(l, r, first);
        md2_no_name_twice(l, r, first);
        let a = of_side_from(s, l, i);
        let b = of_side_from(s, r, j);
        assert(s[a].name == s[b].name);
        assert(false);
    }
}

/// MD3: which side is called left changes the order at most.
pub proof fn md3_same_entries_either_way(l: Seq<Entry>, r: Seq<Entry>, f: Order, g: Order, e: Entry)
    requires
        keep(l, r, f, 0, 0) is Some,
        keep(r, l, g, 0, 0) is Some,
    ensures
        keep(l, r, f, 0, 0).unwrap().contains(e) == keep(r, l, g, 0, 0).unwrap().contains(e),
{
    contains_both(l, r, f, e);
    contains_both(r, l, g, e);
}

proof fn contains_both(l: Seq<Entry>, r: Seq<Entry>, f: Order, e: Entry)
    requires
        keep(l, r, f, 0, 0) is Some,
    ensures
        keep(l, r, f, 0, 0).unwrap().contains(e) == (l.contains(e) || r.contains(e)),
{
    let s = keep(l, r, f, 0, 0).unwrap();
    md1_additions_survive(l, r, f);
    if l.contains(e) {
        let at = choose|at: int| 0 <= at < l.len() && l[at] == e;
        let k = of_side_from(s, l, at);
        assert(s[k] == e);
    }
    if r.contains(e) {
        let at = choose|at: int| 0 <= at < r.len() && r[at] == e;
        let k = of_side_from(s, r, at);
        assert(s[k] == e);
    }
}

/// The rule is not empty: two different additions merge.
pub proof fn two_additions_merge(first: Order)
    ensures
        ({
            let (a, b) = (Entry { name: 1, content: 1 }, Entry { name: 2, content: 2 });
            keep(seq![a], seq![b], first, 0, 0) is Some
        }),
{
    let (a, b) = (Entry { name: 1, content: 1 }, Entry { name: 2, content: 2 });
    let (l, r) = (seq![a], seq![b]);
    assert(!named(r, a.name));
    assert(!named(l, b.name));
    reveal_with_fuel(keep, 4);
}

} // verus!

fn main() {}
