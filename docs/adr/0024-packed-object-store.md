# ADR-0024: A packed object store

**Status:** accepted; entries are compressed since
[ADR-0027](0027-compressed-packs.md) (version-2 index). Amends ADR-0002 (loose objects stay readable and remain
the format of single writes) and ADR-0012 (`ObjectBatch` now publishes one
pack instead of many loose files).

## Context

ADR-0002 stored every object as its own file,
`.omoplata/objects/<alg>/<xx>/<rest>`. ADR-0012 made bulk writes cheap to
*flush* by moving every `fsync` to one barrier per batch, but each object still
cost a file create, a shard `mkdir`, and a rename, and each read still cost an
`open`. ADR-0021 measured the result: repository commands are filesystem-bound,
so compiler work barely moves them. An `strace -c` of `omo git import` on this
repository (1,235 objects) showed 77% of syscall time in `openat` and 18% in
`mkdir`; `omo land` spent 92% of its syscall time opening object files.

## Decision

### Format

A **pack** is one file holding many objects back to back; its **index** maps
each object's digest to a byte range in it. Both live in
`.omoplata/objects/pack/`, which `omo init` now creates.

```text
pack-<hex>.pack   "OMOPACK1" | envelope | envelope | ... | sha256(all before)
pack-<hex>.idx    "OMOIDX01" | alg u8 | digest_len u8 | 6 zero bytes
                  | count u64 | pack_len u64 | pack checksum (32 bytes)
                  | count x (digest | offset u64 | len u64), digests strictly ascending
                  | sha256(all before)
```

Integers are big-endian and `<hex>` is the pack's checksum. Each envelope is
the object's canonical serialization, byte for byte what a loose file holds,
so a packed read verifies the digest exactly as a loose read does. Objects are
not compressed and not deltified: the content is mostly small source files,
the store is local, and the win measured below comes from file counts, not
bytes. Compression can be added later behind a new index version.

Loading an index checks its magic, algorithm, length, checksum, that its
digests are strictly ascending, that every byte range lies inside the pack's
object region, that the pack's length matches, and that the pack's name is its
checksum (K1). A failure is `StoreError::CorruptPack`, never a silent skip.
Lookup is a binary search over the index held in memory (K2) and a positioned
read (`pread`) from a handle opened once per pack.

### Writes

- **`ObjectBatch`** streams every new object into a temporary pack. `commit`
  closes it, renames it to its final name (still invisible: no index names
  it), writes the index to a temp file, runs one barrier over both, renames
  the index into place, and runs one barrier over the directory. Two files and
  two barriers per batch, whatever its size. B1 still holds: an object visible
  at its address is durable (K3, K6).
- **Callers that write many objects now batch**: workspace snapshots, merged
  trees, `copy_closure` (local fetch), HTTP fetch, and `omo serve`'s push
  intake. Besides speed, this makes each of them all-or-nothing: a failed
  fetch no longer leaves a tree published without its children.
- **`Repository::write_object`** (one object) still writes a loose file. A
  one-object pack would be two files instead of one.

### Reads

Every lookup (`read_object`, `has_object`) runs rounds of: packs this handle
knows, then the loose file, then a rescan of the pack directory if its mtime
changed (or the last scan was within 2 s of it, where timestamps may hide a
change). A miss is final only after a round that started from a scan made
during this lookup and ended with a rescan that saw no change, so an object
moved between a pack and a loose file by a concurrent repack or unpack is
still found (K5). The first round starts from the cache, which may predate a
publish, so it never ends a lookup with a miss. Clones of a `Repository` share one pack
cache.

### Maintenance and migration

- **`omo repack`** folds every loose object and every pack into one pack, then
  removes the loose files (keeping shard directories, which concurrent loose
  writers may be using) and the old packs.
  It is also the **migration** for repositories written before packs: nothing
  else is required, because loose objects stay readable forever. It verifies
  each object's digest before copying and removes nothing if one fails. It
  also removes temp files and unindexed packs a crashed writer left behind,
  once they are an hour old.
- **Roll-up**: when a batch leaves more than eight packs, it folds the
  smallest ones whose sizes are not already geometric (the longest prefix,
  sorted by size, whose last pack is smaller than twice the sum of those
  before it). Pack counts stay logarithmic in the number of batches.
  Best-effort: it is skipped if another repack holds the lock.
- **Order**: a repack publishes the new pack before retiring anything, retires
  a pack's index before its data, and removes a loose file only once a
  published pack holds it. An unpack writes the loose files before retiring
  the packs. Under that order no step ever makes a visible object invisible
  (K4). Repacks serialize on `objects/pack/repack.lock`; ordinary reads and
  writes never take it.
- **Downgrade**: an `omo` from before this ADR reads only loose files.
  **`omo repack --loose`** writes every packed object back as a loose file and
  removes the packs, after which an older binary reads the repository again.

### What is proven

`verus/omoplata_pack_model.rs` (32 verified, no `assume`/`admit`/
`external_body`):

| | Property | Theorems |
|---|---|---|
| K1 | the executable index check accepts exactly the sorted, in-bounds indexes | `validate_index` |
| K2 | binary search over a valid index finds a key iff it is listed | `search`, `k2_valid_index_keys_sorted` |
| K3 | only durable packs are published, so a visible packed object is durable, across crashes | `k3_*` |
| K4 | no step (loose write, pack write, barrier, publish, retire, loose delete, crash) loses a visible object; repack and unpack order meet each retirement's precondition | `k4_*` |
| K5 | a lookup round that saw an unchanged pack set cannot miss a visible object, and its miss is a true miss | `k5_*` |
| K6 | staging changes no object's visibility; commit makes every staged object visible | `k6_*` |

Dropping the "another pack" condition from a retirement's precondition, or
turning the search's `<` into `<=`, each breaks verification. The shipping
`validate_index` and `search` in `pack.rs` follow the verified loops; the property test `store_matches_a_map_under_any_op_sequence` drives
random mixes of loose writes, batches, repacks, unpacks and reopened handles
against a map, and `reads_never_miss_while_another_thread_repacks` reads
every object while another thread repacks and unpacks in a loop.

## Consequences

`bench/workload.sh`, 15 runs per scenario, median, two alternating rounds of
each binary on the same cloud box (noise there is about ±10%):

| Scenario | Before | After | Change |
|---|---|---|---|
| `git-import` (1,235 objects) | 678–748 ms | 184–187 ms | −73% |
| `workspace-submit-land` | 386–475 ms | 317–370 ms | −20% |
| `hash-32MiB` | 140–156 ms | 95–108 ms | −32% |
| `defs`, `track`, `merge-file`, `dup` | | | within noise |

`git import` now creates two files instead of 1,235. `hash` gains because an
object is serialized once per write instead of twice, and a read hashes the
stored bytes instead of re-serializing the parsed object.

- A handle that cached a pack keeps its file open after a repack retires it.
  On Unix the bytes stay readable and are freed when the handle drops; a
  long-lived `omo serve` holds them until a lookup misses and rescans. On
  Windows the retirement cannot delete an open pack; it stays until a later
  repack, harmlessly duplicating objects.
- Pack names are content hashes, so two writers that pack the same objects in
  the same order produce the same name and the same bytes. Packs and indexes
  are installed with a hard link, never a replacing rename, so the second
  writer can never swap a published, durable file for its own unsynced copy.
- Objects are not compressed and packs are never deltified. If repository
  sizes make that matter, a version-2 index can add it.
- The garbage that ADR-0002 never collected is still not collected: repack
  keeps every object, reachable or not.
