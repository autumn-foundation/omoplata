// Machine-checked model of how a landing carries deletions (ADR-0034).
//
// This file is verified by the Verus binary (see `cargo xtask verus verify`), NOT by
// plain `cargo`; like the other models it lives outside the cargo workspace.
//
// A change is a tree. A file its merge base has and it lacks is either deleted
// or was never in its working copy, and only the op log can tell which. This
// model proves:
//
//   F1  a deleted file leaves the head when nobody else changed it, and lands
//       nothing else at that path -> `f1_*`
//   F2  a file the working copy never held stays as the head has it -> `f2_*`
//   F3  no work is lost silently: a file one side deleted and the other changed
//       is refused, in both directions, and a refusal happens only then or
//       when the driver has to decide -> `f3_*`
//   F4  a deletion sticks: re-landing the change keeps the file away, and so
//       does another change that still has its unedited copy -> `f4_*`
//   F5  over every history of checkouts, snapshots, landings and pushes, the
//       tree a deletion is judged by was on disk in the current working copy,
//       so only a file that was there can be deleted -> `f5_*`
//   F6  what `omo status` lists as deleted (Y4 in `omoplata_changes_model.rs`) is
//       exactly what a landing deletes, finds already gone, or refuses -> `f6_*`
//   F7  a backport carries an approval over a deletion only when the source
//       queue's head lost the file too, so a landing took it away -> `f7_*`
//
// A path and a file's content (kind and bytes together) are opaque ints. The
// shipping functions (`change_origin`, `deleted_paths` and `trivial_merge` in
// `crates/omoplata-work/src/relanding.rs`, `record_start` in
// `crates/omoplata-work/src/oplog.rs`, and `reconcile_core` and
// `commutation_witness` in `crates/omoplata-cli/src/lib.rs`) are not themselves verified; their unit and
// property tests check the same properties. No `assume`, `admit`, or
// `external_body` appears in this file.

use vstd::prelude::*;

verus! {

pub type Files = IMap<int, int>;

pub open spec fn at(f: Files, p: int) -> Option<int> {
    if f.contains_key(p) { Some(f[p]) } else { None }
}

/// `deleted_paths`: `held` is a tree the change's working copy had, if one is
/// known.
pub open spec fn deleted(base: Files, change: Files, held: Option<Files>, p: int) -> bool {
    base.contains_key(p) && !change.contains_key(p) && held is Some && held->0.contains_key(p)
}

/// `trivial_merge`: the result when at most one side changed.
pub open spec fn trivial(base: Option<int>, head: Option<int>, change: Option<int>) -> Option<
    Option<int>,
> {
    if head == change || change == base {
        Some(head)
    } else if head == base {
        Some(change)
    } else {
        None
    }
}

pub enum Outcome {
    /// The head has this at the path afterwards.
    Is(Option<int>),
    /// The landing is refused: one side deleted the file, the other changed it.
    Refused,
    /// Both sides have a version; the merge driver decides.
    Driver,
}

/// One path of `reconcile_core`'s fold.
pub open spec fn land_path(
    base: Files,
    head: Files,
    change: Files,
    held: Option<Files>,
    p: int,
) -> Outcome {
    let (b, h, c) = (at(base, p), at(head, p), at(change, p));
    if c is None && !deleted(base, change, held, p) {
        Outcome::Is(h)
    } else {
        match trivial(b, h, c) {
            Some(result) => Outcome::Is(result),
            None => if h is None || c is None { Outcome::Refused } else { Outcome::Driver },
        }
    }
}

// ---------------------------------------------------------------- F1

pub proof fn f1_a_deletion_lands(
    base: Files,
    head: Files,
    change: Files,
    held: Option<Files>,
    p: int,
)
    requires
        deleted(base, change, held, p),
        at(head, p) == at(base, p) || at(head, p) is None,
    ensures
        land_path(base, head, change, held, p) == Outcome::Is(None),
{
}

// ---------------------------------------------------------------- F2

pub proof fn f2_a_file_never_held_stays(
    base: Files,
    head: Files,
    change: Files,
    held: Option<Files>,
    p: int,
)
    requires
        !change.contains_key(p),
        held is None || !held->0.contains_key(p),
    ensures
        land_path(base, head, change, held, p) == Outcome::Is(at(head, p)),
{
}

// ---------------------------------------------------------------- F3

pub proof fn f3_deleting_an_edited_file_is_refused(
    base: Files,
    head: Files,
    change: Files,
    held: Option<Files>,
    p: int,
)
    requires
        deleted(base, change, held, p),
        head.contains_key(p),
        at(head, p) != at(base, p),
    ensures
        land_path(base, head, change, held, p) == Outcome::Refused,
{
}

pub proof fn f3_editing_a_deleted_file_is_refused(
    base: Files,
    head: Files,
    change: Files,
    held: Option<Files>,
    p: int,
)
    requires
        base.contains_key(p),
        !head.contains_key(p),
        change.contains_key(p),
        at(change, p) != at(base, p),
    ensures
        land_path(base, head, change, held, p) == Outcome::Refused,
{
}

pub proof fn f3_only_a_deletion_against_a_change_is_refused(
    base: Files,
    head: Files,
    change: Files,
    held: Option<Files>,
    p: int,
)
    requires
        land_path(base, head, change, held, p) == Outcome::Refused,
    ensures
        base.contains_key(p),
        head.contains_key(p) != change.contains_key(p),
        at(head, p) != at(base, p),
        at(change, p) != at(base, p),
{
}

// ---------------------------------------------------------------- F4

/// Landed, the change diffs from its own tree and held all of it, so landing it
/// again leaves the head alone whatever others did since.
pub proof fn f4_relanding_changes_nothing(head: Files, change: Files, p: int)
    ensures
        land_path(change, head, change, Some(change), p) == Outcome::Is(at(head, p)),
{
}

pub proof fn f4_a_stale_copy_does_not_revive_the_file(
    base: Files,
    head: Files,
    other: Files,
    held: Option<Files>,
    p: int,
)
    requires
        !head.contains_key(p),
        at(other, p) == at(base, p),
    ensures
        land_path(base, head, other, held, p) == Outcome::Is(None),
{
}

// ---------------------------------------------------------------- F5

/// What the op log knows about one change on one queue (`ChangeStart` and the
/// queue's landed ref), and `seen`: every path that was on disk in the current
/// working copy, which the log does not record and the proof tracks.
pub struct History {
    pub tip: Files,
    pub held: Option<Files>,
    /// Whether the change was started over since `landed`, so that it no longer
    /// diffs from it.
    pub restarted: bool,
    pub landed: Option<Files>,
    /// Whether `landed` was landed from the current working copy.
    pub landed_here: bool,
    pub seen: ISet<int>,
}

pub enum Step {
    /// A workspace starts the change over from this tree.
    Checkout(Files),
    /// A workspace carries on with the change in a directory that has this.
    Resume(Files),
    /// The working copy, now this tree, is recorded.
    Snapshot(Files),
    /// The change's tip lands on the queue.
    Land,
    /// The tip is set from outside: a push, or `omo ref set`.
    Outside(Files),
}

pub open spec fn next(s: History, step: Step) -> History {
    match step {
        Step::Checkout(tree) => History {
            tip: tree,
            held: Some(tree),
            restarted: true,
            landed_here: false,
            seen: tree.dom(),
            ..s
        },
        Step::Resume(tree) => History {
            tip: tree,
            held: Some(tree),
            restarted: s.restarted && !s.landed_here,
            landed_here: false,
            seen: tree.dom(),
            ..s
        },
        Step::Snapshot(tree) => History {
            tip: tree,
            held: if s.held is Some { s.held } else { Some(tree) },
            seen: s.seen.union(tree.dom()),
            ..s
        },
        Step::Land => History {
            landed: Some(s.tip),
            landed_here: s.held is Some,
            restarted: s.restarted && s.held is Some,
            ..s
        },
        Step::Outside(tree) => History {
            tip: tree,
            held: None,
            restarted: s.restarted && !s.landed_here,
            landed_here: false,
            seen: ISet::empty(),
            ..s
        },
    }
}

/// `change_origin`: the landed tree to diff from, if that is the base, and the
/// tree deletions are judged by.
pub open spec fn origin(s: History) -> (Option<Files>, Option<Files>) {
    if s.landed is Some && s.landed_here {
        (s.landed, if s.held is Some { s.landed } else { None })
    } else if s.landed is Some && !s.restarted {
        (s.landed, s.held)
    } else {
        (None, s.held)
    }
}

pub open spec fn sound(s: History) -> bool {
    &&& s.held is Some ==> s.held->0.dom().subset_of(s.seen)
    &&& s.held is Some ==> s.tip.dom().subset_of(s.seen)
    &&& s.landed_here ==> s.landed is Some && s.landed->0.dom().subset_of(s.seen)
}

pub open spec fn run(s: History, steps: Seq<Step>) -> History
    decreases steps.len(),
{
    if steps.len() == 0 {
        s
    } else {
        next(run(s, steps.drop_last()), steps.last())
    }
}

/// A change nobody has worked on.
pub open spec fn fresh() -> History {
    History {
        tip: IMap::empty(),
        held: None,
        restarted: false,
        landed: None,
        landed_here: false,
        seen: ISet::empty(),
    }
}

pub proof fn f5_a_step_keeps_it_sound(s: History, step: Step)
    requires
        sound(s),
    ensures
        sound(next(s, step)),
{
}

pub proof fn f5_every_history_is_sound(steps: Seq<Step>)
    ensures
        sound(run(fresh(), steps)),
    decreases steps.len(),
{
    if steps.len() > 0 {
        f5_every_history_is_sound(steps.drop_last());
        f5_a_step_keeps_it_sound(run(fresh(), steps.drop_last()), steps.last());
    }
}

/// Whatever the authoring base, a deleted file was in this working copy.
pub proof fn f5_only_a_file_that_was_there_is_deleted(
    steps: Seq<Step>,
    authored: Files,
    change: Files,
    p: int,
)
    ensures
        ({
            let s = run(fresh(), steps);
            let (landed, held) = origin(s);
            let base = if landed is Some { landed->0 } else { authored };
            deleted(base, change, held, p) ==> s.seen.contains(p)
        }),
{
    f5_every_history_is_sound(steps);
}

/// The other half: a file the working copy landed or started from, and that is
/// in the base, is known to be deleted once it is gone.
pub proof fn f5_a_landed_file_that_is_gone_is_deleted(
    before: Seq<Step>,
    tree: Files,
    after: Files,
    p: int,
)
    requires
        tree.contains_key(p),
        !after.contains_key(p),
    ensures
        ({
            let steps = before.push(Step::Snapshot(tree)).push(Step::Land).push(
                Step::Snapshot(after),
            );
            let (landed, held) = origin(run(fresh(), steps));
            landed == Some(tree) && deleted(tree, after, held, p)
        }),
{
    let s1 = before.push(Step::Snapshot(tree));
    let s2 = s1.push(Step::Land);
    let s3 = s2.push(Step::Snapshot(after));
    assert(s1.drop_last() =~= before);
    assert(s2.drop_last() =~= s1);
    assert(s3.drop_last() =~= s2);
    assert(run(fresh(), s1) == next(run(fresh(), before), Step::Snapshot(tree)));
    assert(run(fresh(), s2) == next(run(fresh(), s1), Step::Land));
    assert(run(fresh(), s3) == next(run(fresh(), s2), Step::Snapshot(after)));
}

/// Carrying on in a filled directory keeps the base and judges deletions by what
/// is in that directory.
pub proof fn f5_resuming_keeps_the_base(s: History, tree: Files)
    ensures
        origin(next(s, Step::Resume(tree))) == (origin(s).0, Some(tree)),
{
}

// ---------------------------------------------------------------- F6

/// What `omo status` reports as deleted, as modelled for Y4.
pub open spec fn status_deleted(base: Files, work: Files, held: ISet<int>, p: int) -> bool {
    at(base, p) != at(work, p) && !(base.contains_key(p) && !work.contains_key(p)
        && !held.contains(p)) && !work.contains_key(p)
}

pub proof fn f6_status_lists_what_landing_deletes(
    base: Files,
    head: Files,
    work: Files,
    held: Files,
    p: int,
)
    ensures
        status_deleted(base, work, held.dom(), p) <==> deleted(base, work, Some(held), p),
        status_deleted(base, work, held.dom(), p) ==> {
            ||| land_path(base, head, work, Some(held), p) == Outcome::Is(None)
            ||| land_path(base, head, work, Some(held), p) == Outcome::Refused
        },
{
}

// ---------------------------------------------------------------- F7

/// One path of `commutation_witness`, for a whole file: may the approval of
/// `reviewed` carry to `current`? `others` is what the other changes landed in
/// the source queue, and `head` is that queue's merged head.
pub open spec fn carries(
    reviewed: Files,
    current: Files,
    others: Files,
    head: Files,
    p: int,
) -> bool {
    ||| at(reviewed, p) == at(current, p)
    ||| {
        &&& at(current, p) == at(others, p)
        &&& !(at(current, p) is None && head.contains_key(p))
    }
}

pub proof fn f7_only_a_landed_deletion_carries(
    reviewed: Files,
    current: Files,
    others: Files,
    head: Files,
    p: int,
)
    ensures
        reviewed.contains_key(p) && !current.contains_key(p) && carries(
            reviewed,
            current,
            others,
            head,
            p,
        ) ==> !head.contains_key(p),
{
}

/// Why the head is needed: a file only this change brought is missing from
/// `others` whether or not its deletion ever landed.
pub proof fn f7_other_landings_alone_do_not_tell(p: int, v: int)
    ensures
        ({
            let reviewed: Files = IMap::empty().insert(p, v);
            let none: Files = IMap::empty();
            &&& !carries(reviewed, none, none, reviewed, p)
            &&& carries(reviewed, none, none, none, p)
        }),
{
}

fn main() {
}

} // verus!
