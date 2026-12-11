// Machine-checked model of the packed object store (ADR-0024).
//
// This file is verified by the Verus binary (see `cargo xtask verus verify`), NOT by
// plain `cargo`; like the other models it lives outside the cargo workspace.
//
// A batch of objects is written as one pack file plus a sorted index
// (`crates/omoplata-store/src/pack.rs`). `omo repack` folds loose objects and
// packs into one pack, `omo repack --loose` reverses it, and batches roll up
// small packs on their own (`crates/omoplata-store/src/repack.rs`). Readers
// look in packs, then loose files, then rescan (`Repository::lookup` in
// `crates/omoplata-store/src/lib.rs`). Proven here:
//
//   K1  index validation: the executable check accepts exactly the indexes
//       whose keys are strictly ascending and whose byte ranges lie inside the
//       pack's object region -> `validate_index`
//   K2  lookup: binary search over a valid index finds a key iff it is listed,
//       and returns its entry -> `search`
//   K3  publication: a pack is visible only once its index is published, and
//       only durable packs are published, so every visible packed object is
//       durable, in every reachable state including after a crash
//       -> `k3_*`
//   K4  no object is ever lost: every store step (loose write, pack write,
//       barrier, publish, retire a pack, delete a loose file, crash) keeps
//       every visible object visible, and a repack or unpack in the shipped
//       order meets the preconditions of each retirement -> `k4_*`
//   K5  readers: a lookup round that saw the same published packs before and
//       after its loose-file check cannot miss a visible object -> `k5_*`
//   K6  batches: staging an object makes nothing visible; committing makes
//       every staged object visible at once -> `k6_*`
//
// Keys are abstracted as u64 under their total order (the store compares
// digests as byte strings, which is also a total order). Object and pack ids
// are opaque ints. No `assume`, `admit`, or `external_body` appears in this
// file.

use vstd::prelude::*;

verus! {

// ===== K1: index validity ==================================================

/// The pack magic (`OMOPACK1`) and the trailing SHA-256 bound the object
/// region `[MAGIC, pack_len - SUM)`.
pub const MAGIC: u64 = 8;
pub const SUM: u64 = 32;

#[derive(Clone, Copy)]
pub struct Entry {
    pub key: u64,
    pub off: u64,
    pub len: u64,
}

pub open spec fn entry_in_bounds(e: Entry, pack_len: u64) -> bool {
    MAGIC <= e.off && e.off as int + e.len as int <= pack_len as int - SUM as int
}

pub open spec fn valid_index(es: Seq<Entry>, pack_len: u64) -> bool {
    &&& pack_len >= MAGIC + SUM
    &&& forall|i: int, j: int| 0 <= i < j < es.len() ==> #[trigger] es[i].key < #[trigger] es[j].key
    &&& forall|i: int| 0 <= i < es.len() ==> entry_in_bounds(#[trigger] es[i], pack_len)
}

/// K1: `validate_index` in pack.rs, as a verified loop.
pub fn validate_index(es: &Vec<Entry>, pack_len: u64) -> (ok: bool)
    ensures
        ok == valid_index(es@, pack_len),
{
    if pack_len < MAGIC + SUM {
        return false;
    }
    let hi = pack_len - SUM;
    let mut i: usize = 0;
    while i < es.len()
        invariant
            0 <= i <= es.len(),
            pack_len >= MAGIC + SUM,
            hi == pack_len - SUM,
            forall|a: int, b: int| 0 <= a < b < i ==> #[trigger] es@[a].key < #[trigger] es@[b].key,
            forall|a: int| 0 <= a < i ==> entry_in_bounds(#[trigger] es@[a], pack_len),
        decreases es.len() - i,
    {
        let e = es[i];
        if i > 0 && es[i - 1].key >= e.key {
            assert(!(es@[i - 1].key < es@[i as int].key));
            return false;
        }
        if e.off < MAGIC || e.off > hi || e.len > hi - e.off {
            assert(!entry_in_bounds(es@[i as int], pack_len));
            return false;
        }
        assert forall|a: int, b: int| 0 <= a < b < i + 1 implies #[trigger] es@[a].key
            < #[trigger] es@[b].key by {
            if b == i && a < i - 1 {
                assert(es@[a].key < es@[i - 1].key);
            }
        }
        i = i + 1;
    }
    true
}

// ===== K2: lookup ==========================================================

pub open spec fn sorted(keys: Seq<u64>) -> bool {
    forall|i: int, j: int| 0 <= i < j < keys.len() ==> #[trigger] keys[i] < #[trigger] keys[j]
}

/// K2: `search` in pack.rs. Over strictly ascending keys it returns the
/// position of `k` if listed, and `None` only if no key equals `k`.
pub fn search(keys: &Vec<u64>, k: u64) -> (r: Option<usize>)
    requires
        sorted(keys@),
    ensures
        match r {
            Some(i) => i < keys.len() && keys@[i as int] == k,
            None => forall|i: int| 0 <= i < keys.len() ==> keys@[i] != k,
        },
{
    let mut lo: usize = 0;
    let mut hi: usize = keys.len();
    while lo < hi
        invariant
            0 <= lo <= hi <= keys.len(),
            sorted(keys@),
            forall|i: int| 0 <= i < lo ==> #[trigger] keys@[i] < k,
            forall|i: int| hi <= i < keys.len() ==> #[trigger] keys@[i] > k,
        decreases hi - lo,
    {
        let mid = lo + (hi - lo) / 2;
        if keys[mid] < k {
            assert forall|i: int| 0 <= i < mid + 1 implies #[trigger] keys@[i] < k by {
                if i < mid {
                    assert(keys@[i] < keys@[mid as int]);
                }
            }
            lo = mid + 1;
        } else if keys[mid] > k {
            assert forall|i: int| mid <= i < keys.len() implies #[trigger] keys@[i] > k by {
                if i > mid {
                    assert(keys@[mid as int] < keys@[i]);
                }
            }
            hi = mid;
        } else {
            return Some(mid);
        }
    }
    None
}

/// The index the writer emits (entries sorted by key, one per distinct
/// object) satisfies K1's ordering, so `search` applies to it.
pub proof fn k2_valid_index_keys_sorted(es: Seq<Entry>, pack_len: u64)
    requires
        valid_index(es, pack_len),
    ensures
        sorted(es.map_values(|e: Entry| e.key)),
{
    let keys = es.map_values(|e: Entry| e.key);
    assert forall|i: int, j: int| 0 <= i < j < keys.len() implies #[trigger] keys[i]
        < #[trigger] keys[j] by {
        assert(es[i].key < es[j].key);
    }
}

// ===== K3-K6: the store as a state machine =================================
//
// `contents[p]` is the set of objects pack `p` holds (immutable once written).
// `durable` holds packs whose data and index bytes are on stable storage;
// `published` holds packs whose index is in place. Loose files are written by
// `atomic_write`, which is durable before it is visible, so `loose` is both.

pub struct Store {
    pub loose: Set<int>,
    pub contents: Map<int, Set<int>>,
    pub durable: Set<int>,
    pub published: Set<int>,
}

pub open spec fn inv(s: Store) -> bool {
    &&& s.published.subset_of(s.durable)
    &&& s.durable.subset_of(s.contents.dom())
}

pub open spec fn in_published(s: Store, o: int) -> bool {
    exists|p: int| #[trigger] s.published.contains(p) && s.contents[p].contains(o)
}

/// An object is visible when a read can return it: a loose file, or an entry
/// of a published pack.
pub open spec fn visible(s: Store, o: int) -> bool {
    s.loose.contains(o) || in_published(s, o)
}

// --- steps ---

pub open spec fn write_loose(s: Store, o: int) -> Store {
    Store { loose: s.loose.insert(o), ..s }
}

/// `PackWriter` + `finish`: a new pack's bytes exist, nothing is published.
pub open spec fn write_pack(s: Store, p: int, objs: Set<int>) -> Store {
    Store { contents: s.contents.insert(p, objs), ..s }
}

pub open spec fn write_pack_pre(s: Store, p: int) -> bool {
    !s.contents.dom().contains(p)
}

/// The first barrier in `pack::publish`.
pub open spec fn barrier(s: Store, p: int) -> Store {
    Store { durable: s.durable.insert(p), ..s }
}

pub open spec fn barrier_pre(s: Store, p: int) -> bool {
    s.contents.dom().contains(p)
}

/// The index rename in `pack::publish`.
pub open spec fn publish(s: Store, p: int) -> Store {
    Store { published: s.published.insert(p), ..s }
}

pub open spec fn publish_pre(s: Store, p: int) -> bool {
    s.durable.contains(p)
}

/// `pack::retire`: remove the index (then the data).
pub open spec fn retire(s: Store, p: int) -> Store {
    Store { published: s.published.remove(p), ..s }
}

/// A pack may be retired only once each of its objects is a loose file or in
/// another published pack.
pub open spec fn retire_pre(s: Store, p: int) -> bool {
    forall|o: int| #[trigger] s.contents[p].contains(o) ==> s.loose.contains(o) || exists|q: int|
        q != p && #[trigger] s.published.contains(q) && s.contents[q].contains(o)
}

pub open spec fn delete_loose(s: Store, o: int) -> Store {
    Store { loose: s.loose.remove(o), ..s }
}

/// A loose file may be removed only once a published pack holds its object.
pub open spec fn delete_loose_pre(s: Store, o: int) -> bool {
    in_published(s, o)
}

/// A crash loses every pack that is not durable (temp files and unsynced
/// bytes); what is durable and published survives.
pub open spec fn crash(s: Store) -> Store {
    Store { contents: s.contents.restrict(s.durable), ..s }
}

// --- K3 ---

pub proof fn k3_write_loose(s: Store, o: int)
    requires inv(s),
    ensures inv(write_loose(s, o)),
{
}

pub proof fn k3_write_pack(s: Store, p: int, objs: Set<int>)
    requires inv(s), write_pack_pre(s, p),
    ensures
        inv(write_pack(s, p, objs)),
        !write_pack(s, p, objs).published.contains(p),
{
}

pub proof fn k3_barrier(s: Store, p: int)
    requires inv(s), barrier_pre(s, p),
    ensures inv(barrier(s, p)),
{
}

pub proof fn k3_publish(s: Store, p: int)
    requires inv(s), publish_pre(s, p),
    ensures inv(publish(s, p)),
{
}

pub proof fn k3_retire(s: Store, p: int)
    requires inv(s),
    ensures inv(retire(s, p)),
{
}

pub proof fn k3_delete_loose(s: Store, o: int)
    requires inv(s),
    ensures inv(delete_loose(s, o)),
{
}

pub proof fn k3_crash(s: Store)
    requires inv(s),
    ensures
        inv(crash(s)),
        crash(s).published == s.published,
        forall|p: int| #[trigger] s.published.contains(p) ==> crash(s).contents[p] == s.contents[p],
{
    let c = crash(s);
    assert(c.contents.dom() =~= s.contents.dom().intersect(s.durable));
}

/// K3: every object visible through a pack is in a durable pack.
pub proof fn k3_visible_packed_is_durable(s: Store, o: int)
    requires inv(s), in_published(s, o),
    ensures exists|p: int| #[trigger] s.durable.contains(p) && s.contents[p].contains(o),
{
    let p = choose|p: int| #[trigger] s.published.contains(p) && s.contents[p].contains(o);
    assert(s.durable.contains(p));
}

// --- K4: no step loses a visible object ---

pub proof fn k4_write_loose(s: Store, o: int, x: int)
    requires visible(s, x),
    ensures visible(write_loose(s, o), x),
{
    let t = write_loose(s, o);
    if !s.loose.contains(x) {
        let p = choose|p: int| #[trigger] s.published.contains(p) && s.contents[p].contains(x);
        assert(t.published.contains(p) && t.contents[p].contains(x));
    }
}

pub proof fn k4_write_pack(s: Store, p: int, objs: Set<int>, x: int)
    requires inv(s), write_pack_pre(s, p), visible(s, x),
    ensures visible(write_pack(s, p, objs), x),
{
    let t = write_pack(s, p, objs);
    if !s.loose.contains(x) {
        let q = choose|q: int| #[trigger] s.published.contains(q) && s.contents[q].contains(x);
        assert(q != p);
        assert(t.published.contains(q) && t.contents[q].contains(x));
    }
}

pub proof fn k4_barrier(s: Store, p: int, x: int)
    requires visible(s, x),
    ensures visible(barrier(s, p), x),
{
    let t = barrier(s, p);
    if !s.loose.contains(x) {
        let q = choose|q: int| #[trigger] s.published.contains(q) && s.contents[q].contains(x);
        assert(t.published.contains(q) && t.contents[q].contains(x));
    }
}

pub proof fn k4_publish(s: Store, p: int, x: int)
    requires visible(s, x),
    ensures visible(publish(s, p), x),
{
    let t = publish(s, p);
    if !s.loose.contains(x) {
        let q = choose|q: int| #[trigger] s.published.contains(q) && s.contents[q].contains(x);
        assert(t.published.contains(q) && t.contents[q].contains(x));
    }
}

pub proof fn k4_retire(s: Store, p: int, x: int)
    requires retire_pre(s, p), visible(s, x),
    ensures visible(retire(s, p), x),
{
    let t = retire(s, p);
    if !s.loose.contains(x) {
        let q = choose|q: int| #[trigger] s.published.contains(q) && s.contents[q].contains(x);
        if q == p {
            assert(s.contents[p].contains(x));
            let r = choose|r: int|
                r != p && #[trigger] s.published.contains(r) && s.contents[r].contains(x);
            assert(t.published.contains(r) && t.contents[r].contains(x));
        } else {
            assert(t.published.contains(q) && t.contents[q].contains(x));
        }
    }
}

pub proof fn k4_delete_loose(s: Store, o: int, x: int)
    requires delete_loose_pre(s, o), visible(s, x),
    ensures visible(delete_loose(s, o), x),
{
    let t = delete_loose(s, o);
    if x == o || !s.loose.contains(x) {
        let q = choose|q: int| #[trigger] s.published.contains(q) && s.contents[q].contains(x);
        assert(t.published.contains(q) && t.contents[q].contains(x));
    }
}

pub proof fn k4_crash(s: Store, x: int)
    requires inv(s), visible(s, x),
    ensures visible(crash(s), x),
{
    let t = crash(s);
    k3_crash(s);
    if !s.loose.contains(x) {
        let q = choose|q: int| #[trigger] s.published.contains(q) && s.contents[q].contains(x);
        assert(t.published.contains(q) && t.contents[q].contains(x));
    }
}

/// K4, repack order: once the new pack `q` holding every object of `p` is
/// published, retiring `p` is allowed.
pub proof fn k4_repack_may_retire(s: Store, q: int, p: int)
    requires
        s.published.contains(q),
        q != p,
        s.contents[p].subset_of(s.contents[q]),
    ensures
        retire_pre(s, p),
{
    assert forall|o: int| #[trigger] s.contents[p].contains(o) implies s.loose.contains(o)
        || exists|r: int| r != p && #[trigger] s.published.contains(r) && s.contents[r].contains(o) by {
        assert(s.contents[q].contains(o));
    }
}

/// K4, repack order: once the new pack holding a loose object is published,
/// deleting the loose file is allowed.
pub proof fn k4_repack_may_delete_loose(s: Store, q: int, o: int)
    requires
        s.published.contains(q),
        s.contents[q].contains(o),
    ensures
        delete_loose_pre(s, o),
{
}

/// K4, unpack order: once every object of `p` is a loose file, retiring `p`
/// is allowed.
pub proof fn k4_unpack_may_retire(s: Store, p: int)
    requires
        s.contents[p].subset_of(s.loose),
    ensures
        retire_pre(s, p),
{
}

/// Retiring one source pack keeps the new pack published, so the next
/// retirement of the same repack still meets its precondition.
pub proof fn k4_retire_keeps_others(s: Store, p: int, q: int)
    requires s.published.contains(q), q != p,
    ensures retire(s, p).published.contains(q), retire(s, p).contents == s.contents,
{
}

// --- K5: a lookup round cannot miss ---

/// One round of `Repository::lookup`: the reader saw published packs `seen`
/// (and found `o` in none of them), then checked the loose file in state `s`,
/// then rescanned and saw the same set of packs. `seen` must come from a scan
/// made during the lookup, before the loose check: a cache from an earlier
/// scan may already differ from `s.published`, which is why the shipping
/// lookup never ends its first, cache-based round with a miss. Packs are immutable, so `s`
/// agrees with what it read. If `o` is visible in `s`, the loose check found
/// it.
pub proof fn k5_unchanged_round_cannot_miss(s: Store, seen: Set<int>, o: int)
    requires
        s.published == seen,
        forall|p: int| #[trigger] seen.contains(p) ==> !s.contents[p].contains(o),
        visible(s, o),
    ensures
        s.loose.contains(o),
{
    if !s.loose.contains(o) {
        let p = choose|p: int| #[trigger] s.published.contains(p) && s.contents[p].contains(o);
        assert(seen.contains(p));
    }
}

/// And a round that saw an unchanged set and missed everywhere proves the
/// object is not visible: a miss is a true miss.
pub proof fn k5_miss_is_true(s: Store, seen: Set<int>, o: int)
    requires
        s.published == seen,
        forall|p: int| #[trigger] seen.contains(p) ==> !s.contents[p].contains(o),
        !s.loose.contains(o),
    ensures
        !visible(s, o),
{
    if visible(s, o) {
        k5_unchanged_round_cannot_miss(s, seen, o);
    }
}

// --- K6: batches publish all at once ---

/// Staging a batch into a fresh pack and syncing it changes visibility of no
/// object.
pub proof fn k6_staging_is_invisible(s: Store, p: int, objs: Set<int>, x: int)
    requires inv(s), write_pack_pre(s, p),
    ensures
        visible(barrier(write_pack(s, p, objs), p), x) == visible(s, x),
{
    let t = barrier(write_pack(s, p, objs), p);
    if visible(t, x) && !t.loose.contains(x) {
        let q = choose|q: int| #[trigger] t.published.contains(q) && t.contents[q].contains(x);
        assert(q != p);
        assert(s.published.contains(q) && s.contents[q].contains(x));
    }
    if visible(s, x) {
        k4_write_pack(s, p, objs, x);
        k4_barrier(write_pack(s, p, objs), p, x);
    }
}

/// Committing (write, barrier, publish) keeps the invariant and makes every
/// staged object visible.
pub proof fn k6_commit_publishes_all(s: Store, p: int, objs: Set<int>)
    requires inv(s), write_pack_pre(s, p),
    ensures
        inv(publish(barrier(write_pack(s, p, objs), p), p)),
        forall|o: int| #[trigger] objs.contains(o) ==> visible(
            publish(barrier(write_pack(s, p, objs), p), p),
            o,
        ),
{
    let t = publish(barrier(write_pack(s, p, objs), p), p);
    assert forall|o: int| #[trigger] objs.contains(o) implies visible(t, o) by {
        assert(t.published.contains(p) && t.contents[p].contains(o));
    }
}

fn main() {
}

} // verus!
