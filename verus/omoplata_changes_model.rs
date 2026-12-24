// Machine-checked model of what `omo status` and `omo diff` report (ADR-0033).
//
// This file is verified by the Verus binary (see `cargo xtask verus verify`), NOT by
// plain `cargo`; like the other models it lives outside the cargo workspace.
//
// Both commands compare the working copy with the change's landing base. This
// model proves:
//
//   Y1  nothing is reported exactly when the working copy equals the base, up to
//       base files the workspace never held -> `y1_*`
//   Y2  the report is complete: applying it to the base, and dropping the files
//       the workspace never held, gives the working copy -> `y2_*`
//   Y3  skipping a directory whose two subtrees have one id loses no change,
//       given that equal ids mean equal content -> `y3_*`
//   Y4  a base file missing from the working copy is reported as deleted or
//       counted as never held, never both and never neither; a deletion always
//       names a file the workspace held -> `y4_*`
//   Y5  right after a landing the report is empty, and after an edit it is
//       exactly that edit, whatever else landed -> `y5_*`
//
// A path is a sequence of opaque name components and a tree is a map from path
// to opaque content (a file's kind and bytes together). Empty directories are
// not modelled. The shipping functions (`crates/omoplata-work/src/changes.rs`)
// are not themselves verified; their unit and property tests check the same
// properties. No `assume`, `admit`, or `external_body` appears in this file.

use vstd::prelude::*;

verus! {

pub type Path = Seq<int>;
pub type Files = IMap<Path, int>;

/// The content at `p`, if there is a file.
pub open spec fn at(f: Files, p: Path) -> Option<int> {
    if f.contains_key(p) { Some(f[p]) } else { None }
}

/// `diff_trees`: `p` differs between the two trees.
pub open spec fn differs(old: Files, new: Files, p: Path) -> bool {
    at(old, p) != at(new, p)
}

/// `never_held`: a base file that is in neither the working copy nor any tree
/// the workspace is known to have had.
pub open spec fn never_held(base: Files, work: Files, held: ISet<Path>, p: Path) -> bool {
    base.contains_key(p) && !work.contains_key(p) && !held.contains(p)
}

/// `changes`: what is reported for the workspace.
pub open spec fn reported(base: Files, work: Files, held: ISet<Path>, p: Path) -> bool {
    differs(base, work, p) && !never_held(base, work, held, p)
}

pub open spec fn deleted(base: Files, work: Files, held: ISet<Path>, p: Path) -> bool {
    reported(base, work, held, p) && !work.contains_key(p)
}

// ---------------------------------------------------------------- Y1

pub proof fn y1_empty_report_iff_unchanged(base: Files, work: Files, held: ISet<Path>)
    ensures
        (forall|p: Path| #![auto] !reported(base, work, held, p)) <==> (forall|p: Path| #![auto]
            at(base, p) == at(work, p) || never_held(base, work, held, p)),
{
    if forall|p: Path| #![auto] !reported(base, work, held, p) {
        assert forall|p: Path| #![auto] at(base, p) == at(work, p) || never_held(base, work, held, p) by {
            assert(!reported(base, work, held, p));
        }
    }
    if forall|p: Path| #![auto] at(base, p) == at(work, p) || never_held(base, work, held, p) {
        assert forall|p: Path| #![auto] !reported(base, work, held, p) by {
            assert(at(base, p) == at(work, p) || never_held(base, work, held, p));
        }
    }
}

/// When every base file was held, as for a change that has landed, an empty
/// report means the trees are equal.
pub proof fn y1_all_held_empty_report_is_equality(base: Files, work: Files, held: ISet<Path>)
    requires
        forall|p: Path| #![auto] base.contains_key(p) ==> held.contains(p),
        forall|p: Path| #![auto] !reported(base, work, held, p),
    ensures
        base =~= work,
{
    assert forall|p: Path| #![auto] at(base, p) == at(work, p) by {
        assert(!reported(base, work, held, p));
    }
    assert forall|p: Path| #![auto] base.contains_key(p) <==> work.contains_key(p) by {
        assert(at(base, p) == at(work, p));
    }
    assert forall|p: Path| #![auto] base.contains_key(p) implies base[p] == work[p] by {
        assert(at(base, p) == at(work, p));
    }
}

// ---------------------------------------------------------------- Y2

/// The base with every reported path set to its new state and every
/// never-held path dropped.
pub open spec fn replay(base: Files, work: Files, held: ISet<Path>, p: Path) -> Option<int> {
    if never_held(base, work, held, p) {
        None
    } else if reported(base, work, held, p) {
        at(work, p)
    } else {
        at(base, p)
    }
}

pub proof fn y2_report_rebuilds_the_working_copy(
    base: Files,
    work: Files,
    held: ISet<Path>,
    p: Path,
)
    ensures
        replay(base, work, held, p) == at(work, p),
{
}

// ---------------------------------------------------------------- Y3

/// The files below the directory `d`, by their path from `d`.
pub open spec fn below(f: Files, d: Path) -> Files {
    IMap::new(|p: Path| f.contains_key(d + p), |p: Path| f[d + p])
}

pub proof fn y3_equal_subtrees_hide_no_change(
    id: spec_fn(Files) -> int,
    old: Files,
    new: Files,
    d: Path,
    p: Path,
)
    requires
        forall|a: Files, b: Files| #[trigger] id(a) == #[trigger] id(b) ==> a == b,
        id(below(old, d)) == id(below(new, d)),
    ensures
        !differs(old, new, d + p),
{
    let (a, b) = (below(old, d), below(new, d));
    assert(a == b);
    assert(a.contains_key(p) == old.contains_key(d + p));
    assert(b.contains_key(p) == new.contains_key(d + p));
    if old.contains_key(d + p) {
        assert(a[p] == old[d + p]);
        assert(b[p] == new[d + p]);
    }
}

// ---------------------------------------------------------------- Y4

pub proof fn y4_missing_file_is_accounted_for_once(
    base: Files,
    work: Files,
    held: ISet<Path>,
    p: Path,
)
    requires
        base.contains_key(p),
        !work.contains_key(p),
    ensures
        deleted(base, work, held, p) != never_held(base, work, held, p),
{
}

pub proof fn y4_deletion_was_held(base: Files, work: Files, held: ISet<Path>, p: Path)
    requires
        deleted(base, work, held, p),
    ensures
        base.contains_key(p),
        held.contains(p),
{
}

// ---------------------------------------------------------------- Y5

/// A queue: its merged head, and each landed change's landed tree.
pub struct Queue {
    pub head: Files,
    pub landed: IMap<int, Files>,
}

/// Landing change `c` with content `work` moves the head to some merge result
/// and records the landed tree.
pub open spec fn land(q: Queue, c: int, work: Files, merged: Files) -> Queue {
    Queue { head: merged, landed: q.landed.insert(c, work) }
}

pub proof fn y5_nothing_to_report_after_landing(
    q: Queue,
    c: int,
    other: int,
    work: Files,
    theirs: Files,
    m1: Files,
    m2: Files,
    p: Path,
)
    requires
        c != other,
    ensures
        ({
            let after = land(land(q, c, work, m1), other, theirs, m2);
            !reported(after.landed[c], work, after.landed[c].dom(), p)
        }),
{
}

pub proof fn y5_an_edit_after_landing_is_the_whole_report(
    q: Queue,
    c: int,
    work: Files,
    merged: Files,
    edited: Path,
    v: int,
    p: Path,
)
    requires
        at(work, edited) != Some(v),
    ensures
        ({
            let base = land(q, c, work, merged).landed[c];
            reported(base, work.insert(edited, v), base.dom(), p) <==> p == edited
        }),
{
}

fn main() {
}

} // verus!
