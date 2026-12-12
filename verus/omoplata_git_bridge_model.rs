// Machine-checked model of the git round-trip state machines (ADR-0012).
//
// This file is verified by the Verus binary (see `cargo xtask verus verify`), NOT by
// plain `cargo`; like the algebra model it lives outside the cargo workspace.
//
// It models two state machines that issues #31 and #34 introduced, and proves
// the invariants their implementations rely on:
//
//   * Batched object publication (`ObjectBatch` in
//     `crates/omoplata-store/src/batch.rs`, issue #31):
//       B1  every object visible at its content address is durable, in every
//           reachable state, including after a crash at any point
//           -> `batch_invariant_*`
//
//   * The omo -> git bridge (`bridge` in
//     `crates/omoplata-cli/src/git_bridge.rs`, issue #34). Trunk's history is
//     the sequence of `reconciled/<queue>` states in the op log; a bridge run
//     appends one git commit per new, different state to the bridged chain:
//       G1  fast-forward only: the old chain is a prefix of the new one, so the
//           old branch tip is an ancestor of the new tip -> `fold_extends`
//       G2  fidelity: after a run the chain's tip is trunk's latest state
//           -> `fold_tip`
//       G3  no empty commits: adjacent commits always differ -> `fold_no_stutter`
//       G4  incrementality: bridging h1 then h2 equals bridging h1 + h2 in one
//           run -> `fold_concat`
//       G5  idempotence: a second run with nothing new changes nothing
//           -> `bridge_idempotent`
//
//   * Merging diverged git work into trunk (`merge_trees` in
//     `crates/omoplata-cli/src/tree_merge.rs` and the merge commits `bridge`
//     writes, ADR-0014):
//       T1  no one-sided change is lost: a path only one side changed takes
//           that side's content, and a change git made reaches the result
//           whenever the path merges without a driver -> `t1_*`
//       T2  the per-path decision is symmetric in ours/theirs -> `t2_symmetric`
//       T3  a side with nothing new leaves the other tree unchanged, path for
//           path -> `t3_nothing_new`
//       M1  a merge commit fast-forwards both of its parents' branches, so the
//           bridged branch can be pushed to the git branch it merged
//           -> `m1_merge_fast_forwards_both`
//       M2  merge states keep G1/G2 and only they may repeat their parent's
//           tree; with no merges the bridge is exactly the old one
//           -> `fold_m_extends`, `fold_m_tip`, `fold_m_without_merges`
//
// The shipping functions are not themselves verified; they are tested against
// these properties (`crates/omoplata-store/src/batch.rs` tests,
// `crates/omoplata-cli/tests/git_roundtrip.rs`). No `assume`, `admit`, or
// `external_body` appears in this file.

use vstd::prelude::*;

verus! {

// ===== Batched object publication (#31) ===================================
//
// An object id is an opaque int. `staged` holds temp files whose bytes may not
// be on disk yet; `durable` holds ids whose bytes are on stable storage;
// `visible` holds ids published under their content address.

pub struct Store {
    pub staged: Set<int>,
    pub durable: Set<int>,
    pub visible: Set<int>,
}

pub open spec fn inv(s: Store) -> bool {
    s.visible.subset_of(s.durable)
}

// `ObjectBatch::write`: stage a temp file. Nothing becomes visible.
pub open spec fn stage(s: Store, id: int) -> Store {
    Store { staged: s.staged.insert(id), ..s }
}

// The first barrier in `ObjectBatch::commit`: every staged file is durable.
pub open spec fn barrier(s: Store) -> Store {
    Store { durable: s.durable.union(s.staged), ..s }
}

// A rename in `ObjectBatch::commit`. The implementation renames only after the
// barrier, which is exactly this precondition.
pub open spec fn publish_pre(s: Store, id: int) -> bool {
    s.durable.contains(id)
}

pub open spec fn publish(s: Store, id: int) -> Store {
    Store { visible: s.visible.insert(id), ..s }
}

// A crash at any point: unsynced temp files are lost, and renames that the
// second barrier did not cover may be lost too (`lost` is any set of them).
pub open spec fn crash(s: Store, lost: Set<int>) -> Store {
    Store { staged: Set::empty(), durable: s.durable, visible: s.visible.difference(lost) }
}

pub proof fn batch_invariant_initial()
    ensures inv(Store { staged: Set::empty(), durable: Set::empty(), visible: Set::empty() }),
{
}

pub proof fn batch_invariant_stage(s: Store, id: int)
    requires inv(s),
    ensures inv(stage(s, id)),
{
}

pub proof fn batch_invariant_barrier(s: Store)
    requires inv(s),
    ensures inv(barrier(s)),
{
}

pub proof fn batch_invariant_publish(s: Store, id: int)
    requires inv(s), publish_pre(s, id),
    ensures inv(publish(s, id)),
{
}

pub proof fn batch_invariant_crash(s: Store, lost: Set<int>)
    requires inv(s),
    ensures inv(crash(s, lost)),
{
}

// Staging alone never publishes: a reader cannot observe a staged object.
pub proof fn stage_publishes_nothing(s: Store, id: int)
    ensures stage(s, id).visible == s.visible,
{
}

// A whole commit of one staged object, barrier then rename, keeps B1 and makes
// the object visible.
pub proof fn commit_one(s: Store, id: int)
    requires inv(s),
    ensures
        publish_pre(barrier(stage(s, id)), id),
        inv(publish(barrier(stage(s, id)), id)),
        publish(barrier(stage(s, id)), id).visible.contains(id),
{
}

// ===== The omo -> git bridge (#34) =========================================
//
// A trunk state (an omo tree) is an opaque int; trunk history `h` is the
// sequence of states in op-log order; the bridged chain `c` is the sequence of
// trees of the git commits the bridge wrote, oldest first, each the parent of
// the next. The branch points at the chain's last element.

// One trunk state: append a commit unless it repeats the current tip.
pub open spec fn step(c: Seq<int>, x: int) -> Seq<int> {
    if c.len() > 0 && c.last() == x { c } else { c.push(x) }
}

// A bridge run over the new part of trunk history.
pub open spec fn fold(c: Seq<int>, h: Seq<int>) -> Seq<int>
    decreases h.len(),
{
    if h.len() == 0 { c } else { step(fold(c, h.drop_last()), h.last()) }
}

pub open spec fn is_prefix(a: Seq<int>, b: Seq<int>) -> bool {
    a.len() <= b.len() && b.subrange(0, a.len() as int) =~= a
}

pub open spec fn no_stutter(c: Seq<int>) -> bool {
    forall|i: int| 0 <= i < c.len() - 1 ==> #[trigger] c[i] != c[i + 1]
}

proof fn prefix_trans(a: Seq<int>, b: Seq<int>, c: Seq<int>)
    requires is_prefix(a, b), is_prefix(b, c),
    ensures is_prefix(a, c),
{
    assert(c.subrange(0, a.len() as int) =~= b.subrange(0, a.len() as int));
}

proof fn step_extends(c: Seq<int>, x: int)
    ensures is_prefix(c, step(c, x)),
{
    if !(c.len() > 0 && c.last() == x) {
        assert(c.push(x).subrange(0, c.len() as int) =~= c);
    } else {
        assert(c.subrange(0, c.len() as int) =~= c);
    }
}

// G1: a run only appends.
pub proof fn fold_extends(c: Seq<int>, h: Seq<int>)
    ensures is_prefix(c, fold(c, h)),
    decreases h.len(),
{
    if h.len() == 0 {
        assert(c.subrange(0, c.len() as int) =~= c);
    } else {
        fold_extends(c, h.drop_last());
        step_extends(fold(c, h.drop_last()), h.last());
        prefix_trans(c, fold(c, h.drop_last()), fold(c, h));
    }
}

// G2: after a run over a non-empty history, the branch tip is trunk's latest
// state.
pub proof fn fold_tip(c: Seq<int>, h: Seq<int>)
    requires h.len() > 0,
    ensures fold(c, h).len() > 0, fold(c, h).last() == h.last(),
{
}

// G3: a run never writes a commit identical to its parent.
pub proof fn fold_no_stutter(c: Seq<int>, h: Seq<int>)
    requires no_stutter(c),
    ensures no_stutter(fold(c, h)),
    decreases h.len(),
{
    if h.len() > 0 {
        fold_no_stutter(c, h.drop_last());
        let p = fold(c, h.drop_last());
        let x = h.last();
        if !(p.len() > 0 && p.last() == x) {
            let q = p.push(x);
            assert forall|i: int| 0 <= i < q.len() - 1 implies #[trigger] q[i] != q[i + 1] by {
                if i < p.len() - 1 {
                    assert(q[i] == p[i]);
                    assert(q[i + 1] == p[i + 1]);
                } else {
                    assert(i == p.len() - 1);
                    assert(q[i] == p.last());
                    assert(q[i + 1] == x);
                }
            }
        }
    }
}

// G4: running the bridge after each landing, or once after many, writes the
// same chain.
pub proof fn fold_concat(c: Seq<int>, h1: Seq<int>, h2: Seq<int>)
    ensures fold(c, h1 + h2) == fold(fold(c, h1), h2),
    decreases h2.len(),
{
    if h2.len() == 0 {
        assert(h1 + h2 =~= h1);
    } else {
        assert((h1 + h2).drop_last() =~= h1 + h2.drop_last());
        assert((h1 + h2).last() == h2.last());
        fold_concat(c, h1, h2.drop_last());
    }
}

// The bridge's persisted state: the chain written so far and how much of trunk
// history it covers (`BridgeState::seq` is the last covered op).
pub struct Bridge {
    pub chain: Seq<int>,
    pub covered: nat,
}

pub open spec fn run(b: Bridge, h: Seq<int>) -> Bridge
    recommends b.covered <= h.len(),
{
    Bridge { chain: fold(b.chain, h.subrange(b.covered as int, h.len() as int)), covered: h.len() }
}

// G5: a second run with no new trunk history changes nothing.
pub proof fn bridge_idempotent(b: Bridge, h: Seq<int>)
    requires b.covered <= h.len(),
    ensures run(run(b, h), h) == run(b, h),
{
    let once = run(b, h);
    assert(h.subrange(h.len() as int, h.len() as int) =~= Seq::<int>::empty());
    assert(fold(once.chain, Seq::<int>::empty()) == once.chain);
}

// G1 + G4 at the level of runs: as trunk history grows (h is a prefix of h2),
// each run fast-forwards the branch, and two runs equal one.
pub proof fn bridge_runs_compose(b: Bridge, h: Seq<int>, h2: Seq<int>)
    requires b.covered <= h.len(), is_prefix(h, h2),
    ensures
        is_prefix(run(b, h).chain, run(run(b, h), h2).chain),
        run(run(b, h), h2) == run(b, h2),
{
    let a = h.subrange(b.covered as int, h.len() as int);
    let rest = h2.subrange(h.len() as int, h2.len() as int);
    fold_extends(run(b, h).chain, rest);
    assert(h2.subrange(b.covered as int, h2.len() as int) =~= a + rest);
    fold_concat(b.chain, a, rest);
}

// ===== Merging diverged git work into trunk (ADR-0014) =======================
//
// A path's content in one tree is `Option<int>`: `None` when the path is
// absent. `merge3` is the per-path decision `tree_merge::trivial` makes;
// `None` means both sides changed the path differently and a driver (through
// the kernel gate, model C1-C4) must decide.

pub open spec fn merge3(b: Option<int>, o: Option<int>, t: Option<int>) -> Option<Option<int>> {
    if o == t || t == b {
        Some(o)
    } else if o == b {
        Some(t)
    } else {
        None
    }
}

// T1: if only theirs (git) changed a path, the merge is theirs, deletions
// included; if only ours (omo) changed it, the merge is ours.
pub proof fn t1_one_sided(b: Option<int>, o: Option<int>, t: Option<int>)
    ensures
        o == b ==> merge3(b, o, t) == Some(t),
        t == b ==> merge3(b, o, t) == Some(o),
{
}

// T1, stated as "no dropped edit": whenever a path merges without a driver, a
// change either side made is in the result.
pub proof fn t1_changes_reach_the_result(b: Option<int>, o: Option<int>, t: Option<int>)
    requires merge3(b, o, t).is_some(),
    ensures
        t != b ==> merge3(b, o, t) == Some(t),
        o != b ==> merge3(b, o, t) == Some(o),
{
}

// T2: swapping the sides never changes whether, or how, a path merges.
pub proof fn t2_symmetric(b: Option<int>, o: Option<int>, t: Option<int>)
    ensures merge3(b, o, t) == merge3(b, t, o),
{
}

// A whole tree: path -> content.
pub open spec fn merge_tree(
    b: spec_fn(int) -> Option<int>,
    o: spec_fn(int) -> Option<int>,
    t: spec_fn(int) -> Option<int>,
) -> spec_fn(int) -> Option<Option<int>> {
    |p: int| merge3(b(p), o(p), t(p))
}

// T3: when git has nothing new (theirs is the base), the merge is ours on every
// path, with no driver call; and the other way round.
pub proof fn t3_nothing_new(b: spec_fn(int) -> Option<int>, o: spec_fn(int) -> Option<int>)
    ensures
        forall|p: int| #[trigger] merge_tree(b, o, b)(p) == Some(o(p)),
        forall|p: int| #[trigger] merge_tree(b, b, o)(p) == Some(o(p)),
{
}

// Git ancestry: a commit's ancestor set includes itself and its parents'
// ancestor sets.
pub open spec fn commit_ancestors(c: int, parents: Seq<Set<int>>) -> Set<int>
    decreases parents.len(),
{
    if parents.len() == 0 {
        Set::empty().insert(c)
    } else {
        commit_ancestors(c, parents.drop_last()).union(parents.last())
    }
}

proof fn commit_ancestors_contains_parents(c: int, parents: Seq<Set<int>>, i: int)
    requires 0 <= i < parents.len(),
    ensures parents[i].subset_of(commit_ancestors(c, parents)),
    decreases parents.len(),
{
    if i < parents.len() - 1 {
        commit_ancestors_contains_parents(c, parents.drop_last(), i);
    }
}

proof fn commit_ancestors_contains_self(c: int, parents: Seq<Set<int>>)
    ensures commit_ancestors(c, parents).contains(c),
    decreases parents.len(),
{
    if parents.len() > 0 {
        commit_ancestors_contains_self(c, parents.drop_last());
    }
}

// M1: the bridged merge commit m (parents: the previous bridged commit p and
// the merged git commit g) has every ancestor of p and of g, so moving
// `omo/trunk` from p to m and moving git `main` from g to m are both
// fast-forwards.
pub proof fn m1_merge_fast_forwards_both(m: int, p: Set<int>, g: Set<int>)
    ensures
        p.subset_of(commit_ancestors(m, seq![p, g])),
        g.subset_of(commit_ancestors(m, seq![p, g])),
        commit_ancestors(m, seq![p, g]).contains(m),
{
    commit_ancestors_contains_parents(m, seq![p, g], 0);
    commit_ancestors_contains_parents(m, seq![p, g], 1);
    commit_ancestors_contains_self(m, seq![p, g]);
}

// The bridge with merge states: a merge state always writes a commit (it adds
// the git parent even when the tree repeats); any other state is `step`.
pub open spec fn step_m(c: Seq<int>, x: int, merge: bool) -> Seq<int> {
    if merge { c.push(x) } else { step(c, x) }
}

pub open spec fn fold_m(c: Seq<int>, h: Seq<(int, bool)>) -> Seq<int>
    decreases h.len(),
{
    if h.len() == 0 { c } else { step_m(fold_m(c, h.drop_last()), h.last().0, h.last().1) }
}

// M2 / G1: a run with merges still only appends.
pub proof fn fold_m_extends(c: Seq<int>, h: Seq<(int, bool)>)
    ensures is_prefix(c, fold_m(c, h)),
    decreases h.len(),
{
    if h.len() == 0 {
        assert(c.subrange(0, c.len() as int) =~= c);
    } else {
        let p = fold_m(c, h.drop_last());
        fold_m_extends(c, h.drop_last());
        if h.last().1 {
            assert(p.push(h.last().0).subrange(0, p.len() as int) =~= p);
        } else {
            step_extends(p, h.last().0);
        }
        prefix_trans(c, p, fold_m(c, h));
    }
}

// M2 / G2: the tip is still trunk's latest state.
pub proof fn fold_m_tip(c: Seq<int>, h: Seq<(int, bool)>)
    requires h.len() > 0,
    ensures fold_m(c, h).len() > 0, fold_m(c, h).last() == h.last().0,
{
}

// M2: with no merge states, the bridge is exactly the bridge of ADR-0012, so
// G3-G5 carry over unchanged.
pub proof fn fold_m_without_merges(c: Seq<int>, h: Seq<(int, bool)>)
    requires forall|i: int| 0 <= i < h.len() ==> !(#[trigger] h[i]).1,
    ensures fold_m(c, h) == fold(c, h.map_values(|e: (int, bool)| e.0)),
    decreases h.len(),
{
    if h.len() > 0 {
        let hd = h.drop_last();
        assert forall|i: int| 0 <= i < hd.len() implies !(#[trigger] hd[i]).1 by {
            assert(hd[i] == h[i]);
        }
        fold_m_without_merges(c, hd);
        assert(h.map_values(|e: (int, bool)| e.0).drop_last() =~= hd.map_values(
            |e: (int, bool)| e.0,
        ));
        assert(!h[h.len() - 1].1);
    }
}

fn main() {
}

} // verus!
