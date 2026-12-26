// Machine-checked model of publishing changes to git pull request branches
// (ADR-0037).
//
// This file is verified by the Verus binary (see `cargo xtask verus verify`), NOT by
// plain `cargo`; like the other models it lives outside the cargo workspace.
//
// A publish replaces a branch's content with the changes' edits applied to main.
// Others commit to the branch in git at any time, and `omo git pull` merges what
// they did into a change. This model proves:
//
//   O1  a publish that goes ahead never builds on a branch whose content omo does
//       not hold, unless main has all of it -> `o1_*`
//   O2  a branch only moves forward: the old tip is an ancestor of the new one,
//       so a push needs no force, over every history -> `o2_*`
//   O3  over every history of publishes, pulls, undos and other people's commits,
//       every commit on the branch was seen by the author of the content on top of
//       it: a publish takes nothing off that omo had not taken in -> `o3_*`
//   O4  a refused publish changes nothing -> `o4_*`
//   O5  the published content is the changes' edits and nothing else: main where
//       they did not edit, the edit where only they did -> `o5_*`
//   O6  after an update the change applies to that main exactly, so the conflicts
//       resolved in the workspace are resolved in the branch -> `o6_*`
//   O7  a pull that passes its check publishes what others committed, even if a
//       change above the one it went into makes the edit they took back; one into
//       the top of the stack passes -> `o7_*`
//
// Commits are numbered in the order they are made, and a content is an opaque int.
// O5 to O7 look at one path at a time, as `omoplata_stack_model.rs` does, and
// `drive` is whatever the merge driver makes of a real three-way merge. The
// shipping functions (`plan`, `apply`, `cmd_publish` and `cmd_pull` in
// `crates/omoplata-cli/src/publish.rs`, `rebase_onto` in
// `crates/omoplata-work/src/stack.rs`) are not themselves verified; their tests
// check the same properties. No `assume`, `admit`, or `external_body` appears in
// this file.

use vstd::prelude::*;

verus! {

// ------------------------------------------------------------------ the plan --

pub enum Plan {
    Start,
    Append { merge_main: bool },
    PullFirst,
}

pub struct Tip {
    pub tree: int,
    pub in_main: bool,
    pub has_main: bool,
}

/// `plan`.
pub open spec fn plan(tip: Option<Tip>, held: Option<int>) -> Plan {
    match tip {
        None => Plan::Start,
        Some(tip) => if tip.in_main {
            Plan::Start
        } else if held == Some(tip.tree) {
            Plan::Append { merge_main: !tip.has_main }
        } else {
            Plan::PullFirst
        },
    }
}

pub proof fn o1_only_held_content_is_replaced(tip: Tip, held: Option<int>)
    ensures
        !(plan(Some(tip), held) is PullFirst) ==> tip.in_main || held == Some(tip.tree),
        !tip.in_main && held != Some(tip.tree) ==> plan(Some(tip), held) is PullFirst,
{
}

pub proof fn o1_main_is_merged_exactly_when_the_branch_lacks_it(tip: Tip, held: Option<int>)
    ensures
        plan(Some(tip), held) matches Plan::Append { merge_main } ==> merge_main
            == !tip.has_main,
{
}

// -------------------------------------------------------------- the histories --

/// The branch while its pull request is open, and what omo knows of it.
///
/// `commits` are the branch's own commits, oldest first, each the content it
/// has. `seen[i]` says how many of them the author of commit `i` had taken in
/// when making it.
pub struct State {
    pub commits: Seq<int>,
    pub seen: Seq<nat>,
    /// `git/published/<branch>`: the content omo says it holds, and how many
    /// commits it had taken in when it wrote that.
    pub held: Option<(int, nat)>,
    /// How many commits the changes in omo have taken in.
    pub taken: nat,
    /// The earlier pairs of `held` and `taken`, which an undo goes back to.
    pub log: Seq<(Option<(int, nat)>, nat)>,
}

pub enum Step {
    /// Someone commits `tree` on top of the branch in git.
    Foreign { tree: int },
    /// `omo git publish`, which makes `tree`.
    Publish { tree: int },
    /// `omo git pull`.
    Pull,
    /// `omo op undo`.
    Undo,
}

/// Whether a publish goes ahead: `plan` for a branch that is not in main.
pub open spec fn allowed(s: State) -> bool {
    s.commits.len() == 0 || match s.held {
        Some((tree, _)) => tree == s.commits.last(),
        None => false,
    }
}

pub open spec fn step(s: State, e: Step) -> State {
    match e {
        Step::Foreign { tree } => State {
            commits: s.commits.push(tree),
            seen: s.seen.push(s.commits.len()),
            ..s
        },
        Step::Publish { tree } => if allowed(s) {
            let n = (s.commits.len() + 1) as nat;
            State {
                commits: s.commits.push(tree),
                seen: s.seen.push(s.commits.len()),
                held: Some((tree, n)),
                taken: n,
                log: s.log.push((s.held, s.taken)),
            }
        } else {
            s
        },
        Step::Pull => if s.commits.len() == 0 {
            s
        } else {
            State {
                held: Some((s.commits.last(), s.commits.len())),
                taken: s.commits.len(),
                log: s.log.push((s.held, s.taken)),
                ..s
            }
        },
        Step::Undo => if s.log.len() == 0 {
            s
        } else {
            State { held: s.log.last().0, taken: s.log.last().1, log: s.log.drop_last(), ..s }
        },
    }
}

pub open spec fn run(steps: Seq<Step>) -> State
    decreases steps.len(),
{
    if steps.len() == 0 {
        State { commits: seq![], seen: seq![], held: None, taken: 0, log: seq![] }
    } else {
        step(run(steps.drop_last()), steps.last())
    }
}

/// What omo says it holds is the content of a commit, and the changes have taken
/// in everything up to that commit.
pub open spec fn honest(commits: Seq<int>, held: Option<(int, nat)>, taken: nat) -> bool {
    match held {
        None => true,
        Some((tree, n)) => 0 < n <= commits.len() && commits[n - 1] == tree && taken >= n,
    }
}

pub open spec fn inv(s: State) -> bool {
    &&& s.seen.len() == s.commits.len()
    &&& honest(s.commits, s.held, s.taken)
    &&& forall|i: int|
        0 <= i < s.log.len() ==> honest(s.commits, (#[trigger] s.log[i]).0, s.log[i].1)
}

pub proof fn o2_a_step_only_adds_commits(s: State, e: Step)
    ensures
        s.commits.is_prefix_of(step(s, e).commits),
{
}

pub proof fn o2_a_branch_only_moves_forward(steps: Seq<Step>, more: Seq<Step>)
    ensures
        run(steps).commits.is_prefix_of(run(steps + more).commits),
    decreases more.len(),
{
    if more.len() == 0 {
        assert(steps + more =~= steps);
    } else {
        o2_a_branch_only_moves_forward(steps, more.drop_last());
        assert((steps + more).drop_last() =~= steps + more.drop_last());
        assert((steps + more).last() == more.last());
        let (a, b, c) = (
            run(steps).commits,
            run(steps + more.drop_last()).commits,
            run(steps + more).commits,
        );
        o2_a_step_only_adds_commits(run(steps + more.drop_last()), more.last());
        assert(a =~= c.subrange(0, a.len() as int)) by {
            assert(a =~= b.subrange(0, a.len() as int));
            assert(b =~= c.subrange(0, b.len() as int));
            assert forall|i: int| 0 <= i < a.len() implies a[i] == c[i] by {
                assert(a[i] == b.subrange(0, a.len() as int)[i]);
                assert(b[i] == c.subrange(0, b.len() as int)[i]);
            }
        }
    }
}

proof fn step_keeps_inv(s: State, e: Step)
    requires
        inv(s),
    ensures
        inv(step(s, e)),
{
    let t = step(s, e);
    match e {
        Step::Undo => {
            if s.log.len() > 0 {
                assert(honest(s.commits, s.log[s.log.len() - 1].0, s.log[s.log.len() - 1].1));
            }
        },
        _ => {},
    }
    assert forall|i: int| 0 <= i < t.log.len() implies honest(
        t.commits,
        (#[trigger] t.log[i]).0,
        t.log[i].1,
    ) by {
        if i < s.log.len() {
            assert(t.log[i] == s.log[i]);
            assert(honest(s.commits, s.log[i].0, s.log[i].1));
        }
    }
}

pub proof fn o3_every_history_is_honest(steps: Seq<Step>)
    ensures
        inv(run(steps)),
    decreases steps.len(),
{
    if steps.len() > 0 {
        o3_every_history_is_honest(steps.drop_last());
        step_keeps_inv(run(steps.drop_last()), steps.last());
    }
}

/// When a publish goes ahead, omo had taken in a commit with exactly the content
/// it replaces, so it knew everything that is on the branch.
///
/// That commit need not be the newest: someone may have gone back to it, and
/// then its content is what the branch has.
pub proof fn o3_a_publish_knows_what_it_replaces(steps: Seq<Step>)
    requires
        run(steps).commits.len() > 0,
        allowed(run(steps)),
    ensures
        ({
            let s = run(steps);
            exists|i: int|
                0 <= i < s.taken && i < s.commits.len() && #[trigger] s.commits[i]
                    == s.commits.last()
        }),
{
    o3_every_history_is_honest(steps);
    let s = run(steps);
    match s.held {
        Some((_, n)) => {
            assert(s.commits[n - 1] == s.commits.last());
        },
        None => {},
    }
}

pub proof fn o4_a_refused_publish_changes_nothing(s: State, tree: int)
    requires
        !allowed(s),
    ensures
        step(s, Step::Publish { tree }) == s,
{
}

/// A pull makes the next publish possible.
pub proof fn o4_a_pull_ends_the_refusal(s: State)
    ensures
        allowed(step(s, Step::Pull)),
{
}

// --------------------------------------------------------------- the content --

pub uninterp spec fn drive(base: int, onto: int, tip: int) -> int;

/// `rebase_tree` at one path: the edit `base -> tip` applied to `onto`.
pub open spec fn merge(base: int, onto: int, tip: int) -> int {
    if onto == tip || tip == base {
        onto
    } else if onto == base {
        tip
    } else {
        drive(base, onto, tip)
    }
}

/// `apply`: the edits, bottom first, on top of `main`.
pub open spec fn apply(main: int, edits: Seq<(int, int)>) -> int
    decreases edits.len(),
{
    if edits.len() == 0 {
        main
    } else {
        let (base, tip) = edits.last();
        merge(base, apply(main, edits.drop_last()), tip)
    }
}

pub proof fn o5_a_path_nobody_edited_is_mains(main: int, edits: Seq<(int, int)>)
    requires
        forall|i: int| 0 <= i < edits.len() ==> (#[trigger] edits[i]).0 == edits[i].1,
    ensures
        apply(main, edits) == main,
    decreases edits.len(),
{
    if edits.len() > 0 {
        assert(edits.last() == edits[edits.len() - 1]);
        assert forall|i: int| 0 <= i < edits.drop_last().len() implies (
        #[trigger] edits.drop_last()[i]).0 == edits.drop_last()[i].1 by {
            assert(edits.drop_last()[i] == edits[i]);
        }
        o5_a_path_nobody_edited_is_mains(main, edits.drop_last());
    }
}

/// A whole stack that was made on this main publishes as its top.
pub proof fn o5_a_whole_stack_is_its_top(main: int, edits: Seq<(int, int)>)
    requires
        edits.len() > 0,
        edits[0].0 == main,
        forall|i: int| 0 < i < edits.len() ==> (#[trigger] edits[i]).0 == edits[i - 1].1,
    ensures
        apply(main, edits) == edits.last().1,
    decreases edits.len(),
{
    let rest = edits.drop_last();
    if rest.len() == 0 {
        assert(apply(main, rest) == main);
    } else {
        assert forall|i: int| 0 < i < rest.len() implies (#[trigger] rest[i]).0 == rest[i
            - 1].1 by {
            assert(rest[i] == edits[i]);
            assert(rest[i - 1] == edits[i - 1]);
        }
        assert(rest[0] == edits[0]);
        o5_a_whole_stack_is_its_top(main, rest);
        assert(edits[edits.len() - 1].0 == edits[edits.len() - 2].1);
        assert(rest.last() == edits[edits.len() - 2]);
    }
}

/// After `rebase_onto` the bottom change edits `main` itself. Whatever its author
/// then makes of the merge, conflicts resolved, is what gets published.
pub proof fn o6_after_an_update_the_workspace_is_what_is_published(main: int, resolved: int)
    ensures
        apply(main, seq![(main, resolved)]) == resolved,
{
    let edits = seq![(main, resolved)];
    assert(edits.last() == (main, resolved));
    assert(edits.drop_last().len() == 0);
    assert(apply(main, edits.drop_last()) == main);
}

/// Without edits after it, an update does not change what is published.
pub proof fn o6_an_update_publishes_the_same(floor: int, main: int, tip: int)
    ensures
        apply(main, seq![(main, merge(floor, main, tip))]) == apply(main, seq![(floor, tip)]),
{
    let (a, b) = (seq![(main, merge(floor, main, tip))], seq![(floor, tip)]);
    assert(a.last() == (main, merge(floor, main, tip)));
    assert(b.last() == (floor, tip));
    assert(apply(main, a.drop_last()) == main);
    assert(apply(main, b.drop_last()) == main);
}

/// The check of `cmd_pull`: with `after`, the changes publish the merge of the
/// branch (`theirs`, from `base`) and what they published `before`.
pub open spec fn pull_check(
    main: int,
    before: Seq<(int, int)>,
    after: Seq<(int, int)>,
    base: int,
    theirs: int,
) -> bool {
    apply(main, after) == merge(base, theirs, apply(main, before))
}

/// If nobody edited in omo since, the next publish leaves the branch as it is.
pub proof fn o7_a_checked_pull_publishes_what_others_committed(
    main: int,
    before: Seq<(int, int)>,
    after: Seq<(int, int)>,
    theirs: int,
)
    requires
        pull_check(main, before, after, apply(main, before), theirs),
    ensures
        apply(main, after) == theirs,
{
}

/// Why there is a check: the upper of two changes makes an edit, someone takes it
/// back on the branch, and the pull goes into the lower one. That never had the
/// edit, so nothing changes, and a publish would put the edit back.
pub proof fn o7_without_the_check_an_edit_comes_back(main: int, edit: int)
    requires
        main != edit,
    ensures
        ({
            let stack = seq![(main, main), (main, edit)];
            &&& apply(main, stack) == edit
            &&& merge(edit, main, stack[0].1) == stack[0].1
            &&& !pull_check(main, stack, stack, edit, main)
        }),
{
    let stack = seq![(main, main), (main, edit)];
    assert forall|i: int| 0 < i < stack.len() implies (#[trigger] stack[i]).0 == stack[i
        - 1].1 by {}
    o5_a_whole_stack_is_its_top(main, stack);
    assert(stack.last() == (main, edit));
}

/// A refusal always has a way out: a pull into the top of a stack on this main.
pub proof fn o7_a_pull_into_the_top_passes(
    main: int,
    stack: Seq<(int, int)>,
    base: int,
    theirs: int,
)
    requires
        stack.len() > 0,
        stack[0].0 == main,
        forall|i: int| 0 < i < stack.len() ==> (#[trigger] stack[i]).0 == stack[i - 1].1,
    ensures
        ({
            let (from, tip) = stack.last();
            let after = stack.update(stack.len() - 1, (from, merge(base, theirs, tip)));
            pull_check(main, stack, after, base, theirs)
        }),
{
    let (from, tip) = stack.last();
    let after = stack.update(stack.len() - 1, (from, merge(base, theirs, tip)));
    assert forall|i: int| 0 < i < after.len() implies (#[trigger] after[i]).0 == after[i
        - 1].1 by {
        assert(stack[i].0 == stack[i - 1].1);
    }
    o5_a_whole_stack_is_its_top(main, stack);
    o5_a_whole_stack_is_its_top(main, after);
}

} // verus!

fn main() {}
