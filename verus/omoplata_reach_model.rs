// Machine-checked model of how `omo verify --git` finds lost git objects
// (ADR-0036, issue #77).
//
// This file is verified by the Verus binary (see `cargo xtask verus verify`), NOT by
// plain `cargo`; like the other models it lives outside the cargo workspace.
//
// `missing_objects` starts from what the refs name and keeps a list of what it
// has yet to look at. The trial stops on any corruption, so the walk must
// neither overlook a lost object nor report one that nothing needs:
//
//   Z6  when the walk ends, an object is reported if and only if the repository
//       lacks it and a ref needs it, directly or through objects the repository
//       has -> `z6_*`
//
// Objects are opaque ints. What an object needs is a function, so the shallow
// boundary and submodules are in it: such parents and commits are not needed.
// The shipping function (`crates/omoplata-git/src/reach.rs`) is not itself
// verified; `crates/omoplata-git/tests/reach.rs` removes each object of a
// repository in turn and checks the same property.
// No `assume`, `admit`, or `external_body` appears in this file.

use vstd::prelude::*;

verus! {

pub struct Repo {
    pub refs: Seq<int>,
    pub has: spec_fn(int) -> bool,
    pub needs: spec_fn(int) -> Seq<int>,
}

pub struct Walk {
    pub todo: Seq<int>,
    pub seen: Set<int>,
}

pub open spec fn start(r: Repo) -> Walk {
    Walk { todo: r.refs, seen: Set::empty() }
}

/// One turn of `missing_objects`'s loop.
pub open spec fn step(r: Repo, w: Walk) -> Walk {
    let id = w.todo.last();
    let rest = w.todo.drop_last();
    if w.seen.contains(id) {
        Walk { todo: rest, ..w }
    } else if (r.has)(id) {
        Walk { todo: rest + (r.needs)(id), seen: w.seen.insert(id) }
    } else {
        Walk { todo: rest, seen: w.seen.insert(id) }
    }
}

pub open spec fn reported(r: Repo, w: Walk, id: int) -> bool {
    w.seen.contains(id) && !(r.has)(id)
}

/// `path` leads from a ref through objects the repository has.
pub open spec fn is_path(r: Repo, path: Seq<int>) -> bool {
    &&& path.len() > 0
    &&& r.refs.contains(path[0])
    &&& forall|i: int| 0 <= i < path.len() - 1 ==> (r.has)(#[trigger] path[i])
        && (r.needs)(path[i]).contains(path[i + 1])
}

pub open spec fn needed(r: Repo, id: int) -> bool {
    exists|path: Seq<int>| #[trigger] is_path(r, path) && path.last() == id
}

pub open spec fn known(w: Walk, id: int) -> bool {
    w.seen.contains(id) || w.todo.contains(id)
}

pub open spec fn inv(r: Repo, w: Walk) -> bool {
    &&& forall|id: int| #[trigger] r.refs.contains(id) ==> known(w, id)
    &&& forall|id: int, need: int|
        w.seen.contains(id) && (r.has)(id) && #[trigger] (r.needs)(id).contains(need) ==> known(
            w,
            need,
        )
    &&& forall|id: int| #[trigger] known(w, id) ==> needed(r, id)
}

pub proof fn z6_start(r: Repo)
    ensures
        inv(r, start(r)),
{
    assert forall|id: int| #[trigger] known(start(r), id) implies needed(r, id) by {
        let path = seq![id];
        assert(is_path(r, path) && path.last() == id);
    }
}

proof fn needed_by_needed(r: Repo, id: int, need: int)
    requires
        needed(r, id),
        (r.has)(id),
        (r.needs)(id).contains(need),
    ensures
        needed(r, need),
{
    let path = choose|path: Seq<int>| #[trigger] is_path(r, path) && path.last() == id;
    let longer = path.push(need);
    assert forall|i: int| 0 <= i < longer.len() - 1 implies (r.has)(#[trigger] longer[i])
        && (r.needs)(longer[i]).contains(longer[i + 1]) by {
        if i < path.len() - 1 {
            assert(longer[i] == path[i] && longer[i + 1] == path[i + 1]);
        }
    }
    assert(is_path(r, longer) && longer.last() == need);
}

pub proof fn z6_step(r: Repo, w: Walk)
    requires
        inv(r, w),
        w.todo.len() > 0,
    ensures
        inv(r, step(r, w)),
{
    let id = w.todo.last();
    let rest = w.todo.drop_last();
    let n = step(r, w);
    assert(w.todo =~= rest.push(id));
    assert(known(w, id)) by {
        assert(w.todo[w.todo.len() - 1] == id);
    }
    // Nothing known is forgotten.
    assert forall|x: int| known(w, x) implies known(n, x) by {
        if x != id && !w.seen.contains(x) {
            let i = choose|i: int| 0 <= i < w.todo.len() && w.todo[i] == x;
            assert(rest[i] == x);
            assert(n.todo[i] == x);
        }
    }
    assert forall|x: int, need: int|
        n.seen.contains(x) && (r.has)(x) && #[trigger] (r.needs)(x).contains(need) implies known(
        n,
        need,
    ) by {
        if w.seen.contains(x) {
            assert(known(w, need));
        } else {
            let ns = (r.needs)(id);
            let i = choose|i: int| 0 <= i < ns.len() && #[trigger] ns[i] == need;
            assert(n.todo[rest.len() + i] == need);
        }
    }
    // Nothing is added without a need.
    assert forall|x: int| #[trigger] known(n, x) implies needed(r, x) by {
        if !n.seen.contains(x) {
            let i = choose|i: int| 0 <= i < n.todo.len() && n.todo[i] == x;
            if i < rest.len() {
                assert(w.todo[i] == x);
                assert(known(w, x));
            } else {
                assert((r.needs)(id)[i - rest.len()] == x);
                needed_by_needed(r, id, x);
            }
        } else if x != id {
            assert(known(w, x));
        }
    }
}

proof fn path_is_seen(r: Repo, w: Walk, path: Seq<int>, i: int)
    requires
        inv(r, w),
        w.todo.len() == 0,
        is_path(r, path),
        0 <= i < path.len(),
    ensures
        w.seen.contains(path[i]),
    decreases i,
{
    if i == 0 {
        assert(known(w, path[0]));
    } else {
        path_is_seen(r, w, path, i - 1);
        assert((r.needs)(path[i - 1]).contains(path[i - 1 + 1]));
        assert(known(w, path[i]));
    }
}

pub proof fn z6_reports_exactly_what_is_lost(r: Repo, w: Walk, id: int)
    requires
        inv(r, w),
        w.todo.len() == 0,
    ensures
        reported(r, w, id) <==> needed(r, id) && !(r.has)(id),
{
    if w.seen.contains(id) {
        assert(known(w, id));
    }
    if needed(r, id) {
        let path = choose|path: Seq<int>| #[trigger] is_path(r, path) && path.last() == id;
        path_is_seen(r, w, path, path.len() - 1);
    }
}

fn main() {
}

} // verus!
