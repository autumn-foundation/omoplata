// Machine-checked model of the **persistent landing queue** (ADR-0020,
// ADR-0008 Option C): standing queue membership and the single runner that
// drains it.
//
// Verified by the Verus binary via `cargo xtask verus verify`, NOT by plain `cargo`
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
//   * D1-D6 (batched runner, ADR-0025): see the section before `main`.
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

// ---------------------------------------------------------------------------
// D1-D6: batched draining (ADR-0025).
//
// `LandingQueue::batch(filter, max)` hands the runner the head plus the
// entries right behind it in the filtered order, while they target the
// head's queue, at most `max` (0 counts as 1). The runner may trim the batch
// (an entry that cannot share a landing) and bisect it (the queue refused
// it), always keeping a non-empty prefix, then completes that prefix.
//
//   * D1 (starts at the head): a batch is empty exactly when nothing matches
//     the filter, and otherwise its first index is the head (Q3).
//                                     -> `batch_exec`
//   * D2 (no overtaking): a batch is a prefix of the filtered order, so no
//     matching entry older than a batch member is left behind.
//                                     -> `batch_exec` (via `fifo_batch`)
//   * D3 (one queue): every batch member targets the head's queue.
//                                     -> `batch_exec` (via `fifo_batch`)
//   * D4 (bounded, maximal): at most max(1, max) members; a shorter batch
//     stopped at the end or at the next matching entry of another queue.
//                                     -> `batch_exec`
//   * D5 (prefixes stay batches; completing one drains): every non-empty
//     prefix of a batch satisfies D1-D3, and completing its entries keeps
//     `wf` and strictly shrinks `pending`.
//                                     -> `d5_prefix_is_fifo_batch`,
//                                        `d5_complete_all_preserves_wf`,
//                                        `d5_complete_prefix_shrinks`
//   * D6 (refusal is individual): the runner's bisection ends either in an
//     admitted batch of size 2..=n or in the head alone; only that last
//     attempt can record a refusal, and every attempt is a non-empty prefix.
//                                     -> `d6_bisection`
// ---------------------------------------------------------------------------

/// Indices `idx` into `p` form a FIFO batch for filter `f`: non-empty,
/// strictly increasing, in range, all matching and in one queue, the first
/// is the head, and no matching index between or before members is skipped.
pub open spec fn fifo_batch(p: Seq<Entry>, f: Option<int>, idx: Seq<int>) -> bool {
    &&& idx.len() > 0
    &&& forall|k: int| 0 <= k < idx.len() ==> 0 <= #[trigger] idx[k] < p.len()
    &&& forall|k: int| 0 <= k < idx.len() ==> matches(p[#[trigger] idx[k]], f)
    &&& forall|k: int| 0 <= k < idx.len() ==> p[#[trigger] idx[k]].queue == p[idx[0]].queue
    &&& forall|k: int| 0 <= k < idx.len() - 1 ==> #[trigger] idx[k] < idx[k + 1]
    &&& forall|j: int| 0 <= j < idx[0] ==> !matches(#[trigger] p[j], f)
    &&& forall|k: int, j: int|
        0 <= k < idx.len() - 1 && #[trigger] idx[k] < j < idx[k + 1] ==> !matches(#[trigger] p[j], f)
}

/// D2 in its plain form: a matching entry older than some member is a member.
pub proof fn d2_no_overtaking(p: Seq<Entry>, f: Option<int>, idx: Seq<int>, m: int, j: int)
    requires
        fifo_batch(p, f, idx),
        0 <= m < idx.len(),
        0 <= j < idx[m],
        matches(p[j], f),
    ensures
        exists|k: int| 0 <= k < m && #[trigger] idx[k] == j,
    decreases m,
{
    if m == 0 {
        assert(!matches(p[j], f));
    } else if j == idx[m - 1] {
        assert(idx[m - 1] == j);
    } else if j > idx[m - 1] {
        assert(idx[m - 1] < j < idx[(m - 1) + 1]);
        assert(!matches(p[j], f));
    } else {
        d2_no_overtaking(p, f, idx, m - 1, j);
        let k = choose|k: int| 0 <= k < m - 1 && #[trigger] idx[k] == j;
        assert(idx[k] == j);
    }
}

/// D1 + D3: the first member of a FIFO batch is the head, and every member
/// shares its queue (stated over `is_head` so it composes with Q3).
pub proof fn d1_batch_starts_at_head(q: LQ, f: Option<int>, idx: Seq<int>)
    requires
        fifo_batch(q.pending, f, idx),
    ensures
        is_head(q, f, idx[0]),
        forall|k: int| 0 <= k < idx.len() ==> q.pending[#[trigger] idx[k]].queue == q.pending[idx[0]].queue,
{
}

/// D5: any non-empty prefix of a FIFO batch is a FIFO batch.
pub proof fn d5_prefix_is_fifo_batch(p: Seq<Entry>, f: Option<int>, idx: Seq<int>, n: int)
    requires
        fifo_batch(p, f, idx),
        1 <= n <= idx.len(),
    ensures
        fifo_batch(p, f, idx.subrange(0, n)),
{
    let t = idx.subrange(0, n);
    assert forall|k: int| 0 <= k < t.len() implies #[trigger] t[k] == idx[k] by {}
    assert forall|k: int| 0 <= k < t.len() - 1 implies #[trigger] t[k] < t[k + 1] by {
        assert(t[k] == idx[k] && t[k + 1] == idx[k + 1]);
    }
    assert forall|k: int, j: int| 0 <= k < t.len() - 1 && #[trigger] t[k] < j < t[k + 1] implies !matches(
        #[trigger] p[j],
        f,
    ) by {
        assert(t[k] == idx[k] && t[k + 1] == idx[k + 1]);
    }
}

/// Complete the pending entry with seq `s`, if there is one.
pub open spec fn complete_seq(q: LQ, s: nat) -> LQ {
    if exists|i: int| 0 <= i < q.pending.len() && (#[trigger] q.pending[i]).seq == s {
        let i = choose|i: int| 0 <= i < q.pending.len() && (#[trigger] q.pending[i]).seq == s;
        complete(q, i)
    } else {
        q
    }
}

/// Complete `ss` in order: what the runner's one locked record step does.
pub open spec fn complete_all(q: LQ, ss: Seq<nat>) -> LQ
    decreases ss.len(),
{
    if ss.len() == 0 {
        q
    } else {
        complete_all(complete_seq(q, ss[0]), ss.drop_first())
    }
}

proof fn lemma_complete_seq(q: LQ, s: nat)
    requires
        wf(q),
    ensures
        wf(complete_seq(q, s)),
        complete_seq(q, s).pending.len() <= q.pending.len(),
        (exists|i: int| 0 <= i < q.pending.len() && (#[trigger] q.pending[i]).seq == s)
            ==> complete_seq(q, s).pending.len() == q.pending.len() - 1,
{
    if exists|i: int| 0 <= i < q.pending.len() && (#[trigger] q.pending[i]).seq == s {
        let i = choose|i: int| 0 <= i < q.pending.len() && (#[trigger] q.pending[i]).seq == s;
        q1_complete_preserves_wf(q, i);
        lemma_remove_at(q.pending, i);
    }
}

/// D5: completing any list of seqs keeps the queue well-formed and never
/// grows it.
pub proof fn d5_complete_all_preserves_wf(q: LQ, ss: Seq<nat>)
    requires
        wf(q),
    ensures
        wf(complete_all(q, ss)),
        complete_all(q, ss).pending.len() <= q.pending.len(),
    decreases ss.len(),
{
    if ss.len() > 0 {
        lemma_complete_seq(q, ss[0]);
        d5_complete_all_preserves_wf(complete_seq(q, ss[0]), ss.drop_first());
    }
}

/// D5: completing a batch prefix (it starts at the head, which is pending)
/// strictly shrinks what is pending, so a batched drain terminates.
pub proof fn d5_complete_prefix_shrinks(q: LQ, f: Option<int>, idx: Seq<int>, n: int)
    requires
        wf(q),
        fifo_batch(q.pending, f, idx),
        1 <= n <= idx.len(),
    ensures
        ({
            let ss = Seq::new(n as nat, |k: int| q.pending[idx[k]].seq);
            &&& wf(complete_all(q, ss))
            &&& complete_all(q, ss).pending.len() < q.pending.len()
        }),
{
    let ss = Seq::new(n as nat, |k: int| q.pending[idx[k]].seq);
    let i0 = idx[0];
    assert(q.pending[i0].seq == ss[0]);
    lemma_complete_seq(q, ss[0]);
    d5_complete_all_preserves_wf(complete_seq(q, ss[0]), ss.drop_first());
    assert(complete_all(q, ss) == complete_all(complete_seq(q, ss[0]), ss.drop_first()));
}

/// What one bisection run ends in.
pub enum Attempt {
    /// A batch of this many entries was admitted and landed together.
    Batch(nat),
    /// The head goes alone through the one-entry path (which may refuse).
    Alone,
}

/// The runner's bisection: try `n`; if the queue refuses (`ok(n)` false),
/// try `n / 2`; a size of 1 is the head alone.
pub open spec fn bisect(n: nat, ok: spec_fn(nat) -> bool) -> Attempt
    decreases n,
{
    if n <= 1 {
        Attempt::Alone
    } else if ok(n) {
        Attempt::Batch(n)
    } else {
        bisect(n / 2, ok)
    }
}

/// D6: bisection ends in an admitted batch of 2..=n entries, or the head
/// alone; so a refusal (possible only on the `Alone` path) is always a verdict
/// on one entry, and what lands is a non-empty prefix of the batch (D5).
pub proof fn d6_bisection(n: nat, ok: spec_fn(nat) -> bool)
    requires
        n >= 1,
    ensures
        match bisect(n, ok) {
            Attempt::Batch(k) => 2 <= k <= n && ok(k),
            Attempt::Alone => true,
        },
    decreases n,
{
    if n > 1 && !ok(n) {
        d6_bisection(n / 2, ok);
    }
}

/// D1-D4: the executable batch selection computes a FIFO batch of
/// `pending` for the filter: empty exactly when nothing matches, at most
/// max(1, max) long, and maximal.
pub fn batch_exec(pending: &Vec<ExecEntry>, f: Option<u64>, max: usize) -> (res: Vec<usize>)
    ensures
        ({
            let p = Seq::new(pending@.len(), |i: int| view_entry(pending@[i]));
            let idx = Seq::new(res@.len(), |k: int| res@[k] as int);
            let cap: int = if max == 0 { 1 } else { max as int };
            &&& (res@.len() == 0 <==> forall|j: int|
                0 <= j < p.len() ==> !matches(#[trigger] p[j], view_filter(f)))
            &&& res@.len() > 0 ==> fifo_batch(p, view_filter(f), idx)
            &&& res@.len() <= cap
            &&& (res@.len() > 0 && res@.len() < cap) ==> forall|j: int|
                idx.last() < j < p.len() && matches(#[trigger] p[j], view_filter(f))
                    && (forall|m: int| idx.last() < m < j ==> !matches(#[trigger] p[m], view_filter(f)))
                    ==> p[j].queue != p[idx[0]].queue
        }),
{
    let ghost p = Seq::new(pending@.len(), |i: int| view_entry(pending@[i]));
    let ghost vf = view_filter(f);
    let cap: usize = if max == 0 { 1 } else { max };
    let mut res: Vec<usize> = Vec::new();
    let head = head_exec(pending, f);
    let h = match head {
        Option::None => {
            assert forall|j: int| 0 <= j < p.len() implies !matches(#[trigger] p[j], vf) by {
                assert(p[j] == view_entry(pending@[j]));
            }
            return res;
        },
        Option::Some(h) => h,
    };
    proof {
        assert forall|j: int| 0 <= j < h implies !matches(#[trigger] p[j], vf) by {
            assert(p[j] == view_entry(pending@[j]));
        }
    }
    let hq = pending[h].queue;
    res.push(h);
    let mut i: usize = h + 1;
    // `stopped`: the loop reached a matching entry of another queue at `i`.
    let mut stopped = false;
    while i < pending.len() && res.len() < cap && !stopped
        invariant
            stopped ==> (i < pending@.len() && matches(p[i as int], vf) && pending@[i as int].queue != hq),
            p == Seq::new(pending@.len(), |i: int| view_entry(pending@[i])),
            vf == view_filter(f),
            1 <= res@.len() <= cap,
            res@[0] == h,
            (h as int) < pending@.len(),
            hq == pending@[h as int].queue,
            matches(p[h as int], vf),
            forall|j: int| 0 <= j < h ==> !matches(#[trigger] p[j], vf),
            (h as int) < i <= pending@.len(),
            res@.last() < i,
            forall|k: int| 0 <= k < res@.len() ==> (h as int) <= #[trigger] res@[k] < pending@.len(),
            forall|k: int| 0 <= k < res@.len() ==> matches(p[#[trigger] res@[k] as int], vf),
            forall|k: int| 0 <= k < res@.len() ==> pending@[#[trigger] res@[k] as int].queue == hq,
            forall|k: int| 0 <= k < res@.len() - 1 ==> #[trigger] res@[k] < res@[k + 1],
            forall|k: int, j: int|
                0 <= k < res@.len() - 1 && #[trigger] res@[k] < j < res@[k + 1] ==> !matches(
                    #[trigger] p[j],
                    vf,
                ),
            forall|m: int| res@.last() < m < i ==> !matches(#[trigger] p[m], vf),
        decreases (pending.len() - i) * 2 + (if stopped { 0int } else { 1int }),
    {
        let hit = match f {
            Option::None => true,
            Option::Some(q) => pending[i].queue == q,
        };
        assert(p[i as int] == view_entry(pending@[i as int]));
        if hit && pending[i].queue != hq {
            stopped = true;
        } else if hit {
            let ghost old = res@;
            res.push(i);
            proof {
                assert forall|k: int| 0 <= k < res@.len() - 1 implies #[trigger] res@[k] < res@[k + 1] by {
                    if k < old.len() - 1 {
                        assert(res@[k] == old[k] && res@[k + 1] == old[k + 1]);
                    } else {
                        assert(res@[k] == old.last());
                    }
                }
                assert forall|k: int, j: int|
                    0 <= k < res@.len() - 1 && #[trigger] res@[k] < j < res@[k + 1] implies !matches(
                    #[trigger] p[j],
                    vf,
                ) by {
                    if k < old.len() - 1 {
                        assert(res@[k] == old[k] && res@[k + 1] == old[k + 1]);
                    } else {
                        assert(res@[k] == old.last());
                    }
                }
                assert forall|k: int| 0 <= k < res@.len() implies matches(
                    p[#[trigger] res@[k] as int],
                    vf,
                ) by {
                    if k < old.len() {
                        assert(res@[k] == old[k]);
                    }
                }
                assert forall|k: int| 0 <= k < res@.len() implies pending@[#[trigger] res@[k] as int].queue
                    == hq by {
                    if k < old.len() {
                        assert(res@[k] == old[k]);
                    }
                }
            }
            i = i + 1;
        } else {
            i = i + 1;
        }
    }
    proof {
        let idx = Seq::new(res@.len(), |k: int| res@[k] as int);
        assert forall|k: int| 0 <= k < idx.len() implies #[trigger] idx[k] == res@[k] as int by {}
        assert(idx[0] == h as int);
        assert(p[idx[0]] == view_entry(pending@[h as int]));
        assert forall|k: int| 0 <= k < idx.len() implies p[#[trigger] idx[k]].queue == p[idx[0]].queue by {
            assert(p[idx[k]] == view_entry(pending@[res@[k] as int]));
        }
        assert forall|k: int| 0 <= k < idx.len() - 1 implies #[trigger] idx[k] < idx[k + 1] by {
            assert(idx[k] == res@[k] as int && idx[k + 1] == res@[k + 1] as int);
        }
        assert forall|k: int, j: int|
            0 <= k < idx.len() - 1 && #[trigger] idx[k] < j < idx[k + 1] implies !matches(#[trigger] p[j], vf) by {
            assert(idx[k] == res@[k] as int && idx[k + 1] == res@[k + 1] as int);
        }
        assert forall|k: int| 0 <= k < idx.len() implies matches(p[#[trigger] idx[k]], vf) by {
            assert(idx[k] == res@[k] as int);
        }
        assert forall|k: int| 0 <= k < idx.len() implies 0 <= #[trigger] idx[k] < p.len() by {
            assert(idx[k] == res@[k] as int);
        }
        assert(fifo_batch(p, vf, idx));
        assert(idx.last() == res@.last() as int);
        if res@.len() < cap {
            // The loop ran to the end, or stopped at `i`: a matching entry of
            // another queue with nothing matching in between.
            assert forall|j: int|
                idx.last() < j < p.len() && matches(#[trigger] p[j], vf)
                    && (forall|m: int| idx.last() < m < j ==> !matches(#[trigger] p[m], vf))
                    implies p[j].queue != p[idx[0]].queue by {
                assert(p[j] == view_entry(pending@[j]));
                if j > i as int {
                    assert(stopped);
                    assert(idx.last() < i as int && (i as int) < j);
                    assert(!matches(p[i as int], vf));
                } else if j < i as int {
                    assert(!matches(p[j], vf));
                }
            }
        }
    }
    res
}

fn main() {
}

} // verus!
