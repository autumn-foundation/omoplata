// Machine-checked model of stacks of changes and the saved change graph
// (ADR-0035, invariant I6).
//
// This file is verified by the Verus binary (see `cargo xtask verus verify`), NOT by
// plain `cargo`; like the other models it lives outside the cargo workspace.
//
// A stack is a chain of edits, each from the tree below it (`base`) to its own
// (`tip`). Every edit keeps the version its author wrote (`from`, `to`), and a
// replay is a merge of that version onto the tree below. This model proves:
//
//   J1  no revision is orphaned: every superseded revision, folded ones
//       included, names a revision that exists and is newer, so following the
//       edges ends at a current revision (I6) -> `j1_*`
//   J2  the parents of the saved graph always form separate chains: one parent,
//       one child, no cycle -> `j2_*`
//   J3  every verb leaves a stack that is in step, with the changes it should
//       have -> `j3_*`
//   J4  no verb but an amend changes the tree at the top, so what the stack does
//       as a whole stays the same -> `j4_*`
//   J5  swapping two changes that edit different files, twice, is the identity
//       -> `j5_*`
//   J6  where a stack ends up depends on what its authors wrote and not on the
//       route: amending a lower change and taking it back restores every change
//       above, conflicts or not -> `j6_*`
//   J7  landing a change lands its own edits: none of the change below it when
//       that has not landed, all of the stack when every change lands, whichever
//       of two lands first, and nothing at all when only the changes below it
//       moved -> `j7_*`
//   J8  undoing back to an operation restores exactly the state after it, over
//       every log, undone undos included -> `j8_*`
//   J9  an undo never makes two workspaces editors of one stack: it is refused if
//       it would, and one that is not refused adds no such pair -> `j9_*`
//   J10 a change starts where the operation in effect that made it says, even if
//       its name was used before, and going back brings an old start back
//       -> `j10_*`
//
// J3-J7 look at one path at a time: a tree is the content at that path, an
// opaque int, and `drive` is whatever the merge driver makes of a real three-way
// merge. The shipping functions (`crates/omoplata-work/src/stack.rs`,
// `change_graph.rs` and `oplog.rs`, `stacked_base` and `below_landed` in
// `crates/omoplata-cli/src/stack.rs`) are not themselves verified; their unit
// and property tests check the same properties. No `assume`, `admit`, or
// `external_body` appears in this file.

use vstd::prelude::*;

verus! {

// ---------------------------------------------------------------- the merge --

/// What the merge driver makes of a path both sides changed: a merge or a
/// conflict value.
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

// --------------------------------------------------------------- the stacks --

pub struct Entry {
    pub change: int,
    pub base: int,
    pub tip: int,
    /// The edit as its author made it (`StackEntry::source`, or `base -> tip`).
    pub from: int,
    pub to: int,
}

pub type Stack = Seq<Entry>;

/// Each change edits the tree of the one below.
pub open spec fn in_step(s: Stack) -> bool {
    forall|i: int| 1 <= i < s.len() ==> (#[trigger] s[i]).base == s[i - 1].tip
}

/// Each change is a replay of what its author wrote.
pub open spec fn faithful(s: Stack) -> bool {
    forall|i: int| 0 <= i < s.len() ==> is_replay(#[trigger] s[i])
}

pub open spec fn is_replay(e: Entry) -> bool {
    e.tip == merge(e.from, e.base, e.to)
}

pub open spec fn authored(change: int, base: int, tip: int) -> Entry {
    Entry { change, base, tip, from: base, to: tip }
}

pub open spec fn replay(e: Entry, onto: int) -> Entry {
    Entry { base: onto, tip: merge(e.from, onto, e.to), ..e }
}

/// `sync`: replay every change onto the one below, bottom up.
pub open spec fn sync(s: Stack) -> Stack
    decreases s.len(),
{
    if s.len() <= 1 {
        s
    } else {
        let below = sync(s.drop_last());
        below.push(replay(s.last(), below.last().tip))
    }
}

/// An edit of change `at` to `tip`.
pub open spec fn amend(s: Stack, at: int, tip: int) -> Stack {
    s.update(at, authored(s[at].change, s[at].base, tip))
}

/// `insert`: an empty change right above `at`.
pub open spec fn insert(s: Stack, at: int, change: int) -> Stack {
    s.insert(at + 1, authored(change, s[at].tip, s[at].tip))
}

/// `fold`: merge `at` into the change below it.
pub open spec fn fold(s: Stack, at: int) -> Stack {
    s.remove(at).update(at - 1, authored(s[at - 1].change, s[at - 1].base, s[at].tip))
}

/// `split`: `at` keeps the edits that lead to `part`.
pub open spec fn split(s: Stack, at: int, part: int, rest: int) -> Stack {
    s.update(at, authored(s[at].change, s[at].base, part)).insert(
        at + 1,
        authored(rest, part, s[at].tip),
    )
}

/// `reorder`: swap `at` and `at + 1`. `whole` says that replaying the lower
/// change on top gives the pair's old tree at every path, not just this one.
pub open spec fn reorder(s: Stack, at: int, whole: bool) -> Stack {
    let down = replay(s[at + 1], s[at].base);
    let again = replay(s[at], down.tip);
    let up = if whole {
        again
    } else {
        authored(s[at].change, down.tip, s[at + 1].tip)
    };
    s.update(at, down).update(at + 1, up)
}

pub open spec fn whole_is_right(s: Stack, at: int, whole: bool) -> bool {
    let down = replay(s[at + 1], s[at].base);
    whole ==> replay(s[at], down.tip).tip == s[at + 1].tip
}

/// `absorb`: the changes below `at` get the trees `tips`; `at` keeps its own.
pub open spec fn absorb(s: Stack, at: int, tips: Seq<int>) -> Stack {
    Seq::new(
        s.len(),
        |i: int|
            if i > at {
                s[i]
            } else {
                authored(
                    s[i].change,
                    if i == 0 { s[0].base } else { tips[i - 1] },
                    if i == at { s[at].tip } else { tips[i] },
                )
            },
    )
}

pub open spec fn names(s: Stack) -> Seq<int> {
    s.map_values(|e: Entry| e.change)
}

proof fn sync_keeps_shape(s: Stack)
    ensures
        sync(s).len() == s.len(),
        s.len() > 0 ==> sync(s)[0] == s[0],
        forall|i: int|
            0 <= i < s.len() ==> (#[trigger] sync(s)[i]).change == s[i].change && sync(s)[i].from
                == s[i].from && sync(s)[i].to == s[i].to,
    decreases s.len(),
{
    if s.len() > 1 {
        sync_keeps_shape(s.drop_last());
    }
}

pub proof fn j3_sync_brings_a_stack_in_step(s: Stack)
    ensures
        in_step(sync(s)),
        names(sync(s)) =~= names(s),
        faithful(s) ==> faithful(sync(s)),
    decreases s.len(),
{
    sync_keeps_shape(s);
    if s.len() > 1 {
        let init = s.drop_last();
        j3_sync_brings_a_stack_in_step(init);
        sync_keeps_shape(init);
        let below = sync(init);
        let out = sync(s);
        assert(out =~= below.push(replay(s.last(), below.last().tip)));
        assert forall|i: int| 1 <= i < out.len() implies (#[trigger] out[i]).base == out[i
            - 1].tip by {
            if i < below.len() {
                assert(out[i] == below[i]);
                assert(out[i - 1] == below[i - 1]);
            }
        }
        if faithful(s) {
            assert forall|i: int| 0 <= i < init.len() implies is_replay(#[trigger] init[i]) by {
                assert(init[i] == s[i]);
            }
            assert forall|i: int| 0 <= i < out.len() implies is_replay(#[trigger] out[i]) by {
                if i < below.len() {
                    assert(out[i] == below[i]);
                }
            }
        }
    }
}

pub proof fn j3_verbs_keep_a_stack_in_step(
    s: Stack,
    at: int,
    x: int,
    rest: int,
    whole: bool,
    tips: Seq<int>,
)
    requires
        in_step(s),
        0 <= at < s.len(),
    ensures
        in_step(insert(s, at, rest)),
        in_step(split(s, at, x, rest)),
        at > 0 ==> in_step(fold(s, at)),
        at + 1 < s.len() && whole_is_right(s, at, whole) ==> in_step(reorder(s, at, whole)),
        tips.len() == at ==> in_step(absorb(s, at, tips)),
{
    let n = insert(s, at, rest);
    assert forall|i: int| 1 <= i < n.len() implies (#[trigger] n[i]).base == n[i - 1].tip by {
        if i > at + 2 {
            assert(n[i] == s[i - 1]);
            assert(n[i - 1] == s[i - 2]);
        } else if i == at + 2 {
            assert(n[i] == s[at + 1]);
        } else if i <= at {
            assert(n[i] == s[i]);
        }
    }
    let p = split(s, at, x, rest);
    assert forall|i: int| 1 <= i < p.len() implies (#[trigger] p[i]).base == p[i - 1].tip by {
        if i > at + 2 {
            assert(p[i] == s[i - 1]);
            assert(p[i - 1] == s[i - 2]);
        } else if i == at + 2 {
            assert(p[i] == s[at + 1]);
        } else if i <= at {
            assert(p[i].base == s[i].base);
        }
    }
    if at > 0 {
        let f = fold(s, at);
        assert forall|i: int| 1 <= i < f.len() implies (#[trigger] f[i]).base == f[i - 1].tip by {
            if i > at {
                assert(f[i] == s[i + 1]);
                assert(f[i - 1] == s[i]);
            } else if i == at {
                assert(f[i] == s[at + 1]);
            } else {
                assert(f[i].base == s[i].base);
                assert(f[i - 1] == s[i - 1]);
            }
        }
    }
    if at + 1 < s.len() && whole_is_right(s, at, whole) {
        let r = reorder(s, at, whole);
        assert forall|i: int| 1 <= i < r.len() implies (#[trigger] r[i]).base == r[i - 1].tip by {
            if i > at + 2 {
                assert(r[i] == s[i]);
            } else if i == at + 2 {
                assert(r[i] == s[i]);
                assert(s[i].base == s[at + 1].tip);
            } else if i == at {
                assert(s[i].base == s[i - 1].tip);
            } else if i < at {
                assert(r[i] == s[i]);
            }
        }
    }
    if tips.len() == at {
        let a = absorb(s, at, tips);
        assert forall|i: int| 1 <= i < a.len() implies (#[trigger] a[i]).base == a[i - 1].tip by {
            if i > at {
                assert(a[i] == s[i]);
            }
        }
    }
}

/// The names: a new change goes above `at`, a fold takes `at` out, a reorder
/// swaps the pair, and an absorb leaves them.
pub proof fn j3_verbs_name_the_right_changes(
    s: Stack,
    at: int,
    x: int,
    rest: int,
    whole: bool,
    tips: Seq<int>,
)
    requires
        0 <= at < s.len(),
    ensures
        names(insert(s, at, rest)) =~= names(s).insert(at + 1, rest),
        names(split(s, at, x, rest)) =~= names(s).insert(at + 1, rest),
        at > 0 ==> names(fold(s, at)) =~= names(s).remove(at),
        at + 1 < s.len() ==> names(reorder(s, at, whole)) =~= names(s).update(
            at,
            s[at + 1].change,
        ).update(at + 1, s[at].change),
        names(absorb(s, at, tips)) =~= names(s),
{
}

pub proof fn j4_verbs_keep_the_top_tree(
    s: Stack,
    at: int,
    x: int,
    rest: int,
    whole: bool,
    tips: Seq<int>,
)
    requires
        0 <= at < s.len(),
    ensures
        insert(s, at, rest).last().tip == s.last().tip,
        split(s, at, x, rest).last().tip == s.last().tip,
        at > 0 ==> fold(s, at).last().tip == s.last().tip,
        at + 1 < s.len() && whole_is_right(s, at, whole) ==> reorder(s, at, whole).last().tip
            == s.last().tip,
        tips.len() == at ==> absorb(s, at, tips).last().tip == s.last().tip,
{
}

/// Nor does a verb touch what is above the changes it works on.
pub proof fn j4_verbs_leave_the_changes_above_alone(s: Stack, at: int, whole: bool, tips: Seq<int>)
    requires
        0 <= at < s.len(),
    ensures
        forall|i: int| at + 1 < i < s.len() ==> #[trigger] reorder(s, at, whole)[i] == s[i],
        forall|i: int| at < i < s.len() ==> #[trigger] absorb(s, at, tips)[i] == s[i],
{
}

/// The two edits do not both touch this path.
pub open spec fn independent(lower: Entry, upper: Entry) -> bool {
    lower.tip == lower.base || upper.tip == upper.base
}

pub open spec fn is_authored(e: Entry) -> bool {
    e.from == e.base && e.to == e.tip
}

pub proof fn j5_swapping_independent_changes_twice_is_the_identity(s: Stack, at: int)
    requires
        in_step(s),
        0 <= at,
        at + 1 < s.len(),
        is_authored(s[at]),
        is_authored(s[at + 1]),
        independent(s[at], s[at + 1]),
    ensures
        whole_is_right(s, at, true),
        whole_is_right(reorder(s, at, true), at, true),
        reorder(reorder(s, at, true), at, true) =~= s,
{
    assert(s[at + 1].base == s[at].tip);
}

/// A stack is determined by its bottom change and what the authors of the
/// others wrote.
pub proof fn j6_a_stack_is_what_its_authors_wrote(a: Stack, b: Stack)
    requires
        in_step(a),
        in_step(b),
        faithful(a),
        faithful(b),
        a.len() == b.len(),
        a.len() > 0 ==> a[0] == b[0],
        forall|i: int|
            0 <= i < a.len() ==> (#[trigger] a[i]).change == b[i].change && a[i].from == b[i].from
                && a[i].to == b[i].to,
    ensures
        a =~= b,
{
    assert forall|i: int| 0 <= i < a.len() implies a[i] == b[i] by {
        j6_step(a, b, i);
    }
}

proof fn j6_step(a: Stack, b: Stack, i: int)
    requires
        in_step(a),
        in_step(b),
        faithful(a),
        faithful(b),
        a.len() == b.len(),
        0 <= i < a.len(),
        a[0] == b[0],
        forall|i: int|
            0 <= i < a.len() ==> (#[trigger] a[i]).change == b[i].change && a[i].from == b[i].from
                && a[i].to == b[i].to,
    ensures
        a[i] == b[i],
    decreases i,
{
    if i > 0 {
        j6_step(a, b, i - 1);
        assert(is_replay(a[i]) && is_replay(b[i]));
    }
}

/// Editing the bottom change and later putting it back restores the whole
/// stack, whatever the merges in between did.
pub proof fn j6_taking_an_amend_back_restores_the_stack(s: Stack, tip: int)
    requires
        in_step(s),
        faithful(s),
        s.len() > 0,
        is_authored(s[0]),
    ensures
        sync(amend(sync(amend(s, 0, tip)), 0, s[0].tip)) =~= s,
{
    let edited = amend(s, 0, tip);
    let there = sync(edited);
    let back = amend(there, 0, s[0].tip);
    let out = sync(back);
    assert forall|i: int| 0 <= i < edited.len() implies is_replay(#[trigger] edited[i]) by {
        if i > 0 {
            assert(edited[i] == s[i]);
        }
    }
    j3_sync_brings_a_stack_in_step(edited);
    sync_keeps_shape(edited);
    assert forall|i: int| 0 <= i < back.len() implies is_replay(#[trigger] back[i]) by {
        if i > 0 {
            assert(back[i] == there[i]);
        }
    }
    j3_sync_brings_a_stack_in_step(back);
    sync_keeps_shape(back);
    assert forall|i: int| 0 <= i < out.len() implies (#[trigger] out[i]).change == s[i].change
        && out[i].from == s[i].from && out[i].to == s[i].to by {
        if i > 0 {
            assert(back[i] == there[i]);
            assert(there[i].from == edited[i].from);
            assert(edited[i] == s[i]);
        }
    }
    j6_a_stack_is_what_its_authors_wrote(out, s);
}

// --------------------------------------------------------------- the landing --

/// `reconcile_core` at one path, for a change whose landing base is the change
/// below it (`stacked_base`).
pub open spec fn land(head: int, e: Entry) -> int {
    merge(e.base, head, e.tip)
}

pub open spec fn land_all(head: int, s: Stack) -> int
    decreases s.len(),
{
    if s.len() == 0 {
        head
    } else {
        land(land_all(head, s.drop_last()), s.last())
    }
}

pub proof fn j7_a_landing_carries_nothing_from_below(head: int, e: Entry)
    requires
        e.tip == e.base,
    ensures
        land(head, e) == head,
{
}

pub proof fn j7_landing_the_whole_stack_gives_its_top(s: Stack)
    requires
        in_step(s),
        s.len() > 0,
    ensures
        land_all(s[0].base, s) == s.last().tip,
    decreases s.len(),
{
    let init = s.drop_last();
    if init.len() > 0 {
        assert(in_step(init)) by {
            assert forall|i: int| 1 <= i < init.len() implies (#[trigger] init[i]).base == init[i
                - 1].tip by {
                assert(init[i] == s[i]);
            }
        }
        j7_landing_the_whole_stack_gives_its_top(init);
        assert(s.last().base == s[s.len() - 2].tip);
    } else {
        assert(land_all(s[0].base, init) == s[0].base);
    }
}

/// Changes that do not touch the same path land in either order.
pub proof fn j7_independent_changes_land_in_any_order(head: int, lower: Entry, upper: Entry)
    requires
        upper.base == lower.tip,
        independent(lower, upper),
    ensures
        land(land(head, lower), upper) == land(land(head, upper), lower),
{
}

/// `below_landed`: a change that lands after the one above it. Both of its sides
/// get the landed change on top.
pub open spec fn land_below(head: int, lower: Entry, upper: Entry) -> int {
    merge(
        merge(upper.base, lower.base, upper.tip),
        head,
        merge(upper.base, lower.tip, upper.tip),
    )
}

/// Two changes land in either order with the same result, the top of the stack,
/// even if the upper one replaces or undoes part of the lower one.
pub proof fn j7_landing_the_lower_change_late_gives_the_top(lower: Entry, upper: Entry)
    requires
        upper.base == lower.tip,
    ensures
        land_below(land(lower.base, upper), lower, upper) == upper.tip,
        land(land(lower.base, lower), upper) == upper.tip,
{
}

/// A landed change whose neighbors below moved: its new landing base is its
/// landing replayed onto the tree below it now, so landing it again does nothing.
pub proof fn j7_a_moved_change_has_nothing_new_to_land(head: int, landed: Entry, onto: int)
    requires
        is_authored(landed),
    ensures
        ({
            let now = replay(landed, onto);
            let base = merge(landed.base, onto, landed.tip);
            merge(base, head, now.tip) == head
        }),
{
}

// ----------------------------------------------------------- the saved graph --

pub struct Node {
    /// The operations that made its revisions, oldest first.
    pub revisions: Seq<int>,
    /// The change it was folded into, and that change's revision.
    pub folded: Option<(int, int)>,
    pub parent: Option<int>,
}

pub type Graph = IMap<int, Node>;

/// A rewrite of one stack by operation `seq` (`OpKind::Restack`; a snapshot is
/// one that touches a single change).
pub struct Restack {
    pub before: Seq<int>,
    pub after: Seq<int>,
    /// Which changes of `after` get a revision.
    pub revised: ISet<int>,
    pub fold: Option<(int, int)>,
}

pub open spec fn node(g: Graph, c: int) -> Node {
    if g.contains_key(c) {
        g[c]
    } else {
        Node { revisions: seq![], folded: None, parent: None }
    }
}

pub open spec fn apply(g: Graph, seq: int, r: Restack) -> Graph {
    IMap::new(
        |c: int| g.contains_key(c) || r.after.contains(c),
        |c: int|
            {
                let old = node(g, c);
                if r.after.contains(c) {
                    let at = r.after.index_of(c);
                    Node {
                        revisions: if r.revised.contains(c) || old.revisions.len() == 0 {
                            old.revisions.push(seq)
                        } else {
                            old.revisions
                        },
                        folded: None,
                        parent: if at > 0 { Some(r.after[at - 1]) } else { None },
                    }
                } else if r.before.contains(c) {
                    Node {
                        parent: None,
                        folded: match r.fold {
                            Some((gone, into)) if gone == c => Some((into, seq)),
                            _ => old.folded,
                        },
                        ..old
                    }
                } else {
                    old
                }
            },
    )
}

/// What the verbs give: a whole stack goes in, distinct changes come out, and
/// a fold goes into a change that gets a revision. The changes that come in are
/// in no other stack.
pub open spec fn valid(g: Graph, r: Restack) -> bool {
    &&& r.after.no_duplicates()
    &&& forall|c: int|
        #![trigger g.contains_key(c)]
        g.contains_key(c) && !r.before.contains(c) && !r.after.contains(c) ==> match g[c].parent {
            Some(p) => !r.before.contains(p) && !r.after.contains(p),
            None => true,
        }
    &&& match r.fold {
        Some((gone, into)) => r.before.contains(gone) && !r.after.contains(gone)
            && r.after.contains(into) && r.revised.contains(into),
        None => true,
    }
}

/// The revision that replaced revision `i` of `c`, if one did.
pub open spec fn superseded_by(g: Graph, c: int, i: int) -> Option<(int, int)> {
    if i + 1 < g[c].revisions.len() {
        Some((c, g[c].revisions[i + 1]))
    } else {
        g[c].folded
    }
}

/// I6, given that the next operation is `next`.
pub open spec fn no_orphans(g: Graph, next: int) -> bool {
    &&& forall|c: int, i: int|
        #![trigger g[c].revisions[i]]
        g.contains_key(c) && 0 <= i < g[c].revisions.len() ==> g[c].revisions[i] < next && (i > 0
            ==> g[c].revisions[i - 1] < g[c].revisions[i])
    &&& forall|c: int|
        #![trigger g[c].folded]
        g.contains_key(c) ==> match g[c].folded {
            Some((into, seq)) => g.contains_key(into) && g[into].revisions.contains(seq) && seq
                < next && forall|i: int|
                0 <= i < g[c].revisions.len() ==> #[trigger] g[c].revisions[i] < seq,
            None => true,
        }
}

pub proof fn j1_a_supersession_edge_goes_to_a_newer_existing_revision(
    g: Graph,
    next: int,
    c: int,
    i: int,
)
    requires
        no_orphans(g, next),
        g.contains_key(c),
        0 <= i < g[c].revisions.len(),
    ensures
        match superseded_by(g, c, i) {
            Some((to, seq)) => g.contains_key(to) && g[to].revisions.contains(seq)
                && g[c].revisions[i] < seq < next,
            None => i == g[c].revisions.len() - 1 && g[c].folded is None,
        },
{
    let _ = g[c].folded;
    if i + 1 < g[c].revisions.len() {
        assert(g[c].revisions[i + 1] == g[c].revisions[i + 1]);
        assert(g[c].revisions.contains(g[c].revisions[i + 1]));
    }
}

pub proof fn j1_every_rewrite_keeps_it(g: Graph, seq: int, r: Restack)
    requires
        no_orphans(g, seq),
        valid(g, r),
    ensures
        no_orphans(apply(g, seq, r), seq + 1),
{
    let h = apply(g, seq, r);
    assert forall|c: int, i: int|
        #![trigger h[c].revisions[i]]
        h.contains_key(c) && 0 <= i < h[c].revisions.len() implies h[c].revisions[i] < seq + 1 && (i
        > 0 ==> h[c].revisions[i - 1] < h[c].revisions[i]) by {
        let old = node(g, c).revisions;
        if i < old.len() {
            assert(h[c].revisions[i] == g[c].revisions[i]);
            if i > 0 {
                assert(h[c].revisions[i - 1] == g[c].revisions[i - 1]);
            }
        } else if i > 0 {
            assert(h[c].revisions[i - 1] == g[c].revisions[i - 1]);
        }
    }
    assert forall|c: int| #![trigger h[c].folded] h.contains_key(c) implies match h[c].folded {
        Some((into, s)) => h.contains_key(into) && h[into].revisions.contains(s) && s < seq + 1
            && forall|i: int| 0 <= i < h[c].revisions.len() ==> #[trigger] h[c].revisions[i] < s,
        None => true,
    } by {
        if let Some((into, s)) = h[c].folded {
            assert(!r.after.contains(c));
            assert(h[c].revisions == g[c].revisions);
            let kept = node(g, into).revisions;
            if s == seq && r.before.contains(c) && r.fold == Some((c, into)) {
                assert(h[into].revisions == kept.push(seq));
                assert(h[into].revisions[kept.len() as int] == seq);
            } else {
                assert(g[c].folded == Some((into, s)));
                let at = choose|k: int| 0 <= k < kept.len() && kept[k] == s;
                assert(h[into].revisions[at] == s);
            }
            assert forall|i: int| 0 <= i < h[c].revisions.len() implies #[trigger] h[c].revisions[i]
                < s by {
                assert(g[c].revisions[i] < seq);
            }
        }
    }
}

/// The parents form chains: `rank` grows from parent to child, so there is no
/// cycle, and no two changes have one parent.
pub open spec fn chains(g: Graph, rank: spec_fn(int) -> int) -> bool {
    &&& forall|c: int|
        #![trigger g[c].parent]
        g.contains_key(c) && g[c].parent is Some ==> g.contains_key(g[c].parent->0) && rank(
            g[c].parent->0,
        ) < rank(c)
    &&& forall|c: int, d: int|
        #![trigger g[c].parent, g[d].parent]
        g.contains_key(c) && g.contains_key(d) && g[c].parent is Some && g[c].parent == g[d].parent
            ==> c == d
}

pub open spec fn rank_after(rank: spec_fn(int) -> int, r: Restack) -> spec_fn(int) -> int {
    |c: int| if r.after.contains(c) { r.after.index_of(c) } else { rank(c) }
}

pub proof fn j2_every_rewrite_keeps_the_chains(
    g: Graph,
    rank: spec_fn(int) -> int,
    seq: int,
    r: Restack,
)
    requires
        chains(g, rank),
        valid(g, r),
    ensures
        chains(apply(g, seq, r), rank_after(rank, r)),
{
    let h = apply(g, seq, r);
    let to = rank_after(rank, r);
    assert forall|c: int| #![trigger h[c].parent] h.contains_key(c) && h[c].parent is Some implies {
        let p = h[c].parent->0;
        h.contains_key(p) && to(p) < to(c) && (r.after.contains(c) <==> r.after.contains(p))
    } by {
        let p = h[c].parent->0;
        if r.after.contains(c) {
            let at = r.after.index_of(c);
            assert(r.after[at] == c);
            assert(p == r.after[at - 1]);
            assert(r.after.contains(p));
            let below = r.after.index_of(p);
            assert(r.after[below] == p);
            assert(below == at - 1);
        } else {
            assert(!r.before.contains(c));
            assert(g.contains_key(c) && g[c].parent == Some(p));
        }
    }
    assert forall|c: int, d: int|
        #![trigger h[c].parent, h[d].parent]
        h.contains_key(c) && h.contains_key(d) && h[c].parent is Some && h[c].parent
            == h[d].parent implies c == d by {
        let p = h[c].parent->0;
        assert(r.after.contains(c) <==> r.after.contains(p));
        assert(r.after.contains(d) <==> r.after.contains(p));
        if r.after.contains(p) {
            let (i, j) = (r.after.index_of(c), r.after.index_of(d));
            assert(r.after[i] == c && r.after[j] == d);
            assert(r.after[i - 1] == p && r.after[j - 1] == p);
            assert(i - 1 == j - 1);
        } else {
            assert(g[c].parent == h[c].parent);
            assert(g[d].parent == h[d].parent);
        }
    }
}

// ------------------------------------------------------------------ the undo --

/// An operation: a mutation, whatever it does, or the undo of an earlier one.
pub enum Op {
    Do(int),
    Undo(int),
}

pub type Log = Seq<Op>;

pub open spec fn well_formed(log: Log) -> bool {
    forall|i: int| #![trigger log[i]] 0 <= i < log.len() ==> match log[i] {
        Op::Undo(t) => 0 <= t < i,
        Op::Do(_) => true,
    }
}

/// `OpLog::active`: in effect unless an odd number of undos in effect name it.
pub open spec fn active(log: Log, i: int) -> bool
    decreases log.len() - i, log.len() - i,
{
    0 <= i < log.len() && !undone(log, i, i + 1)
}

/// Whether an odd number of the undos from `j` on name `i`.
pub open spec fn undone(log: Log, i: int, j: int) -> bool
    decreases log.len() - i, log.len() - j,
{
    if i < j < log.len() {
        undone(log, i, j + 1) != (log[j] == Op::Undo(i) && active(log, j))
    } else {
        false
    }
}

/// What one mutation does to the state (refs and graph).
pub uninterp spec fn act(state: int, what: int) -> int;

/// `fold_refs` and `fold_graph` over the first `n` operations.
pub open spec fn state(log: Log, n: int) -> int
    decreases n,
{
    if n <= 0 {
        0
    } else {
        match log[n - 1] {
            Op::Do(what) if active(log, n - 1) => act(state(log, n - 1), what),
            _ => state(log, n - 1),
        }
    }
}

/// `undo_to`: undo every operation from `n` on, newest first.
pub open spec fn undo_to(log: Log, n: int) -> Log {
    log + Seq::new((log.len() - n) as nat, |k: int| Op::Undo(log.len() - 1 - k))
}

/// The appended undos are in effect, since nothing names them.
proof fn appended_are_active(log: Log, n: int, i: int, j: int)
    requires
        well_formed(log),
        0 <= n <= log.len(),
        log.len() <= i < undo_to(log, n).len(),
        i < j,
    ensures
        !undone(undo_to(log, n), i, j),
    decreases undo_to(log, n).len() - j,
{
    let l = undo_to(log, n);
    if j < l.len() {
        appended_are_active(log, n, i, j + 1);
        assert(l[j] == Op::Undo(log.len() - 1 - (j - log.len())));
    }
}

/// From `j`, among the appended undos, exactly the one for `i` counts.
proof fn appended_undo(log: Log, n: int, i: int, j: int)
    requires
        well_formed(log),
        0 <= n <= log.len(),
        0 <= i < log.len(),
        log.len() <= j,
    ensures
        undone(undo_to(log, n), i, j) == (n <= i && j <= 2 * log.len() - 1 - i),
    decreases undo_to(log, n).len() - j,
{
    let l = undo_to(log, n);
    if j < l.len() {
        appended_undo(log, n, i, j + 1);
        assert(l[j] == Op::Undo(log.len() - 1 - (j - log.len())));
        appended_are_active(log, n, j, j + 1);
        assert(active(l, j));
    }
}

/// Every operation from `n` on is out of effect.
proof fn taken_back(log: Log, n: int, i: int)
    requires
        well_formed(log),
        0 <= n <= i < log.len(),
    ensures
        !active(undo_to(log, n), i),
    decreases log.len() - i, 1int,
{
    taken_back_from(log, n, i, i + 1);
}

proof fn taken_back_from(log: Log, n: int, i: int, j: int)
    requires
        well_formed(log),
        0 <= n <= i < j <= log.len(),
        i < log.len(),
    ensures
        undone(undo_to(log, n), i, j),
    decreases log.len() - i, 0int, log.len() - j,
{
    let l = undo_to(log, n);
    if j < log.len() {
        taken_back_from(log, n, i, j + 1);
        taken_back(log, n, j);
    } else {
        appended_undo(log, n, i, j);
    }
}

/// An earlier operation is in effect just when it was right after `n`.
proof fn earlier_from(log: Log, n: int, i: int, j: int)
    requires
        well_formed(log),
        0 <= i < j,
        i < n <= log.len(),
        j <= log.len(),
    ensures
        undone(undo_to(log, n), i, j) == undone(log.take(n), i, j),
    decreases log.len() - i, log.len() - j,
{
    let (l, t) = (undo_to(log, n), log.take(n));
    if j == log.len() {
        appended_undo(log, n, i, j);
    } else {
        earlier_from(log, n, i, j + 1);
        if j < n {
            earlier_from(log, n, j, j + 1);
            assert(l[j] == t[j]);
            assert(active(l, j) == active(t, j));
            assert(undone(l, i, j) == (undone(l, i, j + 1) != (l[j] == Op::Undo(i) && active(
                l,
                j,
            ))));
            assert(undone(t, i, j) == (undone(t, i, j + 1) != (t[j] == Op::Undo(i) && active(
                t,
                j,
            ))));
        } else {
            taken_back(log, n, j);
            assert(!undone(t, i, j));
            assert(!undone(l, i, j + 1));
        }
    }
}

proof fn same_prefix(log: Log, n: int, k: int)
    requires
        well_formed(log),
        0 <= k <= n <= log.len(),
    ensures
        state(undo_to(log, n), k) == state(log.take(n), k),
    decreases k,
{
    if k > 0 {
        same_prefix(log, n, k - 1);
        earlier_from(log, n, k - 1, k);
        assert(undo_to(log, n)[k - 1] == log.take(n)[k - 1]);
    }
}

proof fn no_effect_after(log: Log, n: int, k: int)
    requires
        well_formed(log),
        0 <= n <= log.len(),
        n <= k <= undo_to(log, n).len(),
    ensures
        state(undo_to(log, n), k) == state(undo_to(log, n), n),
    decreases k,
{
    if k > n {
        no_effect_after(log, n, k - 1);
        if k - 1 < log.len() {
            taken_back(log, n, k - 1);
        }
    }
}

pub proof fn j8_undo_to_restores_the_state(log: Log, n: int)
    requires
        well_formed(log),
        0 <= n <= log.len(),
    ensures
        well_formed(undo_to(log, n)),
        state(undo_to(log, n), undo_to(log, n).len() as int) == state(log.take(n), n),
{
    no_effect_after(log, n, undo_to(log, n).len() as int);
    same_prefix(log, n, n);
    let l = undo_to(log, n);
    assert forall|i: int| #![trigger l[i]] 0 <= i < l.len() implies match l[i] {
        Op::Undo(t) => 0 <= t < i,
        Op::Do(_) => true,
    } by {
        if i < log.len() {
            assert(l[i] == log[i]);
        }
    }
}

// ------------------------------------------------------ one editor per stack --

/// What the workspaces are editing, and the stack each change is in. Only stacks
/// of two or more changes count: several workspaces may be on a change that is on
/// its own.
pub struct Editing {
    pub on: IMap<int, int>,
    pub stack: IMap<int, int>,
}

/// `shared_stacks`: whether `a` and `b` are editing the same stack.
pub open spec fn shares(e: Editing, a: int, b: int) -> bool {
    &&& a != b
    &&& e.on.contains_key(a) && e.on.contains_key(b)
    &&& e.stack.contains_key(e.on[a]) && e.stack.contains_key(e.on[b])
    &&& e.stack[e.on[a]] == e.stack[e.on[b]]
}

pub open spec fn one_editor(e: Editing) -> bool {
    forall|a: int, b: int| !#[trigger] shares(e, a, b)
}

pub open spec fn adds_a_pair(old: Editing, new: Editing) -> bool {
    exists|a: int, b: int| #[trigger] shares(new, a, b) && !shares(old, a, b)
}

/// `cmd_op_undo`: `new` is where the undo leads.
pub open spec fn checked_undo(old: Editing, new: Editing) -> Editing {
    if adds_a_pair(old, new) {
        old
    } else {
        new
    }
}

pub proof fn j9_an_undo_keeps_one_editor_per_stack(old: Editing, new: Editing)
    ensures
        one_editor(old) ==> one_editor(checked_undo(old, new)),
        !adds_a_pair(old, checked_undo(old, new)),
{
    let out = checked_undo(old, new);
    assert forall|a: int, b: int| one_editor(old) implies !#[trigger] shares(out, a, b) by {
        assert(!shares(old, a, b));
    }
}

/// An undo that leads to one editor per stack goes through, also from a state
/// that was already wrong.
pub proof fn j9_an_undo_is_refused_only_for_a_shared_stack(old: Editing, new: Editing)
    requires
        one_editor(new),
    ensures
        checked_undo(old, new) == new,
{
}

/// The check is needed: with workspace 1 on change 10 and workspace 2 moved there
/// since, redoing "11 on top of 10" gives the stack two editors.
pub proof fn j9_a_redo_can_lead_to_two_editors()
    ensures
        ({
            let old = Editing { on: imap![1int => 10int, 2int => 10int], stack: imap![] };
            let new = Editing {
                on: imap![1int => 11int, 2int => 10int],
                stack: imap![10int => 0int, 11int => 0int],
            };
            one_editor(old) && shares(new, 1, 2)
        }),
{
}

// ------------------------------------------------------- where a change starts --

/// Where `what` says its new change starts, if it makes the change at hand
/// (`omo new`, `omo split`).
pub uninterp spec fn makes(what: int) -> Option<int>;

pub open spec fn made_by(log: Log, k: int) -> Option<int> {
    match log[k] {
        Op::Do(what) => makes(what),
        Op::Undo(_) => None,
    }
}

/// `start_of` over the first `n` operations: an operation in effect that makes
/// the change sets the start, and an undone one only gives a first one.
pub open spec fn start(log: Log, n: int) -> Option<int>
    decreases n,
{
    if n <= 0 {
        None
    } else {
        let before = start(log, n - 1);
        match made_by(log, n - 1) {
            Some(origin) if active(log, n - 1) || before is None => Some(origin),
            _ => before,
        }
    }
}

/// Operation `k` is in effect and made the change, and none after it did.
pub open spec fn made_last(log: Log, k: int) -> bool {
    &&& 0 <= k < log.len()
    &&& active(log, k)
    &&& made_by(log, k) is Some
    &&& forall|i: int|
        k < i < log.len() && #[trigger] active(log, i) ==> made_by(log, i) is None
}

pub proof fn j10_a_change_starts_where_it_was_made(log: Log, k: int, n: int)
    requires
        made_last(log, k),
        k < n <= log.len(),
    ensures
        start(log, n) == made_by(log, k),
    decreases n,
{
    if n > k + 1 {
        j10_a_change_starts_where_it_was_made(log, k, n - 1);
    }
}

/// Going back to when `k` had made the change gives the start it had then,
/// whatever was made under its name since.
pub proof fn j10_going_back_brings_the_start_back(log: Log, n: int, k: int)
    requires
        well_formed(log),
        0 <= n <= log.len(),
        made_last(log.take(n), k),
    ensures
        start(undo_to(log, n), undo_to(log, n).len() as int) == start(log.take(n), n),
{
    let (l, t) = (undo_to(log, n), log.take(n));
    earlier_from(log, n, k, k + 1);
    assert(l[k] == t[k]);
    assert forall|i: int| k < i < l.len() && #[trigger] active(l, i) implies made_by(
        l,
        i,
    ) is None by {
        if i < n {
            earlier_from(log, n, i, i + 1);
            assert(l[i] == t[i]);
            assert(active(t, i));
        } else if i < log.len() {
            taken_back(log, n, i);
        }
    }
    j10_a_change_starts_where_it_was_made(l, k, l.len() as int);
    j10_a_change_starts_where_it_was_made(t, k, n);
}

fn main() {
}

} // verus!
