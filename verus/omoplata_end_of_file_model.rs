// Machine-checked model of the end of a file in the line diff (issue #86).
//
// This file is verified by the Verus binary (see `cargo xtask verus verify`), NOT by
// plain `cargo`; like the other models it lives outside the cargo workspace.
//
// `Doc::from_str` splits a text at each newline, so a text that ends with one
// has a last, empty line that is no line at all: the end of the file. The diff
// used to match it with any blank line. An empty base then lined up with a file
// that starts with a blank line, and the merge joined two different files
// without a conflict. The same happened to two different additions at the end of
// a file. Now the end only matches the other end. This model of `lcs_matches`
// (`crates/omoplata-algebra/src/patch.rs`), with its table and its tie-break,
// proves:
//
//   EF1  the end of a file matches nothing but the other end
//        -> `ef1_the_end_is_not_a_blank_line`
//   EF2  if a side only adds at the end, the diff matches the whole base, in
//        place, and the end. All it adds is one gap, right before the end, so
//        what two sides add there meets in one region
//        -> `ef2_what_is_added_at_the_end_is_one_gap`
//   EF3  the bug: with plain equality, an empty base matches the blank line that
//        a file starts with -> `ef3_plain_equality_matches_a_blank_line`
//
// A line is an opaque int and 0 is the empty one. The shipping code is not
// itself verified; `blank_lines_are_not_special` in
// `crates/omoplata-algebra/src/tests.rs` checks it on random texts. No `assume`,
// `admit`, or `external_body` appears in this file.

use vstd::prelude::*;

verus! {

/// The closure `same` in `lcs_matches`. With `ends` false, what it was before.
pub open spec fn same(a: Seq<int>, b: Seq<int>, i: int, j: int, ends: bool) -> bool {
    a[i] == b[j] && (!ends || a[i] != 0 || (i + 1 == a.len()) == (j + 1 == b.len()))
}

/// `dp[i][j]`: the length of the longest common subsequence from `i` and `j`.
pub open spec fn dp(a: Seq<int>, b: Seq<int>, i: int, j: int, ends: bool) -> nat
    decreases a.len() - i, b.len() - j,
{
    if i < 0 || j < 0 || i >= a.len() || j >= b.len() {
        0
    } else if same(a, b, i, j, ends) {
        dp(a, b, i + 1, j + 1, ends) + 1
    } else {
        let (down, right) = (dp(a, b, i + 1, j, ends), dp(a, b, i, j + 1, ends));
        if down >= right { down } else { right }
    }
}

/// The matches `lcs_matches` returns from `i` and `j` on.
pub open spec fn walk(a: Seq<int>, b: Seq<int>, i: int, j: int, ends: bool) -> Seq<(int, int)>
    decreases a.len() - i, b.len() - j,
{
    if i < 0 || j < 0 || i >= a.len() || j >= b.len() {
        Seq::empty()
    } else if same(a, b, i, j, ends) {
        seq![(i, j)] + walk(a, b, i + 1, j + 1, ends)
    } else if dp(a, b, i + 1, j, ends) >= dp(a, b, i, j + 1, ends) {
        walk(a, b, i + 1, j, ends)
    } else {
        walk(a, b, i, j + 1, ends)
    }
}

/// A text that ends with a newline and has `lines`.
pub open spec fn file(lines: Seq<int>) -> Seq<int> {
    lines.push(0)
}

/// Whether the match `m` pairs equal lines, and the end only with the end.
pub open spec fn sound(a: Seq<int>, b: Seq<int>, m: (int, int)) -> bool {
    &&& 0 <= m.0 < a.len()
    &&& 0 <= m.1 < b.len()
    &&& a[m.0] == b[m.1]
    &&& a[m.0] == 0 ==> (m.0 + 1 == a.len()) == (m.1 + 1 == b.len())
}

/// EF1: every match is `sound`.
pub proof fn ef1_the_end_is_not_a_blank_line(a: Seq<int>, b: Seq<int>, i: int, j: int)
    requires
        0 <= i,
        0 <= j,
    ensures
        forall|k: int|
            0 <= k < walk(a, b, i, j, true).len() ==> sound(
                a,
                b,
                #[trigger] walk(a, b, i, j, true)[k],
            ),
    decreases a.len() - i, b.len() - j,
{
    if i < a.len() && j < b.len() {
        if same(a, b, i, j, true) {
            ef1_the_end_is_not_a_blank_line(a, b, i + 1, j + 1);
            let rest = walk(a, b, i + 1, j + 1, true);
            assert(walk(a, b, i, j, true) == seq![(i, j)] + rest);
            assert forall|k: int| 0 <= k < walk(a, b, i, j, true).len() implies sound(
                a,
                b,
                #[trigger] walk(a, b, i, j, true)[k],
            ) by {
                if k == 0 {
                    assert(walk(a, b, i, j, true)[k] == (i, j));
                } else {
                    assert(walk(a, b, i, j, true)[k] == rest[k - 1]);
                    assert(sound(a, b, rest[k - 1]));
                }
            }
        } else if dp(a, b, i + 1, j, true) >= dp(a, b, i, j + 1, true) {
            ef1_the_end_is_not_a_blank_line(a, b, i + 1, j);
            assert(walk(a, b, i, j, true) == walk(a, b, i + 1, j, true));
        } else {
            ef1_the_end_is_not_a_blank_line(a, b, i, j + 1);
            assert(walk(a, b, i, j, true) == walk(a, b, i, j + 1, true));
        }
    } else {
        assert(walk(a, b, i, j, true).len() == 0);
    }
}

/// From the end of the base, the walk passes by all that was added.
proof fn lemma_from_the_end(base: Seq<int>, added: Seq<int>, j: int)
    requires
        base.len() <= j <= base.len() + added.len(),
    ensures
        dp(file(base), file(base + added), base.len() as int, j, true) == 1,
        walk(file(base), file(base + added), base.len() as int, j, true) == seq![
            (base.len() as int, (base.len() + added.len()) as int),
        ],
    decreases base.len() + added.len() - j,
{
    let (a, b, i) = (file(base), file(base + added), base.len() as int);
    let end = base.len() + added.len();
    if j == end {
        assert(same(a, b, i, j, true));
        assert(dp(a, b, i + 1, j + 1, true) == 0);
        assert(walk(a, b, i + 1, j + 1, true) =~= Seq::empty());
        assert(walk(a, b, i, j, true) =~= seq![(i, j)]);
    } else {
        lemma_from_the_end(base, added, j + 1);
        assert(!same(a, b, i, j, true));
        assert(dp(a, b, i + 1, j, true) == 0);
    }
}

/// EF2, from line `i` on.
proof fn lemma_from_line(base: Seq<int>, added: Seq<int>, i: int)
    requires
        0 <= i <= base.len(),
    ensures
        walk(file(base), file(base + added), i, i, true) == Seq::new(
            (base.len() - i) as nat,
            |k: int| (i + k, i + k),
        ).push((base.len() as int, (base.len() + added.len()) as int)),
    decreases base.len() - i,
{
    let (a, b) = (file(base), file(base + added));
    let end = (base.len() as int, (base.len() + added.len()) as int);
    let expected = Seq::new((base.len() - i) as nat, |k: int| (i + k, i + k)).push(end);
    if i == base.len() {
        lemma_from_the_end(base, added, i);
        assert(walk(a, b, i, i, true) =~= expected);
    } else {
        assert(a[i] == base[i] && b[i] == base[i]);
        assert(same(a, b, i, i, true));
        lemma_from_line(base, added, i + 1);
        assert(walk(a, b, i, i, true) =~= expected);
    }
}

/// EF2: a side that adds `added` at the end of `base`, which may be empty,
/// matches every line of the base in place and then the end.
pub proof fn ef2_what_is_added_at_the_end_is_one_gap(base: Seq<int>, added: Seq<int>)
    ensures
        walk(file(base), file(base + added), 0, 0, true) == Seq::new(
            base.len(),
            |k: int| (k, k),
        ).push((base.len() as int, (base.len() + added.len()) as int)),
{
    lemma_from_line(base, added, 0);
    assert(Seq::new((base.len() - 0) as nat, |k: int| (0 + k, 0 + k)) =~= Seq::new(
        base.len(),
        |k: int| (k, k),
    ));
}

/// EF3: with plain equality, the end of an empty base matches the blank line
/// before `line`, although the file does not end there.
pub proof fn ef3_plain_equality_matches_a_blank_line(line: int)
    ensures
        walk(file(Seq::empty()), file(seq![0, line]), 0, 0, false) == seq![(0int, 0int)],
{
    let (a, b) = (file(Seq::empty()), file(seq![0, line]));
    assert(a[0] == 0 && b[0] == 0);
    assert(same(a, b, 0, 0, false));
    assert(walk(a, b, 1, 1, false) =~= Seq::empty());
    assert(walk(a, b, 0, 0, false) =~= seq![(0int, 0int)]);
}

fn main() {
}

} // verus!
