// Machine-checked model of the **persistent landing queue** (ADR-0020,
// ADR-0008 Option C): standing queue membership and the single runner that
// drains it.
//
// Verified by the Verus binary via `verus/verify.sh`, NOT by plain `cargo`
// (this directory is outside the cargo workspace on purpose; see README.md).
//
// WHAT THIS IS. A model of `LandingQueue` in
// `crates/omoplata-work/src/landing.rs`. The queue is a counter `next_seq`, a
// sequence of pending entries (seq, submission, queue), and the set of seqs
// that have left the queue ("retired": completed by the runner or withdrawn).
// Submissions and queue names are opaque integer tokens; only equality is
// used, which is all the shipping code uses on them. The theorems are what a
// fleet relies on when many agents enqueue into one repository and a single
// runner lands their work:
//
//   * Q1 (sequence order): every operation preserves `wf` — pending seqs
//     strictly increase, every seq is below `next_seq`.
//                                     -> `q1_enqueue_preserves_wf`,
//                                        `q1_complete_preserves_wf`,
//                                        `q1_dequeue_preserves_wf`
//   * Q2 (no duplicate membership): a well-formed queue holds a submission in
//     a given queue at most once, and enqueue (whose shipping guard refuses a
//     member) keeps it so.          -> part of `wf`, preserved by Q1's lemmas;
//                                        `q2_enqueue_refuses_member`
//   * Q3 (FIFO): the runner's head is the pending entry with the smallest seq
//     among those its filter selects.
//                                     -> `q3_head_is_oldest`
//   * Q4 (processed once): a retired seq is never pending again, under any
//     later operation, because fresh seqs are always new.
//                                     -> `q4_retired_never_pending`
//   * Q5 (the runner drains): whenever some entry matches the filter there is
//     a head, and completing it strictly shrinks the pending sequence, so a
//     drain with no concurrent enqueues terminates.
//                                     -> `q5_head_exists`,
//                                        `q5_complete_shrinks`
//   * Q6 (executable head): `head_exec` computes exactly the spec head on a
//     concrete pending vector.        -> `head_exec`
//
// WHAT THIS IS NOT. The shipping code is not itself verified; it is guarded
// by unit and property tests in `crates/omoplata-work/src/landing_tests.rs`
// (the proptest replays arbitrary enqueue/dequeue/complete sequences against
// these same invariants) and CLI tests in
// `crates/omoplata-cli/tests/landing_queue.rs`. This module is its
// machine-checked twin. Landing itself (the gates, reconciliation) is
// modelled elsewhere (A1-A13, L1-L6, C1-C5); here a completion is opaque.
//
// No `assume`, `admit`, or `external_body` is used anywhere in this file.

use vstd::prelude::*;

verus! {

pub struct Entry {
    pub seq: nat,
    pub sub: int,
    pub queue: int,
}

pub struct LQ {
    pub next_seq: nat,
    pub pending: Seq<Entry>,
    pub retired: Set<nat>,
}

pub open spec fn same_member(a: Entry, b: Entry) -> bool {
    a.sub == b.sub && a.queue == b.queue
}

/// Q1 + Q2 + the bookkeeping Q4 needs.
pub open spec fn wf(q: LQ) -> bool {
    &&& forall|i: int, j: int|
        0 <= i < j < q.pending.len() ==> (#[trigger] q.pending[i]).seq < (#[trigger] q.pending[j]).seq
    &&& forall|i: int| 0 <= i < q.pending.len() ==> (#[trigger] q.pending[i]).seq < q.next_seq
    &&& forall|i: int, j: int|
        0 <= i < j < q.pending.len() ==> !same_member(#[trigger] q.pending[i], #[trigger] q.pending[j])
    &&& forall|s: nat| #[trigger] q.retired.contains(s) ==> s < q.next_seq
    &&& forall|i: int| 0 <= i < q.pending.len() ==> !q.retired.contains(#[trigger] q.pending[i].seq)
}

/// Whether `(sub, queue)` is already waiting.
pub open spec fn is_member(q: LQ, sub: int, queue: int) -> bool {
    exists|i: int| 0 <= i < q.pending.len() && (#[trigger] q.pending[i]).sub == sub && q.pending[i].queue == queue
}

/// `LandingQueue::enqueue` when its guard passes.
pub open spec fn enqueue(q: LQ, sub: int, queue: int) -> LQ {
    LQ {
        next_seq: q.next_seq + 1,
        pending: q.pending.push(Entry { seq: q.next_seq, sub, queue }),
        retired: q.retired,
    }
}

/// Remove index `i` from a sequence.
pub open spec fn remove_at(s: Seq<Entry>, i: int) -> Seq<Entry> {
    s.subrange(0, i) + s.subrange(i + 1, s.len() as int)
}

/// `complete` (runner verdict) and `dequeue` (withdrawal) both take the entry
/// out of `pending` and retire its seq; they differ only in what the shipping
/// code records as history, which this model does not need.
pub open spec fn retire(q: LQ, i: int) -> LQ {
    LQ { next_seq: q.next_seq, pending: remove_at(q.pending, i), retired: q.retired.insert(q.pending[i].seq) }
}

pub open spec fn complete(q: LQ, i: int) -> LQ {
    retire(q, i)
}

pub open spec fn dequeue(q: LQ, i: int) -> LQ {
    retire(q, i)
}

/// The runner's filter: `None` drains every queue.
pub open spec fn matches(e: Entry, f: Option<int>) -> bool {
    match f {
        Option::None => true,
        Option::Some(name) => e.queue == name,
    }
}

/// `LandingQueue::head`: the first pending entry the filter selects.
pub open spec fn is_head(q: LQ, f: Option<int>, i: int) -> bool {
    &&& 0 <= i < q.pending.len()
    &&& matches(q.pending[i], f)
    &&& forall|j: int| 0 <= j < i ==> !matches(#[trigger] q.pending[j], f)
}

proof fn lemma_remove_at(s: Seq<Entry>, i: int)
    requires
        0 <= i < s.len(),
    ensures
        remove_at(s, i).len() == s.len() - 1,
        forall|k: int| 0 <= k < i ==> #[trigger] remove_at(s, i)[k] == s[k],
        forall|k: int| i <= k < s.len() - 1 ==> #[trigger] remove_at(s, i)[k] == s[k + 1],
{
    let r = remove_at(s, i);
    assert forall|k: int| 0 <= k < i implies #[trigger] r[k] == s[k] by {
        assert(r[k] == s.subrange(0, i)[k]);
    }
    assert forall|k: int| i <= k < s.len() - 1 implies #[trigger] r[k] == s[k + 1] by {
        assert(r[k] == s.subrange(i + 1, s.len() as int)[k - i]);
    }
}

/// Q1/Q2: enqueue of a non-member preserves well-formedness.
pub proof fn q1_enqueue_preserves_wf(q: LQ, sub: int, queue: int)
    requires
        wf(q),
        !is_member(q, sub, queue),
    ensures
        wf(enqueue(q, sub, queue)),
        enqueue(q, sub, queue).pending.last().seq == q.next_seq,
{
    let n = enqueue(q, sub, queue);
    let len = q.pending.len() as int;
    assert forall|k: int| 0 <= k < len implies #[trigger] n.pending[k] == q.pending[k] by {}
    assert(n.pending[len] == Entry { seq: q.next_seq, sub, queue });
    assert forall|i: int, j: int| 0 <= i < j < n.pending.len() implies (#[trigger] n.pending[i]).seq
        < (#[trigger] n.pending[j]).seq by {
        if j == len {
            assert(n.pending[i] == q.pending[i]);
        } else {
            assert(n.pending[i] == q.pending[i] && n.pending[j] == q.pending[j]);
        }
    }
    assert forall|i: int, j: int| 0 <= i < j < n.pending.len() implies !same_member(
        #[trigger] n.pending[i],
        #[trigger] n.pending[j],
    ) by {
        if j == len {
            assert(n.pending[i] == q.pending[i]);
            if same_member(n.pending[i], n.pending[j]) {
                assert(q.pending[i].sub == sub && q.pending[i].queue == queue);
                assert(is_member(q, sub, queue));
            }
        } else {
            assert(n.pending[i] == q.pending[i] && n.pending[j] == q.pending[j]);
        }
    }
    assert forall|i: int| 0 <= i < n.pending.len() implies (#[trigger] n.pending[i]).seq < n.next_seq by {
        if i < len {
            assert(n.pending[i] == q.pending[i]);
        }
    }
    assert forall|i: int| 0 <= i < n.pending.len() implies !n.retired.contains(
        #[trigger] n.pending[i].seq,
    ) by {
        if i < len {
            assert(n.pending[i] == q.pending[i]);
        } else {
            // The fresh seq is not retired: every retired seq is below next_seq.
            if q.retired.contains(q.next_seq) {
                assert(q.next_seq < q.next_seq);
            }
        }
    }
}

/// Q2: the shipping guard refuses exactly the members; so a well-formed queue
/// never gains a duplicate, and a member is found by `is_member`.
pub proof fn q2_enqueue_refuses_member(q: LQ, i: int)
    requires
        wf(q),
        0 <= i < q.pending.len(),
    ensures
        is_member(q, q.pending[i].sub, q.pending[i].queue),
{
    assert(q.pending[i].sub == q.pending[i].sub && q.pending[i].queue == q.pending[i].queue);
}

proof fn lemma_retire_preserves_wf(q: LQ, i: int)
    requires
        wf(q),
        0 <= i < q.pending.len(),
    ensures
        wf(retire(q, i)),
{
    let n = retire(q, i);
    let len = q.pending.len() as int;
    lemma_remove_at(q.pending, i);
    // Map a new index to its old one.
    let old_idx = |k: int| if k < i { k } else { k + 1 };
    assert forall|k: int| 0 <= k < n.pending.len() implies #[trigger] n.pending[k] == q.pending[old_idx(
        k,
    )] by {}
    assert forall|a: int, b: int| 0 <= a < b < n.pending.len() implies (#[trigger] n.pending[a]).seq
        < (#[trigger] n.pending[b]).seq by {
        assert(n.pending[a] == q.pending[old_idx(a)]);
        assert(n.pending[b] == q.pending[old_idx(b)]);
        assert(old_idx(a) < old_idx(b));
    }
    assert forall|a: int, b: int| 0 <= a < b < n.pending.len() implies !same_member(
        #[trigger] n.pending[a],
        #[trigger] n.pending[b],
    ) by {
        assert(n.pending[a] == q.pending[old_idx(a)]);
        assert(n.pending[b] == q.pending[old_idx(b)]);
        assert(old_idx(a) < old_idx(b));
    }
    assert forall|k: int| 0 <= k < n.pending.len() implies (#[trigger] n.pending[k]).seq < n.next_seq by {
        assert(n.pending[k] == q.pending[old_idx(k)]);
    }
    assert forall|s: nat| #[trigger] n.retired.contains(s) implies s < n.next_seq by {
        if s != q.pending[i].seq {
            assert(q.retired.contains(s));
        }
    }
    assert forall|k: int| 0 <= k < n.pending.len() implies !n.retired.contains(
        #[trigger] n.pending[k].seq,
    ) by {
        let o = old_idx(k);
        assert(n.pending[k] == q.pending[o]);
        assert(!q.retired.contains(q.pending[o].seq));
        // Distinct indices have distinct seqs (strict order).
        if o < i {
            assert(q.pending[o].seq < q.pending[i].seq);
        } else {
            assert(q.pending[i].seq < q.pending[o].seq);
        }
    }
}

/// Q1: completing any pending entry preserves well-formedness.
pub proof fn q1_complete_preserves_wf(q: LQ, i: int)
    requires
        wf(q),
        0 <= i < q.pending.len(),
    ensures
        wf(complete(q, i)),
{
    lemma_retire_preserves_wf(q, i);
}

/// Q1: withdrawing any pending entry preserves well-formedness.
pub proof fn q1_dequeue_preserves_wf(q: LQ, i: int)
    requires
        wf(q),
        0 <= i < q.pending.len(),
    ensures
        wf(dequeue(q, i)),
{
    lemma_retire_preserves_wf(q, i);
}

/// Q3: the head is the oldest entry the filter selects.
pub proof fn q3_head_is_oldest(q: LQ, f: Option<int>, i: int, j: int)
    requires
        wf(q),
        is_head(q, f, i),
        0 <= j < q.pending.len(),
        matches(q.pending[j], f),
    ensures
        q.pending[i].seq <= q.pending[j].seq,
{
    if j < i {
        assert(!matches(q.pending[j], f));
    } else if i < j {
        assert(q.pending[i].seq < q.pending[j].seq);
    }
}

/// Q4: once a seq is retired it stays retired and is never pending, whatever
/// operation comes next (here: an enqueue, a completion, or a withdrawal).
pub proof fn q4_retired_never_pending(q: LQ, s: nat, sub: int, queue: int, i: int)
    requires
        wf(q),
        q.retired.contains(s),
        !is_member(q, sub, queue),
        0 <= i < q.pending.len(),
    ensures
        enqueue(q, sub, queue).retired.contains(s),
        forall|k: int|
            0 <= k < enqueue(q, sub, queue).pending.len() ==> (#[trigger] enqueue(
                q,
                sub,
                queue,
            ).pending[k]).seq != s,
        complete(q, i).retired.contains(s),
        forall|k: int|
            0 <= k < complete(q, i).pending.len() ==> (#[trigger] complete(q, i).pending[k]).seq
                != s,
        dequeue(q, i).retired.contains(s),
{
    q1_enqueue_preserves_wf(q, sub, queue);
    q1_complete_preserves_wf(q, i);
    let e = enqueue(q, sub, queue);
    assert forall|k: int| 0 <= k < e.pending.len() implies (#[trigger] e.pending[k]).seq != s by {
        assert(!e.retired.contains(e.pending[k].seq));
    }
    let c = complete(q, i);
    assert forall|k: int| 0 <= k < c.pending.len() implies (#[trigger] c.pending[k]).seq != s by {
        assert(!c.retired.contains(c.pending[k].seq));
    }
}

/// Q5: if any entry matches the filter, a head exists at or before it.
pub proof fn q5_head_exists(q: LQ, f: Option<int>, j: int)
    requires
        0 <= j < q.pending.len(),
        matches(q.pending[j], f),
    ensures
        exists|i: int| 0 <= i <= j && is_head(q, f, i),
    decreases j,
{
    if forall|k: int| 0 <= k < j ==> !matches(#[trigger] q.pending[k], f) {
        assert(is_head(q, f, j));
    } else {
        let k = choose|k: int| 0 <= k < j && matches(#[trigger] q.pending[k], f);
        q5_head_exists(q, f, k);
    }
}

/// Q5: completing the head strictly shrinks what is pending.
pub proof fn q5_complete_shrinks(q: LQ, f: Option<int>, i: int)
    requires
        wf(q),
        is_head(q, f, i),
    ensures
        complete(q, i).pending.len() == q.pending.len() - 1,
        wf(complete(q, i)),
{
    lemma_remove_at(q.pending, i);
    q1_complete_preserves_wf(q, i);
}

/// A concrete pending entry, as the shipping code stores it.
pub struct ExecEntry {
    pub seq: u64,
    pub sub: u64,
    pub queue: u64,
}

pub open spec fn view_entry(e: ExecEntry) -> Entry {
    Entry { seq: e.seq as nat, sub: e.sub as int, queue: e.queue as int }
}

pub open spec fn view_filter(f: Option<u64>) -> Option<int> {
    match f {
        Option::None => Option::None,
        Option::Some(q) => Option::Some(q as int),
    }
}

/// Q6: the executable head computes exactly the spec head.
pub fn head_exec(pending: &Vec<ExecEntry>, f: Option<u64>) -> (res: Option<usize>)
    ensures
        match res {
            Option::Some(i) => {
                &&& (i as int) < pending.len()
                &&& matches(view_entry(pending@[i as int]), view_filter(f))
                &&& forall|j: int|
                    0 <= j < i ==> !matches(#[trigger] view_entry(pending@[j]), view_filter(f))
            },
            Option::None => forall|j: int|
                0 <= j < pending.len() ==> !matches(#[trigger] view_entry(pending@[j]), view_filter(f)),
        },
{
    let mut i: usize = 0;
    while i < pending.len()
        invariant
            0 <= i <= pending.len(),
            forall|j: int|
                0 <= j < i ==> !matches(#[trigger] view_entry(pending@[j]), view_filter(f)),
        decreases pending.len() - i,
    {
        let hit = match f {
            Option::None => true,
            Option::Some(q) => pending[i].queue == q,
        };
        if hit {
            return Some(i);
        }
        i = i + 1;
    }
    None
}

fn main() {
}

} // verus!
