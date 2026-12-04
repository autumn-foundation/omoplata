// Machine-checked model of the git round-trip state machines (ADR-0012).
//
// This file is verified by the Verus binary (see `verus/verify.sh`), NOT by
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

fn main() {
}

} // verus!
