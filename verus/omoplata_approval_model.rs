// Machine-checked model of the queue **approval gate**: multi-approval
// thresholds and named-reviewer policies (ADR-0015, ADR-0009 future work).
//
// Verified by the Verus binary via `cargo xtask verus verify`, NOT by plain `cargo`
// (this directory is outside the cargo workspace on purpose; see README.md).
//
// WHAT THIS IS. A model of `Submission::approve` (which records a reviewer at
// most once) and `QueuePolicy::check_approval` (the gate every landing path
// runs: `omo land`, batch land, `omo push`'s authority side, backport). The
// theorems are the properties a queue owner relies on when they set
// `--min-approvals N` or `--reviewer NAME`:
//
//   * A1 (approvals are distinct): `approve` keeps the reviewer list free of
//     duplicates, and approving twice is the same as approving once, so one
//     reviewer can never count twice.         -> `a1_approve_distinct`,
//                                                `a1_approve_idempotent`
//   * A2 (threshold soundness): if the gate passes with threshold `n`, there
//     are at least `n` *distinct* eligible reviewers on record, every one of
//     them a recorded approver, and none of them the author when the queue
//     excludes the author.                    -> `a2_threshold_sound`
//   * A3 (monotone): another approval never turns a passing gate into a
//     refusal.                                 -> `a3_monotone`
//   * A4 (legacy equivalence): the default policy (threshold 1, no named
//     reviewers, author not excluded) is exactly the old single-approval rule
//     "approved by somebody".                  -> `a4_legacy_equivalence`
//   * A5 (self-approval is not review): with author exclusion on, approvals
//     by the author alone never pass a gate that requires approval.
//                                              -> `a5_author_alone_refused`
//   * A6 (executable gate): `check_approval` computes exactly the spec gate.
//                                              -> `check_approval`
//
// Reviewers are opaque integer tokens (`u64`); only equality is used, which is
// all the shipping code uses on reviewer names.
//
// WHAT THIS IS NOT. The shipping `check_approval` in
// `crates/omoplata-work/src/queue.rs` is not itself verified; it is guarded by
// unit tests there and in `crates/omoplata-identity/src/submission.rs`, and by
// CLI tests in `crates/omoplata-cli/tests/cli.rs`. This module is its
// machine-checked twin.
//
// No `assume`, `admit`, or `external_body` is used anywhere in this file.

use vstd::prelude::*;

verus! {

type Reviewers = Seq<u64>;

/// `Submission::approve`: record a reviewer at most once, in arrival order.
spec fn approve(rs: Reviewers, r: u64) -> Reviewers {
    if rs.contains(r) {
        rs
    } else {
        rs.push(r)
    }
}

/// Whether one reviewer's approval counts toward the queue's threshold.
spec fn eligible(x: u64, author: u64, exclude_author: bool) -> bool {
    !exclude_author || x != author
}

/// The approvals that count, in order.
spec fn counted(rs: Reviewers, author: u64, exclude_author: bool) -> Reviewers
    decreases rs.len(),
{
    if rs.len() == 0 {
        Seq::empty()
    } else {
        let p = counted(rs.drop_last(), author, exclude_author);
        if eligible(rs.last(), author, exclude_author) {
            p.push(rs.last())
        } else {
            p
        }
    }
}

/// The effective threshold: a queue that requires approval needs at least one.
spec fn effective_min(min: u64) -> nat {
    if min == 0 {
        1
    } else {
        min as nat
    }
}

/// The queue approval gate (`QueuePolicy::check_approval`).
spec fn gate(
    require: bool,
    min: u64,
    required: Seq<u64>,
    exclude_author: bool,
    approved: bool,
    rs: Reviewers,
    author: u64,
) -> bool {
    !require || {
        &&& approved
        &&& counted(rs, author, exclude_author).len() >= effective_min(min)
        &&& forall|j: int|
            #![trigger required[j]]
            0 <= j < required.len() ==> rs.contains(required[j]) && eligible(
                required[j],
                author,
                exclude_author,
            )
    }
}

/// A1: `approve` keeps the reviewer list duplicate-free.
proof fn a1_approve_distinct(rs: Reviewers, r: u64)
    requires
        rs.no_duplicates(),
    ensures
        approve(rs, r).no_duplicates(),
        approve(rs, r).contains(r),
{
    if !rs.contains(r) {
        let q = rs.push(r);
        assert(q.last() == r);
        assert forall|i: int, j: int| 0 <= i < q.len() && 0 <= j < q.len() && i != j implies q[i]
            != q[j] by {
            if i < rs.len() && j < rs.len() {
                assert(q[i] == rs[i] && q[j] == rs[j]);
            } else if i < rs.len() {
                assert(q[i] == rs[i]);
                assert(rs.contains(rs[i]));
            } else {
                assert(q[j] == rs[j]);
                assert(rs.contains(rs[j]));
            }
        }
    } else {
    }
}

/// A1: approving the same reviewer again changes nothing.
proof fn a1_approve_idempotent(rs: Reviewers, r: u64)
    ensures
        approve(approve(rs, r), r) == approve(rs, r),
{
    if !rs.contains(r) {
        assert(rs.push(r)[rs.len() as int] == r);
        assert(rs.push(r).contains(r));
    }
}

/// Everything counted is a recorded, eligible approver.
proof fn lemma_counted_members(rs: Reviewers, author: u64, exclude_author: bool)
    ensures
        forall|i: int|
            0 <= i < counted(rs, author, exclude_author).len() ==> rs.contains(
                #[trigger] counted(rs, author, exclude_author)[i],
            ) && eligible(counted(rs, author, exclude_author)[i], author, exclude_author),
    decreases rs.len(),
{
    if rs.len() > 0 {
        let d = rs.drop_last();
        lemma_counted_members(d, author, exclude_author);
        let c = counted(rs, author, exclude_author);
        let p = counted(d, author, exclude_author);
        assert forall|i: int| 0 <= i < c.len() implies rs.contains(#[trigger] c[i]) && eligible(
            c[i],
            author,
            exclude_author,
        ) by {
            if i < p.len() {
                assert(c[i] == p[i]);
                let k = choose|k: int| 0 <= k < d.len() && d[k] == p[i];
                assert(rs[k] == d[k]);
            } else {
                assert(c[i] == rs.last());
                assert(rs[rs.len() - 1] == rs.last());
            }
        }
    }
}

/// Counting a duplicate-free list yields a duplicate-free list.
proof fn lemma_counted_distinct(rs: Reviewers, author: u64, exclude_author: bool)
    requires
        rs.no_duplicates(),
    ensures
        counted(rs, author, exclude_author).no_duplicates(),
    decreases rs.len(),
{
    if rs.len() > 0 {
        let d = rs.drop_last();
        assert forall|i: int, j: int| 0 <= i < d.len() && 0 <= j < d.len() && i != j implies d[i]
            != d[j] by {
            assert(d[i] == rs[i] && d[j] == rs[j]);
        }
        lemma_counted_distinct(d, author, exclude_author);
        lemma_counted_members(d, author, exclude_author);
        let p = counted(d, author, exclude_author);
        if eligible(rs.last(), author, exclude_author) {
            let c = p.push(rs.last());
            // The last reviewer is not among the earlier ones.
            assert(!d.contains(rs.last())) by {
                if d.contains(rs.last()) {
                    let k = choose|k: int| 0 <= k < d.len() && d[k] == rs.last();
                    assert(rs[k] == rs[rs.len() - 1]);
                }
            }
            assert forall|i: int, j: int|
                0 <= i < c.len() && 0 <= j < c.len() && i != j implies c[i] != c[j] by {
                if i < p.len() && j < p.len() {
                    assert(c[i] == p[i] && c[j] == p[j]);
                } else if i < p.len() {
                    assert(c[i] == p[i]);
                    assert(d.contains(p[i]));
                } else {
                    assert(c[j] == p[j]);
                    assert(d.contains(p[j]));
                }
            }
        }
    }
}

/// A2: a passing gate means at least `effective_min(min)` distinct, recorded,
/// eligible reviewers — never the author when the author is excluded.
proof fn a2_threshold_sound(
    min: u64,
    required: Seq<u64>,
    exclude_author: bool,
    approved: bool,
    rs: Reviewers,
    author: u64,
)
    requires
        rs.no_duplicates(),
        gate(true, min, required, exclude_author, approved, rs, author),
    ensures
        ({
            let c = counted(rs, author, exclude_author);
            &&& c.len() >= effective_min(min)
            &&& c.no_duplicates()
            &&& forall|i: int| 0 <= i < c.len() ==> rs.contains(#[trigger] c[i])
            &&& exclude_author ==> !c.contains(author)
        }),
{
    lemma_counted_distinct(rs, author, exclude_author);
    lemma_counted_members(rs, author, exclude_author);
}

/// Appending one reviewer never shrinks the counted list.
proof fn lemma_counted_push(rs: Reviewers, r: u64, author: u64, exclude_author: bool)
    ensures
        counted(rs.push(r), author, exclude_author).len() >= counted(
            rs,
            author,
            exclude_author,
        ).len(),
{
    assert(rs.push(r).drop_last() =~= rs);
}

/// A3: another approval never refuses a submission the gate admitted.
proof fn a3_monotone(
    require: bool,
    min: u64,
    required: Seq<u64>,
    exclude_author: bool,
    rs: Reviewers,
    author: u64,
    r: u64,
)
    requires
        gate(require, min, required, exclude_author, true, rs, author),
    ensures
        gate(require, min, required, exclude_author, true, approve(rs, r), author),
{
    if !rs.contains(r) {
        lemma_counted_push(rs, r, author, exclude_author);
        let q = rs.push(r);
        if require {
            assert forall|j: int| 0 <= j < required.len() implies #[trigger] q.contains(
                required[j],
            ) && eligible(required[j], author, exclude_author) by {
                assert(rs.contains(required[j]));
                let k = choose|k: int| 0 <= k < rs.len() && rs[k] == required[j];
                assert(q[k] == rs[k]);
            }
        }
    }
}

/// With nobody excluded, every approval counts.
proof fn lemma_counted_all(rs: Reviewers, author: u64)
    ensures
        counted(rs, author, false).len() == rs.len(),
    decreases rs.len(),
{
    if rs.len() > 0 {
        lemma_counted_all(rs.drop_last(), author);
    }
}

/// A4: the default policy is exactly "approved by somebody".
proof fn a4_legacy_equivalence(approved: bool, rs: Reviewers, author: u64)
    ensures
        gate(true, 1, Seq::empty(), false, approved, rs, author) == (approved && rs.len() >= 1),
{
    lemma_counted_all(rs, author);
}

/// A5: with author exclusion on, the author approving alone never passes.
proof fn a5_author_alone_refused(
    min: u64,
    required: Seq<u64>,
    approved: bool,
    rs: Reviewers,
    author: u64,
)
    requires
        forall|i: int| 0 <= i < rs.len() ==> #[trigger] rs[i] == author,
    ensures
        !gate(true, min, required, true, approved, rs, author),
{
    lemma_counted_members(rs, author, true);
    let c = counted(rs, author, true);
    if c.len() > 0 {
        assert(rs.contains(c[0]));
        let k = choose|k: int| 0 <= k < rs.len() && rs[k] == c[0];
        assert(rs[k] == author);
    }
}

/// A passing gate that requires approval has every named reviewer approving.
proof fn lemma_gate_named(
    min: u64,
    required: Seq<u64>,
    exclude_author: bool,
    approved: bool,
    rs: Reviewers,
    author: u64,
    j: int,
)
    requires
        gate(true, min, required, exclude_author, approved, rs, author),
        0 <= j < required.len(),
    ensures
        rs.contains(required[j]),
        eligible(required[j], author, exclude_author),
{
}

/// A6: whether `x` is in `xs`, computed.
fn contains_exec(xs: &Vec<u64>, x: u64) -> (res: bool)
    ensures
        res == xs@.contains(x),
{
    let mut i: usize = 0;
    while i < xs.len()
        invariant
            0 <= i <= xs.len(),
            forall|k: int| 0 <= k < i ==> xs@[k] != x,
        decreases xs.len() - i,
    {
        if xs[i] == x {
            assert(xs@[i as int] == x);
            return true;
        }
        i = i + 1;
    }
    false
}

/// A6: the executable gate computes exactly the spec gate.
fn check_approval(
    require: bool,
    min: u64,
    required: &Vec<u64>,
    exclude_author: bool,
    approved: bool,
    rs: &Vec<u64>,
    author: u64,
) -> (res: bool)
    ensures
        res == gate(require, min, required@, exclude_author, approved, rs@, author),
{
    if !require {
        return true;
    }
    if !approved {
        return false;
    }
    // Count the eligible approvals.
    let mut count: u64 = 0;
    let mut i: usize = 0;
    while i < rs.len()
        invariant
            0 <= i <= rs.len(),
            count as nat == counted(rs@.subrange(0, i as int), author, exclude_author).len(),
            count <= i,
        decreases rs.len() - i,
    {
        let x = rs[i];
        let ghost pre = rs@.subrange(0, i as int);
        let ghost post = rs@.subrange(0, i as int + 1);
        assert(post.drop_last() =~= pre);
        assert(post.last() == x);
        if !exclude_author || x != author {
            count = count + 1;
        }
        i = i + 1;
    }
    assert(rs@.subrange(0, rs.len() as int) =~= rs@);
    let need: u64 = if min == 0 {
        1
    } else {
        min
    };
    if count < need {
        return false;
    }
    // Every named reviewer approved, and counts.
    let mut j: usize = 0;
    while j < required.len()
        invariant
            require,
            approved,
            0 <= j <= required.len(),
            counted(rs@, author, exclude_author).len() >= effective_min(min),
            forall|k: int|
                #![trigger required@[k]]
                0 <= k < j ==> rs@.contains(required@[k]) && eligible(
                    required@[k],
                    author,
                    exclude_author,
                ),
        decreases required.len() - j,
    {
        let who = required[j];
        let found = contains_exec(rs, who);
        if !found || (exclude_author && who == author) {
            // The gate's named-reviewer clause fails at `j`.
            proof {
                if gate(require, min, required@, exclude_author, approved, rs@, author) {
                    lemma_gate_named(
                        min,
                        required@,
                        exclude_author,
                        approved,
                        rs@,
                        author,
                        j as int,
                    );
                }
            }
            return false;
        }
        assert(rs@.contains(required@[j as int]));
        assert(eligible(required@[j as int], author, exclude_author));
        j = j + 1;
    }
    true
}

fn main() {
}

} // verus!
