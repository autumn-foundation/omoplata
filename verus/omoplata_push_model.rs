// Machine-checked model of `omo git push` over receive-pack (ADR-0005).
//
// This file is verified by the Verus binary (see `cargo xtask verus verify`), NOT by
// plain `cargo`; like the other models it lives outside the cargo workspace.
//
// It models the two decisions `crates/omoplata-git/src/wire/push.rs` makes and
// proves the properties a push must have:
//
//   * The ref-update rule (`decide_update`):
//       P1  no lost work: an unforced update of an existing ref is sent only
//           when the old value is an ancestor of the new one (a fast-forward),
//           and an existing tag is never moved without force -> `p1_*`
//       P2  a sent update always changes the ref; an update that would not is
//           "up to date" and is not sent; deleting a missing ref is refused
//           -> `p2_*`
//       P3  any run of unforced pushes only moves a branch forward: the first
//           tip is an ancestor of the last -> `p3_unforced_runs_fast_forward`
//
//   * The pack contents (`objects_to_send` and its `walk`):
//       P4  the walk from the remote's refs ("haves") only visits objects the
//           remote already has, so nothing it has is resent
//           -> `p4_haves_walk_*`, `p4_tips_walk_skips_haves`
//       P5  connectivity: if the remote's object store is closed under
//           "points to" before the push, it is closed after adding the pack,
//           and it contains every new tip -> `p5_*`
//
// Objects are opaque ints and `edges(o)` lists what `o` points to (a commit's
// tree and parents, a tree's entries, a tag's target). Because git objects are
// content-addressed, `edges` is the same function on both sides of the wire,
// which is what lets one graph model both repositories.
//
// The shipping functions are not themselves verified; they are tested against
// these properties (`crates/omoplata-git/src/wire/push.rs` unit tests and
// `crates/omoplata-git/tests/push.rs`, which runs `git fsck` on the remote).
// No `assume`, `admit`, or `external_body` appears in this file.

use vstd::prelude::*;

verus! {

// ===== The ref-update rule =================================================

pub enum Dec {
    Send,
    UpToDate,
    Reject,
}

// `decide_update(dst, old, new, force, fast_forward)`; `is_tag` is
// `dst.starts_with("refs/tags/")` and `ff` is `is_ancestor(old, new)`.
pub open spec fn decide(is_tag: bool, old: Option<int>, new: Option<int>, force: bool, ff: bool) -> Dec {
    if old is None && new is None {
        Dec::Reject
    } else if old == new {
        Dec::UpToDate
    } else if old is None || new is None {
        Dec::Send
    } else if force {
        Dec::Send
    } else if is_tag {
        Dec::Reject
    } else if ff {
        Dec::Send
    } else {
        Dec::Reject
    }
}

// P1: an unforced move of an existing ref is a fast-forward of a branch.
pub proof fn p1_no_lost_work(is_tag: bool, o: int, n: int, ff: bool)
    requires decide(is_tag, Some(o), Some(n), false, ff) == Dec::Send,
    ensures ff, !is_tag, o != n,
{
}

// P1: a refused fast-forward stays refused for a tag; only force moves it.
pub proof fn p1_tags_need_force(o: int, n: int, ff: bool)
    requires o != n,
    ensures
        decide(true, Some(o), Some(n), false, ff) == Dec::Reject,
        decide(true, Some(o), Some(n), true, ff) == Dec::Send,
{
}

// P2: sending always changes the ref, and "up to date" means it would not.
pub proof fn p2_send_changes_the_ref(is_tag: bool, old: Option<int>, new: Option<int>, force: bool, ff: bool)
    ensures
        decide(is_tag, old, new, force, ff) == Dec::Send ==> old != new,
        decide(is_tag, old, new, force, ff) == Dec::UpToDate ==> old == new && !(old is None),
{
}

// P2: a delete needs the ref; creating one is always allowed.
pub proof fn p2_delete_and_create(is_tag: bool, n: int, force: bool, ff: bool)
    ensures
        decide(is_tag, None, None, force, ff) == Dec::Reject,
        decide(is_tag, None, Some(n), force, ff) == Dec::Send,
        decide(is_tag, Some(n), None, force, ff) == Dec::Send,
{
}

// Ancestry in the pushing repository: reflexive and transitive.
pub open spec fn preorder(anc: spec_fn(int, int) -> bool) -> bool {
    &&& forall|a: int| #[trigger] anc(a, a)
    &&& forall|a: int, b: int, c: int| #[trigger] anc(a, b) && #[trigger] anc(b, c) ==> anc(a, c)
}

// A run of pushes of a branch: `tips[i]` is the remote value before push `i`,
// and every push in the run was sent without force, with `ff` computed by
// `anc` as `push_local` does.
pub open spec fn unforced_run(anc: spec_fn(int, int) -> bool, tips: Seq<int>) -> bool {
    forall|i: int| 0 <= i < tips.len() - 1 ==>
        decide(false, Some(tips[i]), Some(#[trigger] tips[i + 1]), false, anc(tips[i], tips[i + 1])) == Dec::Send
}

// P3: across any run of unforced pushes the branch only moves forward.
pub proof fn p3_unforced_runs_fast_forward(anc: spec_fn(int, int) -> bool, tips: Seq<int>)
    requires preorder(anc), unforced_run(anc, tips), tips.len() > 0,
    ensures anc(tips[0], tips.last()),
    decreases tips.len(),
{
    if tips.len() == 1 {
        assert(anc(tips[0], tips[0]));
    } else {
        let front = tips.drop_last();
        assert forall|i: int| 0 <= i < front.len() - 1 implies
            decide(false, Some(front[i]), Some(#[trigger] front[i + 1]), false, anc(front[i], front[i + 1])) == Dec::Send
        by {
            assert(front[i] == tips[i]);
            assert(front[i + 1] == tips[i + 1]);
        }
        p3_unforced_runs_fast_forward(anc, front);
        let k = tips.len() - 2;
        assert(tips[k + 1] == tips.last());
        assert(decide(false, Some(tips[k]), Some(tips[k + 1]), false, anc(tips[k], tips[k + 1])) == Dec::Send);
        p1_no_lost_work(false, tips[k], tips[k + 1], anc(tips[k], tips[k + 1]));
        assert(front.last() == tips[k]);
    }
}

// ===== The pack contents ===================================================

// Every object `o` in `s` has everything it points to in `s` too: a store git
// would call connected.
pub open spec fn closed(edges: spec_fn(int) -> Seq<int>, s: Set<int>) -> bool {
    forall|o: int, i: int| s.contains(o) && 0 <= i < edges(o).len() ==> s.contains(#[trigger] edges(o)[i])
}

pub open spec fn all_in(xs: Seq<int>, s: Set<int>) -> bool {
    forall|i: int| 0 <= i < xs.len() ==> s.contains(#[trigger] xs[i])
}

// The state of `walk`: its stack, its `seen` set, and what it recorded.
pub struct Walk {
    pub stack: Seq<int>,
    pub seen: Set<int>,
    pub out: Set<int>,
}

// One iteration of `walk`'s loop. `present(o)` is "the local repository has
// `o`"; a missing object ends that path (the non-strict haves walk; the strict
// tips walk errors instead, so on its success path every object is present).
// `record` is whether `visit` collects the object (true for the tips walk).
pub open spec fn walk_step(edges: spec_fn(int) -> Seq<int>, present: spec_fn(int) -> bool, w: Walk, record: bool) -> Walk
    recommends w.stack.len() > 0,
{
    let o = w.stack.last();
    let rest = w.stack.drop_last();
    if w.seen.contains(o) {
        Walk { stack: rest, ..w }
    } else if !present(o) {
        Walk { stack: rest, seen: w.seen.insert(o), out: w.out }
    } else {
        Walk {
            stack: rest + edges(o),
            seen: w.seen.insert(o),
            out: if record { w.out.insert(o) } else { w.out },
        }
    }
}

proof fn concat_index(a: Seq<int>, b: Seq<int>, i: int)
    requires 0 <= i < a.len() + b.len(),
    ensures
        i < a.len() ==> (a + b)[i] == a[i],
        i >= a.len() ==> (a + b)[i] == b[i - a.len()],
{
}

// ----- P4: the haves walk stays inside the remote's store ------------------

pub open spec fn haves_inv(st: Set<int>, w: Walk) -> bool {
    w.seen.subset_of(st) && all_in(w.stack, st)
}

pub proof fn p4_haves_walk_initial(st: Set<int>, haves: Seq<int>)
    requires all_in(haves, st),
    ensures haves_inv(st, Walk { stack: haves, seen: Set::empty(), out: Set::empty() }),
{
}

pub proof fn p4_haves_walk_step(edges: spec_fn(int) -> Seq<int>, present: spec_fn(int) -> bool, st: Set<int>, w: Walk)
    requires closed(edges, st), haves_inv(st, w), w.stack.len() > 0,
    ensures haves_inv(st, walk_step(edges, present, w, false)),
{
    let o = w.stack.last();
    let rest = w.stack.drop_last();
    assert(st.contains(w.stack[w.stack.len() - 1]));
    assert(all_in(rest, st)) by {
        assert forall|i: int| 0 <= i < rest.len() implies st.contains(#[trigger] rest[i]) by {
            assert(rest[i] == w.stack[i]);
        }
    }
    let next = walk_step(edges, present, w, false);
    if !w.seen.contains(o) && present(o) {
        assert forall|i: int| 0 <= i < next.stack.len() implies st.contains(#[trigger] next.stack[i]) by {
            concat_index(rest, edges(o), i);
            if i >= rest.len() {
                assert(st.contains(edges(o)[i - rest.len()]));
            }
        }
    }
}

// ----- P4/P5: the tips walk ------------------------------------------------

pub open spec fn pending(w: Walk, x: int) -> bool {
    w.seen.contains(x) || w.stack.contains(x)
}

// `x0` is the haves walk's final `seen` set, which seeds the tips walk.
pub open spec fn tips_inv(edges: spec_fn(int) -> Seq<int>, st: Set<int>, x0: Set<int>, tips: Seq<int>, w: Walk) -> bool {
    &&& x0.subset_of(w.seen)
    &&& forall|o: int| #[trigger] w.seen.contains(o) ==> st.contains(o) || w.out.contains(o)
    &&& forall|o: int| #[trigger] w.out.contains(o) ==> !x0.contains(o)
    &&& forall|o: int, i: int| w.out.contains(o) && 0 <= i < edges(o).len() ==> pending(w, #[trigger] edges(o)[i])
    &&& forall|i: int| 0 <= i < tips.len() ==> pending(w, #[trigger] tips[i])
}

pub proof fn p5_tips_walk_initial(edges: spec_fn(int) -> Seq<int>, st: Set<int>, x0: Set<int>, tips: Seq<int>)
    requires x0.subset_of(st),
    ensures tips_inv(edges, st, x0, tips, Walk { stack: tips, seen: x0, out: Set::empty() }),
{
    let w = Walk { stack: tips, seen: x0, out: Set::empty() };
    assert forall|i: int| 0 <= i < tips.len() implies pending(w, #[trigger] tips[i]) by {
        assert(w.stack[i] == tips[i]);
    }
}

// Popping the top of the stack keeps every other element on it.
proof fn pop_keeps(stack: Seq<int>, extra: Seq<int>, x: int)
    requires stack.len() > 0, stack.contains(x), x != stack.last(),
    ensures (stack.drop_last() + extra).contains(x),
{
    let j = choose|j: int| 0 <= j < stack.len() && stack[j] == x;
    assert(j != stack.len() - 1);
    concat_index(stack.drop_last(), extra, j);
    assert((stack.drop_last() + extra)[j] == x);
}

// After a step, anything pending before is still pending.
proof fn step_keeps_pending(edges: spec_fn(int) -> Seq<int>, present: spec_fn(int) -> bool, w: Walk, x: int)
    requires w.stack.len() > 0, pending(w, x),
    ensures pending(walk_step(edges, present, w, true), x),
{
    let o = w.stack.last();
    let next = walk_step(edges, present, w, true);
    if w.seen.contains(x) {
        assert(next.seen.contains(x));
    } else if x == o {
        if !w.seen.contains(o) {
            assert(next.seen.contains(x));
        }
    } else if w.seen.contains(o) || !present(o) {
        pop_keeps(w.stack, Seq::empty(), x);
        assert(w.stack.drop_last() + Seq::<int>::empty() =~= w.stack.drop_last());
    } else {
        pop_keeps(w.stack, edges(o), x);
    }
}

pub proof fn p5_tips_walk_step(
    edges: spec_fn(int) -> Seq<int>,
    present: spec_fn(int) -> bool,
    st: Set<int>,
    x0: Set<int>,
    tips: Seq<int>,
    w: Walk,
)
    requires tips_inv(edges, st, x0, tips, w), w.stack.len() > 0, present(w.stack.last()),
    ensures tips_inv(edges, st, x0, tips, walk_step(edges, present, w, true)),
{
    let o = w.stack.last();
    let rest = w.stack.drop_last();
    let next = walk_step(edges, present, w, true);
    assert forall|i: int| 0 <= i < tips.len() implies pending(next, #[trigger] tips[i]) by {
        step_keeps_pending(edges, present, w, tips[i]);
    }
    assert forall|p: int, i: int| next.out.contains(p) && 0 <= i < edges(p).len() implies pending(next, #[trigger] edges(p)[i]) by {
        if w.out.contains(p) {
            step_keeps_pending(edges, present, w, edges(p)[i]);
        } else {
            // `p` is the object this step just recorded; its edges were pushed.
            assert(p == o);
            concat_index(rest, edges(o), rest.len() + i);
            assert(next.stack[rest.len() + i] == edges(o)[i]);
        }
    }
    assert forall|p: int| #[trigger] next.out.contains(p) implies !x0.contains(p) by {
        if !w.out.contains(p) {
            assert(p == o && !w.seen.contains(o));
        }
    }
    assert forall|p: int| #[trigger] next.seen.contains(p) implies st.contains(p) || next.out.contains(p) by {
        if !w.seen.contains(p) {
            assert(p == o);
        } else if w.out.contains(p) {
            assert(next.out.contains(p));
        }
    }
}

// P4: nothing the haves walk saw is ever put in the pack.
pub proof fn p4_tips_walk_skips_haves(edges: spec_fn(int) -> Seq<int>, st: Set<int>, x0: Set<int>, tips: Seq<int>, w: Walk)
    requires tips_inv(edges, st, x0, tips, w),
    ensures w.out.disjoint(x0),
{
    assert forall|o: int| #[trigger] w.out.contains(o) implies !x0.contains(o) by {}
}

// P5: when the walk ends, the remote's store plus the pack is closed and holds
// every new tip, so the remote is left connected (what `git fsck` checks).
pub proof fn p5_pushed_store_is_connected(edges: spec_fn(int) -> Seq<int>, st: Set<int>, x0: Set<int>, tips: Seq<int>, w: Walk)
    requires closed(edges, st), tips_inv(edges, st, x0, tips, w), w.stack.len() == 0,
    ensures
        closed(edges, st.union(w.out)),
        all_in(tips, st.union(w.out)),
{
    let f = st.union(w.out);
    assert forall|x: int| #[trigger] pending(w, x) implies f.contains(x) by {
        if w.stack.contains(x) {
            let j = choose|j: int| 0 <= j < w.stack.len() && w.stack[j] == x;
        }
    }
    assert forall|o: int, i: int| f.contains(o) && 0 <= i < edges(o).len() implies f.contains(#[trigger] edges(o)[i]) by {
        if !st.contains(o) {
            assert(w.out.contains(o));
            assert(pending(w, edges(o)[i]));
        }
    }
    assert forall|i: int| 0 <= i < tips.len() implies f.contains(#[trigger] tips[i]) by {
        assert(pending(w, tips[i]));
    }
}

fn main() {}

} // verus!
