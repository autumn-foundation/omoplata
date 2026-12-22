// Machine-checked model of ignore rules in workspace snapshots (ADR-0030).
//
// This file is verified by the Verus binary (see `cargo xtask verus verify`), NOT by
// plain `cargo`; like the other models it lives outside the cargo workspace.
//
// A workspace snapshot records a working copy without asking which files to
// add, so it has to leave out what `.gitignore` names (build output) and still
// keep every file the change already records. This model proves:
//
//   U1  an ignored file that the change does not already track never enters a
//       snapshot -> `u1_*`
//   U2  nothing else is left out: a present file that is tracked, or that no
//       rule ignores, is recorded with its current content -> `u2_*`
//   U3  the pruned directory walk (which skips an ignored directory unless a
//       tracked file lies below it) records exactly the files U1/U2 describe,
//       so pruning is only an optimization -> `u3_*`
//   U4  over any history of edits and snapshots, a path that stays ignored and
//       starts untracked is never recorded -> `u4_*`
//   U5  a checkout deletes only files the outgoing snapshot records, so every
//       deleted file can be restored; an ignored untracked file survives with
//       its content unless the target tree needs its path -> `u5_*`
//   U6  a snapshot right after a checkout is the target tree, as long as the
//       files the checkout left behind are still ignored -> `u6_*`
//
// A path is a sequence of opaque name components. A working copy and a tree
// are maps from file path to opaque content. The rules are an
// uninterpreted predicate on (path, is_dir), so nothing here assumes anything
// about glob matching; a path is ignored when a rule excludes it or any
// directory above it. Empty directories are not modelled.
//
// The shipping functions (`crates/omoplata-work/src/{ignore_rules,workspace}.rs`)
// are not themselves verified; their unit and property tests check the same
// properties. No `assume`, `admit`, or `external_body` appears in this file.

use vstd::prelude::*;

verus! {

pub type Path = Seq<int>;
pub type Files = IMap<Path, int>;
/// `rules(p, is_dir)`: the last matching pattern of the deepest `.gitignore`
/// with a match excludes `p` itself.
pub type Rules = spec_fn(Path, bool) -> bool;

/// Whether a rule excludes one of the first `k` directories on the way to `p`.
pub open spec fn dir_ignored(rules: Rules, p: Path, k: int) -> bool {
    exists|i: int| 1 <= i <= k && #[trigger] rules(p.take(i), true)
}

/// Whether the file `p` is ignored: by its own rule or a directory's.
pub open spec fn ignored(rules: Rules, p: Path) -> bool {
    rules(p, false) || dir_ignored(rules, p, p.len() - 1)
}

/// The admission rule for one file. `known` is the tree of files the change
/// tracks (`tracked` is a Verus keyword).
pub open spec fn admits(rules: Rules, known: Files, p: Path) -> bool {
    known.contains_key(p) || !ignored(rules, p)
}

/// `snapshot_workspace`: the working copy restricted to admitted files.
pub open spec fn snapshot(rules: Rules, known: Files, wc: Files) -> Files {
    wc.restrict(ISet::new(|p: Path| admits(rules, known, p)))
}

// ===== U1 ignored and untracked stays out =================================

pub proof fn u1_ignored_untracked_never_recorded(rules: Rules, known: Files, wc: Files, p: Path)
    requires ignored(rules, p), !known.contains_key(p),
    ensures !snapshot(rules, known, wc).contains_key(p),
{
}

// ===== U2 nothing else is left out ========================================

pub proof fn u2_admitted_recorded_with_content(rules: Rules, known: Files, wc: Files, p: Path)
    requires wc.contains_key(p), known.contains_key(p) || !ignored(rules, p),
    ensures
        snapshot(rules, known, wc).contains_key(p),
        snapshot(rules, known, wc)[p] == wc[p],
{
}

// ===== U3 the pruned walk =================================================

/// Whether the change tracks a file below the directory `d`.
pub open spec fn tracked_below(known: Files, d: Path) -> bool {
    exists|q: Path| #[trigger] known.contains_key(q) && d.len() < q.len() && q.take(d.len() as int) =~= d
}

/// The flag the walk hands down: set once any directory above was ignored.
pub open spec fn walk_flag(rules: Rules, p: Path, k: nat) -> bool
    decreases k,
{
    if k == 0 {
        false
    } else {
        walk_flag(rules, p, (k - 1) as nat) || rules(p.take(k as int), true)
    }
}

/// Whether the walk enters the first `k` directories on the way to `p`. It
/// enters a directory that is not ignored, or that has tracked files below.
pub open spec fn walk_enters(rules: Rules, known: Files, p: Path, k: nat) -> bool
    decreases k,
{
    if k == 0 {
        true
    } else {
        walk_enters(rules, known, p, (k - 1) as nat) && (!walk_flag(rules, p, k) || tracked_below(
            known,
            p.take(k as int),
        ))
    }
}

/// Whether the walk records the file `p` when it is present.
pub open spec fn walk_records(rules: Rules, known: Files, p: Path) -> bool {
    let above = (p.len() - 1) as nat;
    walk_enters(rules, known, p, above) && (known.contains_key(p) || !(walk_flag(rules, p, above)
        || rules(p, false)))
}

proof fn lemma_flag_is_dir_ignored(rules: Rules, p: Path, k: nat)
    ensures walk_flag(rules, p, k) == dir_ignored(rules, p, k as int),
    decreases k,
{
    if k > 0 {
        lemma_flag_is_dir_ignored(rules, p, (k - 1) as nat);
        if rules(p.take(k as int), true) {
            assert(dir_ignored(rules, p, k as int));
        }
        if dir_ignored(rules, p, k as int) {
            let i = choose|i: int| 1 <= i <= k && #[trigger] rules(p.take(i), true);
            if i < k {
                assert(dir_ignored(rules, p, k - 1));
            }
        }
    }
}

proof fn lemma_admitted_is_entered(rules: Rules, known: Files, p: Path, k: nat)
    requires p.len() >= 1, k <= p.len() - 1, admits(rules, known, p),
    ensures walk_enters(rules, known, p, k),
    decreases k,
{
    if k > 0 {
        lemma_admitted_is_entered(rules, known, p, (k - 1) as nat);
        if known.contains_key(p) {
            assert(p.take(p.take(k as int).len() as int) =~= p.take(k as int));
            assert(tracked_below(known, p.take(k as int)));
        } else {
            lemma_flag_is_dir_ignored(rules, p, k);
            if dir_ignored(rules, p, k as int) {
                let i = choose|i: int| 1 <= i <= k && #[trigger] rules(p.take(i), true);
                assert(1 <= i <= p.len() - 1);
                assert(ignored(rules, p));
            }
        }
    }
}

pub proof fn u3_pruned_walk_is_exact(rules: Rules, known: Files, p: Path)
    requires p.len() >= 1,
    ensures walk_records(rules, known, p) == admits(rules, known, p),
{
    lemma_flag_is_dir_ignored(rules, p, (p.len() - 1) as nat);
    if admits(rules, known, p) {
        lemma_admitted_is_entered(rules, known, p, (p.len() - 1) as nat);
    }
}

// ===== U4 histories =======================================================

/// One snapshot of a history: the working copy and the rules in force then.
pub struct Step {
    pub rules: Rules,
    pub wc: Files,
}

/// The change's tree after the first `n` snapshots; each is tracked by the next.
pub open spec fn tip(start: Files, steps: Seq<Step>, n: nat) -> Files
    decreases n,
{
    if n == 0 {
        start
    } else {
        let s = steps[n - 1];
        snapshot(s.rules, tip(start, steps, (n - 1) as nat), s.wc)
    }
}

pub proof fn u4_never_enters_a_history(start: Files, steps: Seq<Step>, n: nat, p: Path)
    requires
        n <= steps.len(),
        !start.contains_key(p),
        forall|i: int| 0 <= i < n ==> ignored((#[trigger] steps[i]).rules, p),
    ensures !tip(start, steps, n).contains_key(p),
    decreases n,
{
    if n > 0 {
        u4_never_enters_a_history(start, steps, (n - 1) as nat, p);
        assert(ignored(steps[n - 1].rules, p));
        u1_ignored_untracked_never_recorded(
            steps[n - 1].rules,
            tip(start, steps, (n - 1) as nat),
            steps[n - 1].wc,
            p,
        );
    }
}

// ===== U5 checkout ========================================================

/// Whether file paths `a` and `b` cannot coexist: one is a directory of the other.
pub open spec fn collides(a: Path, b: Path) -> bool {
    a.len() != b.len() && {
        let k = if a.len() < b.len() { a.len() } else { b.len() } as int;
        a.take(k) =~= b.take(k)
    }
}

/// Whether the target tree needs the path of `p` for itself.
pub open spec fn needed(target: Files, p: Path) -> bool {
    target.contains_key(p) || exists|q: Path| #[trigger] target.contains_key(q) && collides(p, q)
}

/// What a checkout leaves alone: files the outgoing snapshot does not record
/// and the target does not need.
pub open spec fn left_behind(rules: Rules, known: Files, wc: Files, target: Files) -> Files {
    wc.restrict(ISet::new(|p: Path| !admits(rules, known, p) && !needed(target, p)))
}

/// `checkout`: remove what the outgoing snapshot records, then write `target`.
pub open spec fn checkout(rules: Rules, known: Files, wc: Files, target: Files) -> Files {
    left_behind(rules, known, wc, target).union_prefer_right(target)
}

pub proof fn u5_checkout_holds_target(rules: Rules, known: Files, wc: Files, target: Files, p: Path)
    requires target.contains_key(p),
    ensures
        checkout(rules, known, wc, target).contains_key(p),
        checkout(rules, known, wc, target)[p] == target[p],
{
}

pub proof fn u5_deleted_files_are_recorded(rules: Rules, known: Files, wc: Files, target: Files, p: Path)
    requires
        wc.contains_key(p),
        !needed(target, p),
        !checkout(rules, known, wc, target).contains_key(p),
    ensures
        snapshot(rules, known, wc).contains_key(p),
        snapshot(rules, known, wc)[p] == wc[p],
{
}

pub proof fn u5_ignored_survives(rules: Rules, known: Files, wc: Files, target: Files, p: Path)
    requires
        wc.contains_key(p),
        ignored(rules, p),
        !known.contains_key(p),
        !needed(target, p),
    ensures
        checkout(rules, known, wc, target).contains_key(p),
        checkout(rules, known, wc, target)[p] == wc[p],
{
}

// ===== U6 a checkout is clean =============================================

/// `after` is the rule set in force once the target's `.gitignore` files are
/// on disk; it may differ from `before`.
pub proof fn u6_checkout_is_clean(before: Rules, after: Rules, known: Files, wc: Files, target: Files)
    requires
        forall|p: Path| #[trigger] left_behind(before, known, wc, target).contains_key(p) ==> ignored(after, p),
    ensures
        snapshot(after, target, checkout(before, known, wc, target)) =~= target,
{
    let left = left_behind(before, known, wc, target);
    let out = checkout(before, known, wc, target);
    assert forall|p: Path| #[trigger] snapshot(after, target, out).contains_key(p) implies target.contains_key(p) by {
        if !target.contains_key(p) {
            assert(left.contains_key(p));
        }
    }
}

fn main() {}

} // verus!
