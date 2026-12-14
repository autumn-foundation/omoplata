// Machine-checked model of op-log horizons and object collection (ADR-0029).
//
// This file is verified by the Verus binary (see `cargo xtask verus verify`), NOT by
// plain `cargo`; like the other models it lives outside the cargo workspace.
//
// `omo op expire` folds the oldest operations of the op log into a checkpoint
// (`OpLog::expire` in `crates/omoplata-work/src/oplog.rs`), and `omo gc`
// deletes the objects that nothing in the repository names any more
// (`crates/omoplata-work/src/gc.rs`, `Repository::collect` in
// `crates/omoplata-store/src/collect.rs`). Proven here:
//
//   H1  a checkpoint changes no answer it still gives: for every transaction
//       time at or after the horizon, folding the checkpoint plus the kept
//       operations yields exactly the refs the whole log yields -> `h1_*`
//   H2  the kept operations never read what was folded away: an operation's
//       undo status depends only on later operations -> `h2_*`
//   H3  `safe_horizon` lowers a requested horizon until no kept undo names an
//       operation below it, never raises it, and keeps a request that is
//       already safe -> `safe_horizon`
//   S1  mark: the worklist walk returns a set that holds every root and the
//       children of every member -> `mark`
//   S2  a closed set holds every object reachable from the roots -> `s2_*`
//   S3  sweep: every reachable object that was stored stays stored, so a
//       store with no dangling edge below the roots keeps none -> `s3_*`
//   S4  grace: an object younger than the grace period is kept whether or
//       not it is reachable -> `s4_*`
//
// Refs and objects are ints. Every ref-moving operation kind (`SetRef`,
// `Commit`, `Rebase`, `Switch`, `Resolve`) is one `Set` here: they all point
// one name at one value or remove it. Which ids count as roots (every id
// named by a file in the control directory) is checked by tests, not here.
// No `assume`, `admit`, or `external_body` appears in this file.

use vstd::prelude::*;

verus! {

// ===== H: the op log ======================================================

pub enum Op {
    /// Point ref `name` at `val`, or remove it when `val` is `None`.
    Set { name: int, val: Option<int> },
    /// Invert the operation at index `target` (always lower than its own).
    Undo { target: int },
}

pub open spec fn targets(op: Op, i: int) -> bool {
    match op {
        Op::Undo { target } => target == i,
        Op::Set { .. } => false,
    }
}

/// `OpLog::is_active`: an operation is in effect as of `limit` iff an even
/// number of operations up to `limit` that are themselves in effect undo it.
pub open spec fn active(ops: Seq<Op>, i: int, limit: int) -> bool
    decreases limit - i, 1int, 0int,
{
    undos(ops, i, i + 1, limit) % 2 == 0
}

/// How many operations at indices `j..=limit` undo `i` while in effect.
pub open spec fn undos(ops: Seq<Op>, i: int, j: int, limit: int) -> nat
    decreases limit - i, 0int, limit + 1 - j,
{
    if j <= i || j > limit || j < 0 || j >= ops.len() {
        0
    } else {
        undos(ops, i, j + 1, limit) + if targets(ops[j], i) && active(ops, j, limit) {
            1nat
        } else {
            0nat
        }
    }
}

pub open spec fn step(refs: Map<int, int>, op: Op, on: bool) -> Map<int, int> {
    if !on {
        refs
    } else {
        match op {
            Op::Set { name, val } => match val {
                Some(v) => refs.insert(name, v),
                None => refs.remove(name),
            },
            Op::Undo { .. } => refs,
        }
    }
}

/// `OpLog::fold_refs` over the first `k` operations, judged as of `limit`.
pub open spec fn fold(ops: Seq<Op>, limit: int, k: int) -> Map<int, int>
    decreases k,
{
    if k <= 0 {
        Map::empty()
    } else {
        step(fold(ops, limit, k - 1), ops[k - 1], active(ops, k - 1, limit))
    }
}

/// `refs_at(limit)` on a full log.
pub open spec fn refs_at(ops: Seq<Op>, limit: int) -> Map<int, int> {
    fold(ops, limit, limit + 1)
}

/// The same fold on a log whose operations below `h` were replaced by the
/// checkpoint `base`: only indices `h..k` are read.
pub open spec fn fold_from(base: Map<int, int>, ops: Seq<Op>, h: int, limit: int, k: int) -> Map<
    int,
    int,
>
    decreases k - h,
{
    if k <= h {
        base
    } else {
        step(fold_from(base, ops, h, limit, k - 1), ops[k - 1], active(ops, k - 1, limit))
    }
}

/// No kept operation (index `h` or later) undoes a folded one.
pub open spec fn safe(ops: Seq<Op>, h: int) -> bool {
    forall|j: int, t: int| h <= j < ops.len() && #[trigger] targets(ops[j], t) ==> t >= h
}

/// Two logs that agree from index `h` on.
pub open spec fn agree_from(a: Seq<Op>, b: Seq<Op>, h: int) -> bool {
    &&& a.len() == b.len()
    &&& forall|j: int| h <= j < a.len() ==> #[trigger] a[j] == b[j]
}

// --- H2: undo status reads only later operations ---

proof fn h2_undos_read_later(a: Seq<Op>, b: Seq<Op>, h: int, i: int, j: int, limit: int)
    requires
        agree_from(a, b, h),
        h <= i,
    ensures
        undos(a, i, j, limit) == undos(b, i, j, limit),
    decreases limit - i, 0int, limit + 1 - j,
{
    if j <= i || j > limit || j < 0 || j >= a.len() {
    } else {
        h2_undos_read_later(a, b, h, i, j + 1, limit);
        h2_active_reads_later(a, b, h, j, limit);
    }
}

/// H2: for an operation at or after `h`, the operations below `h` do not
/// affect whether it is in effect.
pub proof fn h2_active_reads_later(a: Seq<Op>, b: Seq<Op>, h: int, i: int, limit: int)
    requires
        agree_from(a, b, h),
        h <= i,
    ensures
        active(a, i, limit) == active(b, i, limit),
    decreases limit - i, 1int, 0int,
{
    h2_undos_read_later(a, b, h, i, i + 1, limit);
}

// --- H1: frame of a folded operation ---

/// Below a safe horizon, undo counts are the same judged as of `h - 1` or as
/// of any later `limit`: nothing at or after `h` undoes a folded operation.
proof fn h1_undos_frozen(ops: Seq<Op>, h: int, i: int, j: int, limit: int)
    requires
        safe(ops, h),
        0 <= i < h,
        h - 1 <= limit < ops.len(),
    ensures
        undos(ops, i, j, limit) == undos(ops, i, j, h - 1),
    decreases h - i, 0int, limit + 1 - j,
{
    if j <= i || j > limit || j < 0 || j >= ops.len() {
        if j > h - 1 && j <= limit && j > i && j >= 0 && j < ops.len() {
            // unreachable: covered by the else branch
        }
    } else if j >= h {
        // A kept operation never targets `i < h`.
        h1_undos_frozen(ops, h, i, j + 1, limit);
        assert(!targets(ops[j], i));
        assert(undos(ops, i, j + 1, limit) == 0) by {
            h1_undos_tail_zero(ops, h, i, j + 1, limit);
        }
        assert(undos(ops, i, j, h - 1) == 0);
    } else {
        h1_undos_frozen(ops, h, i, j + 1, limit);
        h1_active_frozen(ops, h, j, limit);
    }
}

/// No operation at index `h` or later counts towards a folded one's undos.
proof fn h1_undos_tail_zero(ops: Seq<Op>, h: int, i: int, j: int, limit: int)
    requires
        safe(ops, h),
        0 <= i < h,
        h <= j,
    ensures
        undos(ops, i, j, limit) == 0,
    decreases limit + 1 - j,
{
    if j <= i || j > limit || j < 0 || j >= ops.len() {
    } else {
        h1_undos_tail_zero(ops, h, i, j + 1, limit);
        assert(!targets(ops[j], i));
    }
}

/// A folded operation's undo status is frozen at the horizon.
pub proof fn h1_active_frozen(ops: Seq<Op>, h: int, i: int, limit: int)
    requires
        safe(ops, h),
        0 <= i < h,
        h - 1 <= limit < ops.len(),
    ensures
        active(ops, i, limit) == active(ops, i, h - 1),
    decreases h - i, 1int, 0int,
{
    h1_undos_frozen(ops, h, i, i + 1, limit);
}

/// The prefix fold up to `h` is the same judged as of `limit` or `h - 1`.
proof fn h1_prefix_frozen(ops: Seq<Op>, h: int, k: int, limit: int)
    requires
        safe(ops, h),
        0 <= k <= h,
        h - 1 <= limit < ops.len(),
    ensures
        fold(ops, limit, k) == fold(ops, h - 1, k),
    decreases k,
{
    if k > 0 {
        h1_prefix_frozen(ops, h, k - 1, limit);
        h1_active_frozen(ops, h, k - 1, limit);
    }
}

proof fn h1_suffix(
    ops: Seq<Op>,
    kept: Seq<Op>,
    base: Map<int, int>,
    h: int,
    k: int,
    limit: int,
)
    requires
        agree_from(ops, kept, h),
        base == fold(ops, limit, h),
        0 <= h <= k <= ops.len(),
    ensures
        fold_from(base, kept, h, limit, k) == fold(ops, limit, k),
    decreases k - h,
{
    if k > h {
        h1_suffix(ops, kept, base, h, k - 1, limit);
        h2_active_reads_later(ops, kept, h, k - 1, limit);
        assert(kept[k - 1] == ops[k - 1]);
    }
}

/// H1: a checkpoint holding `refs_at(h - 1)`, followed by the operations
/// kept from `h` on (whatever now sits below `h`), answers `refs_at(limit)`
/// exactly as the full log does for every `limit >= h - 1`, provided the
/// horizon is safe.
pub proof fn h1_checkpoint_preserves_refs(
    ops: Seq<Op>,
    kept: Seq<Op>,
    h: int,
    limit: int,
)
    requires
        safe(ops, h),
        agree_from(ops, kept, h),
        0 <= h,
        h - 1 <= limit < ops.len(),
    ensures
        fold_from(refs_at(ops, h - 1), kept, h, limit, limit + 1) == refs_at(ops, limit),
{
    h1_prefix_frozen(ops, h, h, limit);
    assert(refs_at(ops, h - 1) == fold(ops, h - 1, h));
    assert(fold(ops, limit, h) == fold(ops, h - 1, h));
    h1_suffix(ops, kept, fold(ops, limit, h), h, limit + 1, limit);
    assert(refs_at(ops, limit) == fold(ops, limit, limit + 1));
}

/// A log as `OpLog::append` and `OpLog::undo` build it: every undo names an
/// earlier operation.
pub open spec fn well_formed(ops: Seq<Op>) -> bool {
    forall|j: int, t: int| 0 <= j < ops.len() && #[trigger] targets(ops[j], t) ==> 0 <= t < j
}

/// A log that was never expired has the trivially safe horizon 0, and every
/// horizon H3 picks is safe.
pub proof fn h1_zero_is_safe(ops: Seq<Op>)
    requires
        well_formed(ops),
    ensures
        safe(ops, 0),
{
}

// --- H3: choosing a safe horizon ---

/// The executable form: `None` for a ref update, `Some(t)` for an undo of `t`.
pub open spec fn exec_targets(u: Option<u64>, t: int) -> bool {
    match u {
        Some(x) => x as int == t,
        None => false,
    }
}

pub open spec fn exec_safe(undo: Seq<Option<u64>>, h: int) -> bool {
    forall|j: int, t: int| h <= j < undo.len() && #[trigger] exec_targets(undo[j], t) ==> t >= h
}

/// H3: `safe_horizon` in oplog.rs. One pass from the newest operation down:
/// whenever a kept undo names an operation below the current horizon, the
/// horizon drops to that operation. The result is safe, at most the request,
/// and equal to it when the request was already safe.
pub fn safe_horizon(undo: &Vec<Option<u64>>, requested: u64) -> (h: u64)
    requires
        requested as int <= undo.len(),
        forall|j: int| 0 <= j < undo.len() ==> match #[trigger] undo@[j] {
            Some(t) => t < j,
            None => true,
        },
    ensures
        h <= requested,
        exec_safe(undo@, h as int),
        exec_safe(undo@, requested as int) ==> h == requested,
{
    let mut h = requested;
    let mut i = undo.len();
    while i > h as usize
        invariant
            h <= requested,
            h as int <= i <= undo.len(),
            requested as int <= undo.len(),
            forall|j: int| 0 <= j < undo.len() ==> match #[trigger] undo@[j] {
                Some(t) => t < j,
                None => true,
            },
            forall|j: int, t: int| i <= j < undo.len() && #[trigger] exec_targets(undo@[j], t)
                ==> t >= h,
            exec_safe(undo@, requested as int) ==> h == requested,
        decreases i,
    {
        i = i - 1;
        if let Some(t) = undo[i] {
            if t < h {
                assert(exec_targets(undo@[i as int], t as int));
                h = t;
            }
        }
        assert forall|j: int, t: int| i <= j < undo.len() && #[trigger] exec_targets(
            undo@[j],
            t,
        ) implies t >= h by {
            if j == i {
                match undo@[j] {
                    Some(x) => {},
                    None => {},
                }
            }
        }
    }
    h
}

/// `undo` lists exactly the undo targets of `ops`, as `safe_horizon` sees them.
pub open spec fn encodes(undo: Seq<Option<u64>>, ops: Seq<Op>) -> bool {
    &&& undo.len() == ops.len()
    &&& forall|j: int, t: int|
        0 <= j < ops.len() && #[trigger] targets(ops[j], t) ==> exec_targets(undo[j], t)
    &&& forall|j: int, t: int|
        0 <= j < ops.len() && #[trigger] exec_targets(undo[j], t) ==> targets(ops[j], t)
}

/// H3 on the log: the horizon `safe_horizon` returns is one H1 applies to.
pub proof fn h3_exec_safe_is_safe(undo: Seq<Option<u64>>, ops: Seq<Op>, h: int)
    requires
        encodes(undo, ops),
        exec_safe(undo, h),
        0 <= h,
    ensures
        safe(ops, h),
{
    assert forall|j: int, t: int| h <= j < ops.len() && #[trigger] targets(ops[j], t) implies t
        >= h by {
        assert(exec_targets(undo[j], t));
    }
}

// ===== S: mark and sweep ==================================================

/// Objects are `0..n`; `kids[o]` are the ids tree `o` names (a blob has none).
pub open spec fn closed(kids: Seq<Seq<u64>>, roots: Seq<u64>, m: ISet<int>) -> bool {
    &&& forall|r: int| 0 <= r < roots.len() ==> m.contains(#[trigger] roots[r] as int)
    &&& forall|o: int, c: int|
        m.contains(o) && 0 <= o < kids.len() && 0 <= c < kids[o].len() ==> m.contains(
            #[trigger] kids[o][c] as int,
        )
}

pub open spec fn in_range(kids: Seq<Seq<u64>>, roots: Seq<u64>) -> bool {
    &&& forall|r: int| 0 <= r < roots.len() ==> #[trigger] roots[r] < kids.len()
    &&& forall|o: int, c: int|
        0 <= o < kids.len() && 0 <= c < kids[o].len() ==> #[trigger] kids[o][c] < kids.len()
}

pub open spec fn marked_set(seen: Seq<bool>) -> ISet<int> {
    ISet::new(|o: int| 0 <= o < seen.len() && seen[o])
}

/// S1: the worklist mark in gc.rs. Every root is marked, and every marked
/// object's children are marked when it returns.
pub fn mark(kids: &Vec<Vec<u64>>, roots: &Vec<u64>) -> (seen: Vec<bool>)
    requires
        in_range(kids@.map_values(|v: Vec<u64>| v@), roots@),
    ensures
        seen@.len() == kids@.len(),
        closed(kids@.map_values(|v: Vec<u64>| v@), roots@, marked_set(seen@)),
{
    let ghost k = kids@.map_values(|v: Vec<u64>| v@);
    let n = kids.len();
    let mut seen: Vec<bool> = Vec::new();
    let mut x: usize = 0;
    while x < n
        invariant
            x <= n,
            n == kids.len(),
            seen@.len() == x,
            forall|o: int| 0 <= o < x ==> !#[trigger] seen@[o],
        decreases n - x,
    {
        seen.push(false);
        x = x + 1;
    }
    // `work` holds marked objects whose children may not be marked yet; an
    // object enters it exactly when it is first marked.
    let mut work: Vec<u64> = Vec::new();
    let mut r: usize = 0;
    while r < roots.len()
        invariant
            k == kids@.map_values(|v: Vec<u64>| v@),
            in_range(k, roots@),
            seen@.len() == n,
            n == kids.len(),
            r <= roots.len(),
            forall|q: int| 0 <= q < r ==> #[trigger] seen@[roots@[q] as int],
            forall|w: int| 0 <= w < work.len() ==> #[trigger] work@[w] < n,
            forall|w: int| 0 <= w < work.len() ==> #[trigger] seen@[work@[w] as int],
            forall|o: int| 0 <= o < n && #[trigger] seen@[o] ==> work@.contains(o as u64),
        decreases roots.len() - r,
    {
        let o = roots[r];
        assert(o < n) by {
            assert(roots@[r as int] < k.len());
        }
        if !seen[o as usize] {
            let ghost w0 = work@;
            seen.set(o as usize, true);
            work.push(o);
            proof {
                lemma_push_contains(w0, o);
            }
        }
        r = r + 1;
    }
    proof {
        assert forall|o: int, c: int|
            0 <= o < n && seen@[o] && !work@.contains(o as u64) && 0 <= c < k[o].len()
                implies #[trigger] seen@[k[o][c] as int] by {}
    }
    let ghost unseen_count = 0int;
    while work.len() > 0
        invariant
            k == kids@.map_values(|v: Vec<u64>| v@),
            in_range(k, roots@),
            seen@.len() == n,
            n == kids.len(),
            forall|q: int| 0 <= q < roots.len() ==> #[trigger] seen@[roots@[q] as int],
            forall|w: int| 0 <= w < work.len() ==> #[trigger] work@[w] < n,
            forall|w: int| 0 <= w < work.len() ==> #[trigger] seen@[work@[w] as int],
            forall|o: int, c: int|
                0 <= o < n && seen@[o] && !work@.contains(o as u64) && 0 <= c < k[o].len()
                    ==> #[trigger] seen@[k[o][c] as int],
        decreases n - count_true(seen@, n as int), work.len(),
    {
        let ghost before_seen = seen@;
        let ghost before_work = work@;
        let o = work.pop().unwrap();
        assert(before_work[before_work.len() - 1] == o);
        assert(seen@[o as int]);
        let ch = &kids[o as usize];
        assert(ch@ == k[o as int]);
        let mut c: usize = 0;
        let ghost work_mid = work@;
        while c < ch.len()
            invariant
                k == kids@.map_values(|v: Vec<u64>| v@),
                in_range(k, roots@),
                seen@.len() == n,
                n == kids.len(),
                0 <= o < n,
                ch@ == k[o as int],
                c <= ch.len(),
                seen@[o as int],
                count_true(seen@, n as int) >= count_true(before_seen, n as int),
                forall|q: int| 0 <= q < roots.len() ==> #[trigger] seen@[roots@[q] as int],
                forall|w: int| 0 <= w < work.len() ==> #[trigger] work@[w] < n,
                forall|w: int| 0 <= w < work.len() ==> #[trigger] seen@[work@[w] as int],
                forall|d: int| 0 <= d < c ==> #[trigger] seen@[k[o as int][d] as int],
                forall|p: int| 0 <= p < n && before_seen[p] ==> #[trigger] seen@[p],
                forall|p: int|
                    0 <= p < n && seen@[p] && !before_seen[p] ==> #[trigger] work@.contains(
                        p as u64,
                    ),
                forall|w: int| 0 <= w < work_mid.len() ==> #[trigger] work@.contains(work_mid[w]),
                work@.len() >= work_mid.len(),
                count_true(seen@, n as int) == count_true(before_seen, n as int) + (work@.len()
                    - work_mid.len()),
            decreases ch.len() - c,
        {
            let d = ch[c];
            assert(d < n) by {
                assert(k[o as int][c as int] < k.len());
            }
            if !seen[d as usize] {
                proof {
                    lemma_count_set(seen@, n as int, d as int);
                }
                let ghost w0 = work@;
                seen.set(d as usize, true);
                work.push(d);
                assert forall|w: int| 0 <= w < work_mid.len() implies #[trigger] work@.contains(
                    work_mid[w],
                ) by {
                    assert(w0.contains(work_mid[w]));
                    let idx = choose|idx: int| 0 <= idx < w0.len() && w0[idx] == work_mid[w];
                    assert(work@[idx] == work_mid[w]);
                }
                assert forall|p: int|
                    0 <= p < n && seen@[p] && !before_seen[p] implies #[trigger] work@.contains(
                    p as u64,
                ) by {
                    if p == d as int {
                        assert(work@[work@.len() - 1] == d);
                    } else {
                        assert(w0.contains(p as u64));
                        let idx = choose|idx: int| 0 <= idx < w0.len() && w0[idx] == p as u64;
                        assert(work@[idx] == p as u64);
                    }
                }
            }
            c = c + 1;
        }
        proof {
            lemma_count_bound(seen@, n as int);
            // Every object marked before this round other than `o` keeps its
            // obligation: if it was still in the worklist it is still there.
            assert forall|p: int, e: int|
                0 <= p < n && seen@[p] && !work@.contains(p as u64) && 0 <= e < k[p].len()
                    implies #[trigger] seen@[k[p][e] as int] by {
                if p == o as int {
                    assert(seen@[k[o as int][e] as int]);
                } else if before_seen[p] {
                    if before_work.contains(p as u64) {
                        let idx = choose|idx: int|
                            0 <= idx < before_work.len() && before_work[idx] == p as u64;
                        if idx == before_work.len() - 1 {
                            assert(p as u64 == o);
                        } else {
                            assert(work_mid[idx] == p as u64);
                            assert(work@.contains(work_mid[idx]));
                        }
                    } else {
                        assert(before_seen[k[p][e] as int]);
                    }
                } else {
                    assert(work@.contains(p as u64));
                }
            }
        }
    }
    proof {
        assert forall|o: int, c: int|
            marked_set(seen@).contains(o) && 0 <= o < k.len() && 0 <= c < k[o].len()
                implies marked_set(seen@).contains(#[trigger] k[o][c] as int) by {
            assert(!work@.contains(o as u64));
            assert(seen@[k[o][c] as int]);
        }
        assert forall|r: int| 0 <= r < roots.len() implies marked_set(seen@).contains(
            #[trigger] roots@[r] as int,
        ) by {
            assert(seen@[roots@[r] as int]);
        }
    }
    seen
}

proof fn lemma_push_contains(s: Seq<u64>, x: u64)
    ensures
        s.push(x).contains(x),
        forall|y: u64| s.contains(y) ==> #[trigger] s.push(x).contains(y),
{
    assert(s.push(x)[s.len() as int] == x);
    assert forall|y: u64| s.contains(y) implies #[trigger] s.push(x).contains(y) by {
        let i = choose|i: int| 0 <= i < s.len() && s[i] == y;
        assert(s.push(x)[i] == y);
    }
}

/// How many of `s[0..n)` are marked.
pub open spec fn count_true(s: Seq<bool>, n: int) -> int
    decreases n,
{
    if n <= 0 {
        0
    } else {
        count_true(s, n - 1) + if s[n - 1] {
            1int
        } else {
            0int
        }
    }
}

proof fn lemma_count_bound(s: Seq<bool>, n: int)
    requires
        0 <= n <= s.len(),
    ensures
        0 <= count_true(s, n) <= n,
    decreases n,
{
    if n > 0 {
        lemma_count_bound(s, n - 1);
    }
}

/// Marking one more object raises the count by exactly one.
proof fn lemma_count_set(s: Seq<bool>, n: int, d: int)
    requires
        0 <= d < n <= s.len(),
        !s[d],
    ensures
        count_true(s.update(d, true), n) == count_true(s, n) + 1,
        count_true(s.update(d, true), n) <= n,
    decreases n,
{
    lemma_count_bound(s.update(d, true), n);
    if n - 1 == d {
        lemma_count_same(s, s.update(d, true), n - 1);
    } else {
        lemma_count_set(s, n - 1, d);
    }
}

proof fn lemma_count_same(a: Seq<bool>, b: Seq<bool>, n: int)
    requires
        0 <= n <= a.len(),
        n <= b.len(),
        forall|i: int| 0 <= i < n ==> a[i] == b[i],
    ensures
        count_true(a, n) == count_true(b, n),
    decreases n,
{
    if n > 0 {
        lemma_count_same(a, b, n - 1);
    }
}

// --- S2: reachability ---

/// `path` walks tree edges from a root: each step goes from a tree to one of
/// the ids it names.
pub open spec fn is_path(kids: Seq<Seq<u64>>, roots: Seq<u64>, path: Seq<int>) -> bool {
    &&& path.len() > 0
    &&& exists|r: int| 0 <= r < roots.len() && roots[r] as int == path[0]
    &&& forall|i: int|
        0 <= i < path.len() - 1 ==> 0 <= path[i] < kids.len() && exists|c: int|
            0 <= c < kids[path[i]].len() && kids[path[i]][c] as int == #[trigger] path[i + 1]
}

pub open spec fn reachable(kids: Seq<Seq<u64>>, roots: Seq<u64>, o: int) -> bool {
    exists|path: Seq<int>| #[trigger] is_path(kids, roots, path) && path.last() == o
}

proof fn s2_path_in_closed(kids: Seq<Seq<u64>>, roots: Seq<u64>, m: ISet<int>, path: Seq<int>, i: int)
    requires
        closed(kids, roots, m),
        is_path(kids, roots, path),
        0 <= i < path.len(),
    ensures
        m.contains(path[i]),
    decreases i,
{
    if i == 0 {
        let r = choose|r: int| 0 <= r < roots.len() && roots[r] as int == path[0];
        assert(m.contains(roots[r] as int));
    } else {
        s2_path_in_closed(kids, roots, m, path, i - 1);
        let j = i - 1;
        assert(path[j + 1] == path[i]);
        assert(0 <= path[j] < kids.len());
        assert(exists|c: int| 0 <= c < kids[path[j]].len() && kids[path[j]][c] as int == path[j + 1]);
        let c = choose|c: int|
            0 <= c < kids[path[j]].len() && #[trigger] kids[path[j]][c] as int == path[j + 1];
        assert(m.contains(kids[path[j]][c] as int));
    }
}

/// S2: a closed set holds every reachable object.
pub proof fn s2_closed_holds_reachable(kids: Seq<Seq<u64>>, roots: Seq<u64>, m: ISet<int>, o: int)
    requires
        closed(kids, roots, m),
        reachable(kids, roots, o),
    ensures
        m.contains(o),
{
    let path = choose|path: Seq<int>| #[trigger] is_path(kids, roots, path) && path.last() == o;
    s2_path_in_closed(kids, roots, m, path, path.len() - 1);
}

// --- S3/S4: sweep ---

/// `Repository::collect`: keep an object if it is marked or young.
pub open spec fn sweep(stored: ISet<int>, marked: ISet<int>, young: ISet<int>) -> ISet<int> {
    ISet::new(|o: int| stored.contains(o) && (marked.contains(o) || young.contains(o)))
}

/// S3: every reachable object that was stored is still stored after the
/// sweep, so whatever a read below the roots found before, it finds after.
pub proof fn s3_sweep_keeps_reachable(
    kids: Seq<Seq<u64>>,
    roots: Seq<u64>,
    stored: ISet<int>,
    marked: ISet<int>,
    young: ISet<int>,
    o: int,
)
    requires
        closed(kids, roots, marked),
        reachable(kids, roots, o),
        stored.contains(o),
    ensures
        sweep(stored, marked, young).contains(o),
{
    s2_closed_holds_reachable(kids, roots, marked, o);
}

/// S3: a store with no dangling edge below the roots keeps none.
pub proof fn s3_no_dangling_after_sweep(
    kids: Seq<Seq<u64>>,
    roots: Seq<u64>,
    stored: ISet<int>,
    marked: ISet<int>,
    young: ISet<int>,
)
    requires
        closed(kids, roots, marked),
        forall|o: int| #[trigger] reachable(kids, roots, o) ==> stored.contains(o),
    ensures
        forall|o: int| #[trigger] reachable(kids, roots, o) ==> sweep(stored, marked, young).contains(o),
{
    assert forall|o: int| #[trigger] reachable(kids, roots, o) implies sweep(stored, marked, young).contains(
        o,
    ) by {
        s3_sweep_keeps_reachable(kids, roots, stored, marked, young, o);
    }
}

/// S4: young objects survive whether or not anything reaches them. A writer
/// that has stored objects but not yet recorded the op naming them loses
/// nothing to a concurrent collection inside the grace period.
pub proof fn s4_young_survive(stored: ISet<int>, marked: ISet<int>, young: ISet<int>, o: int)
    requires
        stored.contains(o),
        young.contains(o),
    ensures
        sweep(stored, marked, young).contains(o),
{
}

/// The sweep only ever removes objects: it never invents one.
pub proof fn s4_sweep_only_removes(stored: ISet<int>, marked: ISet<int>, young: ISet<int>)
    ensures
        sweep(stored, marked, young).subset_of(stored),
{
}

} // verus!
fn main() {}
