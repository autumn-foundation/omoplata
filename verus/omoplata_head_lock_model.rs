// Machine-checked model of landings that run at the same moment (ADR-0039).
//
// This file is verified by the Verus binary (see `cargo xtask verus verify`), NOT by
// plain `cargo`; like the other models it lives outside the cargo workspace.
//
// A landing reads its queue's merged head, merges an edit onto it and writes the
// result back. `omo` used to read before it took the repository lock. A landing
// that finished in between was then overwritten, with both reporting success.
// Now one hold of the lock covers the read and the write. This model proves, for
// any number of processes and every order of their steps, crashes included:
//
//   HL1  the head is always the landings in log order, each merged onto the one
//        before it, so none is lost -> `hl1_every_run_folds_the_log`
//   HL2  a process that dies while landing changes neither the head nor the log
//        -> `hl2_a_crash_changes_nothing`
//   HL3  the bug: with reads outside the lock there is a run of two landings
//        that ends at a head without the first -> `hl3_a_read_before_the_lock_loses_a_landing`
//
// Heads and edits are opaque ints, and the merge is an uninterpreted function.
// The shipping code (`advance_head` in `crates/omoplata-cli/src/lib.rs`) is not
// itself verified; `crates/omoplata-cli/tests/concurrency.rs` races real
// processes. No `assume`, `admit`, or `external_body` appears in this file.

use vstd::prelude::*;

verus! {

/// `reconcile_core`: the head after merging `edit` onto `head`.
pub uninterp spec fn merge(head: int, edit: int) -> int;

/// The head that the landings `log` lead to, starting from `start`.
pub open spec fn fold(start: int, log: Seq<int>) -> int
    decreases log.len(),
{
    if log.len() == 0 { start } else { merge(fold(start, log.drop_last()), log.last()) }
}

pub struct State {
    pub start: int,
    pub head: int,
    /// The edits landed so far.
    pub log: Seq<int>,
    /// The process that holds the repository lock.
    pub holder: Option<int>,
    /// The head each process has read and not yet used.
    pub read: Map<int, int>,
}

pub enum Step {
    Acquire(int),
    Read(int),
    /// Write the merge of this edit onto the head that was read, and append it
    /// to the log. Both are one atomic rename of the op log.
    Write(int, int),
    /// Let go of the lock, or die: the kernel drops a dead process's `flock`.
    Leave(int),
}

pub open spec fn initial(start: int) -> State {
    State { start, head: start, log: Seq::empty(), holder: None, read: Map::empty() }
}

/// One step. A step that is not possible changes nothing. `locked_reads` is the
/// rule under test: whether a read needs the lock.
pub open spec fn next(s: State, step: Step, locked_reads: bool) -> State {
    match step {
        Step::Acquire(p) => if s.holder is None {
            State { holder: Some(p), ..s }
        } else {
            s
        },
        Step::Read(p) => if !locked_reads || s.holder == Some(p) {
            State { read: s.read.insert(p, s.head), ..s }
        } else {
            s
        },
        Step::Write(p, edit) => if s.holder == Some(p) && s.read.contains_key(p) {
            State {
                head: merge(s.read[p], edit),
                log: s.log.push(edit),
                read: s.read.remove(p),
                ..s
            }
        } else {
            s
        },
        Step::Leave(p) => State {
            holder: if s.holder == Some(p) { None } else { s.holder },
            read: s.read.remove(p),
            ..s
        },
    }
}

pub open spec fn run(s: State, steps: Seq<Step>, locked_reads: bool) -> State
    decreases steps.len(),
{
    if steps.len() == 0 {
        s
    } else {
        next(run(s, steps.drop_last(), locked_reads), steps.last(), locked_reads)
    }
}

/// The head is the fold of the log, and only the lock holder has read a head,
/// which is still the current one.
pub open spec fn inv(s: State) -> bool {
    &&& s.head == fold(s.start, s.log)
    &&& forall|p: int| #[trigger]
        s.read.contains_key(p) ==> s.holder == Some(p) && s.read[p] == s.head
}

// ---------------------------------------------------------------- HL1

pub proof fn step_keeps_inv(s: State, step: Step)
    requires
        inv(s),
    ensures
        inv(next(s, step, true)),
        next(s, step, true).start == s.start,
{
    if let Step::Write(p, edit) = step {
        assert(s.log.push(edit).drop_last() =~= s.log);
    }
}

pub proof fn hl1_every_run_folds_the_log(start: int, steps: Seq<Step>)
    ensures
        ({
            let s = run(initial(start), steps, true);
            inv(s) && s.start == start && s.head == fold(start, s.log)
        }),
    decreases steps.len(),
{
    if steps.len() > 0 {
        hl1_every_run_folds_the_log(start, steps.drop_last());
        step_keeps_inv(run(initial(start), steps.drop_last(), true), steps.last());
    }
}

// ---------------------------------------------------------------- HL2

pub proof fn hl2_a_crash_changes_nothing(s: State, p: int)
    ensures
        next(s, Step::Leave(p), true).head == s.head,
        next(s, Step::Leave(p), true).log == s.log,
        next(s, Step::Leave(p), true).holder != Some(p),
{
}

// ---------------------------------------------------------------- HL3

/// Both processes read, then land one after the other.
pub open spec fn both_read_first(a: int, b: int) -> Seq<Step> {
    seq![
        Step::Read(1),
        Step::Read(2),
        Step::Acquire(1),
        Step::Write(1, a),
        Step::Leave(1),
        Step::Acquire(2),
        Step::Write(2, b),
    ]
}

pub proof fn hl3_a_read_before_the_lock_loses_a_landing(start: int, a: int, b: int)
    ensures
        ({
            let s = run(initial(start), both_read_first(a, b), false);
            s.log =~= seq![a, b] && s.head == merge(start, b)
        }),
{
    let steps = both_read_first(a, b);
    reveal_with_fuel(run, 8);
    assert(steps.drop_last().drop_last().drop_last().drop_last().drop_last().drop_last().drop_last()
        =~= Seq::<Step>::empty());
}

fn main() {}

} // verus!
