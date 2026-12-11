// Machine-checked model of **enqueueing a pushed submission on the landing
// authority** (ADR-0026): `omo push --enqueue`, `POST /enqueue`.
//
// Verified by the Verus binary via `cargo xtask verus verify`, NOT by plain `cargo`
// (this directory is outside the cargo workspace on purpose; see README.md).
//
// WHAT THIS IS. A model of `admit_push` in
// `crates/omoplata-work/src/push_admission.rs` and of the one locked
// transaction the CLI wraps around it (`enqueue_pushed` in
// `crates/omoplata-cli/src/lib.rs`). The authority's state is its change refs
// (change -> tip), the submissions it has stored, and its landing queue
// (ADR-0020). A push names a submission, the queue, and one tip per change;
// `require_own_refs` has already checked that every tip names one of the
// submission's own changes (the precondition `own_tips`). Changes, tips,
// submissions and queues are opaque integers; only equality is used.
//
// The theorems are what an agent relies on when it pushes work to a shared
// authority and walks away while the authority's runner drains the queue:
//
//   * W1 (queued tips are frozen): no push, admitted or not, moves the tip of
//     a change that belongs to a submission waiting in any queue. What the
//     runner lands is what was there when the entry was queued.
//                                     -> `w1_pending_tips_frozen`
//   * W2 (refusal and retry change nothing): a refused push and a retried
//     push of a submission already waiting in that queue leave the refs, the
//     stored submissions and the queue exactly as they were.
//                                     -> `w2_not_enqueued_is_noop`
//   * W3 (own refs only): an admitted push moves no ref but the pushed
//     changes'.                       -> `w3_only_pushed_refs_move`
//   * W4 (queue stays well formed): enqueueing keeps Q1/Q2 of ADR-0020:
//     pending seqs strictly increase, stay below `next_seq`, and no
//     submission waits twice in one queue; every waiting submission has a
//     stored record.                  -> `w4_step_preserves_wf`
//   * W5 (what is queued is what was pushed): after an admitted push the
//     submission waits in the queue, the stored submission is the pushed
//     one, and every pushed change's ref is its pushed tip.
//                                     -> `w5_admitted_push_is_queued`
//   * W6 (a waiting submission's record is stable): the stored record of
//     every submission already waiting is unchanged by any push.
//                                     -> `w6_pending_records_stable`
//
// WHAT THIS IS NOT. The shipping code is not itself verified; it is guarded
// by unit tests in `crates/omoplata-work/src/push_admission.rs` and CLI tests
// in `crates/omoplata-cli/tests/push_enqueue.rs`, which replay W1-W6 against
// real repositories over both transports. Gates (approval, validation,
// reconciliation) are modelled elsewhere (A1-A13, L1-L6, C1-C5); here the
// approval gate has already passed and landing is the runner's job (Q1-Q6).
//
// No `assume`, `admit`, or `external_body` is used anywhere in this file.

use vstd::prelude::*;

verus! {

pub struct Entry {
    pub seq: nat,
    pub sub: int,
    pub queue: int,
}

/// A stored submission: its change set and everything else about it (id
/// aside) as one opaque token. Two records are equal when both match.
pub struct Sub {
    pub changes: Set<int>,
    pub body: int,
}

pub struct Auth {
    pub refs: Map<int, int>,
    pub stored: Map<int, Sub>,
    pub next_seq: nat,
    pub pending: Seq<Entry>,
}

pub enum Admit {
    Refuse,
    Already,
    Enqueue,
}

/// Q1 + Q2 of ADR-0020 restricted to what this model touches, plus: every
/// waiting submission has a stored record (the transaction stores it first).
pub open spec fn wf(a: Auth) -> bool {
    &&& forall|i: int, j: int|
        0 <= i < j < a.pending.len() ==> (#[trigger] a.pending[i]).seq < (#[trigger] a.pending[j]).seq
    &&& forall|i: int| 0 <= i < a.pending.len() ==> (#[trigger] a.pending[i]).seq < a.next_seq
    &&& forall|i: int, j: int|
        0 <= i < j < a.pending.len() ==> !((#[trigger] a.pending[i]).sub == (#[trigger] a.pending[j]).sub
            && a.pending[i].queue == a.pending[j].queue)
    &&& forall|i: int| 0 <= i < a.pending.len() ==> a.stored.contains_key((#[trigger] a.pending[i]).sub)
}

/// `require_own_refs`: every tip names one of the pushed submission's changes.
pub open spec fn own_tips(p: Sub, tips: Map<int, int>) -> bool {
    forall|c: int| #[trigger] tips.contains_key(c) ==> p.changes.contains(c)
}

pub open spec fn is_waiting(a: Auth, s: int) -> bool {
    exists|i: int| 0 <= i < a.pending.len() && (#[trigger] a.pending[i]).sub == s
}

pub open spec fn is_member(a: Auth, s: int, q: int) -> bool {
    exists|i: int| 0 <= i < a.pending.len() && (#[trigger] a.pending[i]).sub == s && a.pending[i].queue == q
}

/// Change `c` belongs to some waiting submission whose record is stored.
pub open spec fn frozen(a: Auth, c: int) -> bool {
    exists|i: int|
        0 <= i < a.pending.len() && a.stored.contains_key((#[trigger] a.pending[i]).sub)
            && a.stored[a.pending[i].sub].changes.contains(c)
}

/// The pushed submission is waiting under a different stored record.
pub open spec fn record_conflict(a: Auth, s: int, p: Sub) -> bool {
    is_waiting(a, s) && a.stored.contains_key(s) && a.stored[s] != p
}

/// Some pushed tip would move a frozen change.
pub open spec fn moves_frozen(a: Auth, tips: Map<int, int>) -> bool {
    exists|c: int|
        #[trigger] tips.contains_key(c) && frozen(a, c) && !(a.refs.contains_key(c) && a.refs[c] == tips[c])
}

/// `admit_push`.
pub open spec fn decide(a: Auth, s: int, p: Sub, q: int, tips: Map<int, int>) -> Admit {
    if record_conflict(a, s, p) || moves_frozen(a, tips) {
        Admit::Refuse
    } else if is_member(a, s, q) {
        Admit::Already
    } else {
        Admit::Enqueue
    }
}

/// The locked transaction: save the record, move the refs, enqueue.
pub open spec fn step(a: Auth, s: int, p: Sub, q: int, tips: Map<int, int>) -> Auth {
    match decide(a, s, p, q, tips) {
        Admit::Enqueue => Auth {
            refs: a.refs.union_prefer_right(tips),
            stored: a.stored.insert(s, p),
            next_seq: a.next_seq + 1,
            pending: a.pending.push(Entry { seq: a.next_seq, sub: s, queue: q }),
        },
        _ => a,
    }
}

/// W2: anything but a fresh enqueue leaves the authority untouched.
pub proof fn w2_not_enqueued_is_noop(a: Auth, s: int, p: Sub, q: int, tips: Map<int, int>)
    requires
        decide(a, s, p, q, tips) != Admit::Enqueue,
    ensures
        step(a, s, p, q, tips) == a,
{
}

/// W1: a frozen change's ref is the same after any push.
pub proof fn w1_pending_tips_frozen(a: Auth, s: int, p: Sub, q: int, tips: Map<int, int>, c: int)
    requires
        frozen(a, c),
    ensures
        step(a, s, p, q, tips).refs.contains_key(c) == a.refs.contains_key(c),
        a.refs.contains_key(c) ==> step(a, s, p, q, tips).refs[c] == a.refs[c],
{
    if decide(a, s, p, q, tips) == Admit::Enqueue {
        let n = step(a, s, p, q, tips);
        if tips.contains_key(c) {
            // Not refused, so the pushed tip for a frozen change equals its ref.
            assert(!moves_frozen(a, tips));
            assert(a.refs.contains_key(c) && a.refs[c] == tips[c]);
            assert(n.refs[c] == tips[c]);
        } else {
            assert(n.refs.contains_key(c) == a.refs.contains_key(c));
        }
    }
}

/// W3: refs outside the pushed changes never move.
pub proof fn w3_only_pushed_refs_move(a: Auth, s: int, p: Sub, q: int, tips: Map<int, int>, c: int)
    requires
        !tips.contains_key(c),
    ensures
        step(a, s, p, q, tips).refs.contains_key(c) == a.refs.contains_key(c),
        a.refs.contains_key(c) ==> step(a, s, p, q, tips).refs[c] == a.refs[c],
{
}

/// W4: the queue stays well formed.
pub proof fn w4_step_preserves_wf(a: Auth, s: int, p: Sub, q: int, tips: Map<int, int>)
    requires
        wf(a),
    ensures
        wf(step(a, s, p, q, tips)),
{
    if decide(a, s, p, q, tips) == Admit::Enqueue {
        let n = step(a, s, p, q, tips);
        let len = a.pending.len() as int;
        assert(!is_member(a, s, q));
        assert forall|k: int| 0 <= k < len implies #[trigger] n.pending[k] == a.pending[k] by {}
        assert(n.pending[len] == Entry { seq: a.next_seq, sub: s, queue: q });
        assert forall|i: int, j: int| 0 <= i < j < n.pending.len() implies (#[trigger] n.pending[i]).seq
            < (#[trigger] n.pending[j]).seq by {
            assert(n.pending[i] == a.pending[i]);
            if j < len {
                assert(n.pending[j] == a.pending[j]);
            }
        }
        assert forall|i: int| 0 <= i < n.pending.len() implies (#[trigger] n.pending[i]).seq < n.next_seq by {
            if i < len {
                assert(n.pending[i] == a.pending[i]);
            }
        }
        assert forall|i: int, j: int| 0 <= i < j < n.pending.len() implies !((#[trigger] n.pending[i]).sub
            == (#[trigger] n.pending[j]).sub && n.pending[i].queue == n.pending[j].queue) by {
            assert(n.pending[i] == a.pending[i]);
            if j == len {
                if a.pending[i].sub == s && a.pending[i].queue == q {
                    assert(is_member(a, s, q));
                }
            } else {
                assert(n.pending[j] == a.pending[j]);
            }
        }
        assert forall|i: int| 0 <= i < n.pending.len() implies n.stored.contains_key(
            (#[trigger] n.pending[i]).sub,
        ) by {
            if i < len {
                assert(n.pending[i] == a.pending[i]);
            }
        }
    }
}

/// W5: an admitted push is waiting in its queue, recorded as pushed, at the
/// pushed tips.
pub proof fn w5_admitted_push_is_queued(a: Auth, s: int, p: Sub, q: int, tips: Map<int, int>)
    requires
        wf(a),
        own_tips(p, tips),
        decide(a, s, p, q, tips) != Admit::Refuse,
    ensures
        is_member(step(a, s, p, q, tips), s, q),
        step(a, s, p, q, tips).stored.contains_key(s) ==> step(a, s, p, q, tips).stored[s] == p,
        forall|c: int| #[trigger] tips.contains_key(c) ==> step(a, s, p, q, tips).refs.contains_key(c)
            && step(a, s, p, q, tips).refs[c] == tips[c],
{
    let n = step(a, s, p, q, tips);
    if decide(a, s, p, q, tips) == Admit::Enqueue {
        let len = a.pending.len() as int;
        assert(n.pending[len] == Entry { seq: a.next_seq, sub: s, queue: q });
        assert(is_member(n, s, q));
    } else {
        // Already: waiting in `q`, so its stored record (if any) is `p`, and
        // every pushed change is one of its changes, hence frozen, hence its
        // ref already equals the pushed tip.
        assert(is_member(a, s, q));
        let i = choose|i: int| 0 <= i < a.pending.len() && (#[trigger] a.pending[i]).sub == s
            && a.pending[i].queue == q;
        assert(is_waiting(a, s));
        assert(!record_conflict(a, s, p));
        assert(!moves_frozen(a, tips));
        assert forall|c: int| #[trigger] tips.contains_key(c) implies n.refs.contains_key(c) && n.refs[c]
            == tips[c] by {
            assert(a.stored.contains_key(a.pending[i].sub));
            assert(a.stored[s] == p);
            assert(p.changes.contains(c));
            assert(a.stored[a.pending[i].sub].changes.contains(c));
            assert(frozen(a, c));
        }
    }
}

/// W6: every waiting submission keeps its stored record.
pub proof fn w6_pending_records_stable(a: Auth, s: int, p: Sub, q: int, tips: Map<int, int>, t: int)
    requires
        is_waiting(a, t),
        a.stored.contains_key(t),
    ensures
        step(a, s, p, q, tips).stored.contains_key(t),
        step(a, s, p, q, tips).stored[t] == a.stored[t],
{
    if decide(a, s, p, q, tips) == Admit::Enqueue && t == s {
        assert(!record_conflict(a, s, p));
        assert(a.stored[s] == p);
    }
}

fn main() {
}

} // verus!
