# ADR-0029: Op-log horizons and object garbage collection

**Status:** accepted. Closes the "nothing collects unreachable objects"
limitation of [ADR-0024](0024-packed-object-store.md) and
[ADR-0027](0027-compressed-packs.md). Amends §5.6's "the log never deletes a
past entry" with one explicit, opt-in exception.

## Context

Every write adds objects and nothing removes them. Workspaces snapshot on
every command, so an active repository, or a swarm of agents sharing one,
stores every version of every file it ever saw. ADR-0027 made each object
smaller; the count still only grows.

Collecting unreachable objects is not enough on its own. The op log names
every snapshot it records (`Commit`, `Rebase`, `SetRef` old and new values),
and the log is append-only, so nearly every object stays reachable forever.
The log also costs time as it grows: `OpLog::is_active` rescans the log for
undos, so a long log makes every `refs_now()` slower.

So collection needs two parts: a way to let old history go, and a sweep that
is safe to run on a repository other `omo` processes are using.

## Decision

### `omo op expire`: a checkpoint instead of the oldest operations

`omo op expire --keep N` (or `--before SEQ`) folds the oldest operations into
a **checkpoint**, written as the first line of `oplog.jsonl`:

```text
{"checkpoint":{"next":H,"refs":{...},"authored":{"ws/a":17},"views":{"17":{...}}}}
{"seq":H,"kind":...}
...
```

- `next` is the horizon: the first kept `seq`. Kept operations keep their
  `seq`s, so nothing that recorded a sequence number (bridge state, notes)
  changes meaning.
- `refs` is `refs_at(H - 1)`. Folding resumes from it.
- `authored` records the seq of every folded change's first snapshot, and
  `views` keeps that change's **authoring base**, the landed state
  (`public/…` and `reconciled/…` refs) as of that snapshot, for every change
  that still has a ref at the horizon. Landing a change merges it
  three-way against that base (ADR-0010 cross-time base tracking). Without it
  a change written before the horizon would merge against the *current* head,
  which silently reverts whatever landed in between. A view holds only the
  landed refs, not change tips, so it does not keep every old snapshot alive.

The horizon is **lowered, never raised**, until it is safe:

- No kept `Undo` names a folded operation (`safe_horizon`, one pass from the
  newest operation down). Otherwise an undo could flip an operation that no
  longer exists, and the checkpoint's refs would be wrong.
- It never passes a git bridge's agreement point or a pending bridged merge
  (`expiry_floor`), since the bridge exports trunk states by walking the
  operations after the last one it exported.

What is forgotten is reported as forgotten, never guessed:

- `refs_at(seq)` before the horizon returns `None`.
- `omo op undo` stops at the horizon (`nothing to undo`).
- A change whose first snapshot was folded but whose base was not kept (it had
  no ref at the horizon, say because that snapshot was undone, and a kept
  operation brought it back) makes `omo land` refuse with a message rather
  than merge against a later snapshot's base.
- `omo op log` ends with a `checkpoint:` line.

Expiry is never automatic. Nothing else in `omo` writes a checkpoint.

### `omo gc`: conservative roots, mark, and a grace-period sweep

**Roots.** Every run of exactly 64 lowercase hex digits in any file under
`.omoplata/` (contents or path), outside `objects/` and the lock file, is a
root. That covers the op log and checkpoint, submissions, queue state, conflict
records, the git map, bridge state and anything a later feature adds, without
a list to keep in step. An accidental match keeps one object alive; it can
never cause one to be deleted.

**Mark** walks tree entries from the roots. A root with no stored object is
counted and skipped. An object that cannot be read or fails its digest stops
the collection: sweeping around corruption could delete what it names.

**Sweep** (`Repository::collect`) removes every object that is not marked and
is older than `--grace` (default `1h`; `30m`, `2d`, a bare number of seconds).
Age is the loose file's mtime, or the pack index's for packed objects. The
survivors of every pack or loose file that held garbage are written into one
new pack, the pack is published, and only then are the sources retired: the
order ADR-0024 proves loses nothing (K4). Packs and loose files with no
garbage are left alone. `--dry-run` reports without changing anything.

**Stale pack caches.** A repository handle that cached a pack another handle
has since collected must not dedupe against it. A write that hits a cached
pack checks the pack's index is still published, and otherwise rescans and
asks again.

**Concurrency.** `omo gc` holds the repository lock through mark and sweep, so
no operation naming an object is recorded in between, and the repack lock, so
no repack or roll-up runs alongside. Writers store objects *before* taking the
lock to record them; the grace period is what protects those. A writer that
dedupes against an existing loose file refreshes its mtime, so re-using an old
object restarts its grace period. Old unreachable loose files are not unlinked
in place: each is renamed aside, its mtime read again, and put back if a writer
refreshed it after the age check. A writer checks that the file still exists
after refreshing it and writes the object again if not, so a reuse that races
the sweep is either seen as a refresh or rewritten.

### Proofs (`verus/omoplata_gc_model.rs`)

| | |
|---|---|
| **H1** | for every time at or after a safe horizon, the checkpoint plus the kept operations fold to exactly the refs the whole log gives |
| **H2** | whether an operation is in effect depends only on later operations |
| **H3** | `safe_horizon` returns a safe horizon no higher than requested, and the request itself when that was safe |
| **S1** | the worklist mark returns a set holding every root and every marked tree's entries |
| **S2** | such a closed set holds every object reachable from the roots |
| **S3** | the sweep keeps every reachable stored object, so no reachable edge dangles after it |
| **S4** | young objects survive the sweep whether reachable or not; the sweep only removes |

No `assume`, `admit` or `external_body`. Root discovery is checked by tests,
not modelled. The shipping code is guarded by unit tests, a proptest that
checks H1 against `OpLog` on random logs of ref moves and undos, and
`crates/omoplata-cli/tests/gc.rs`, which also shows that a change authored
before the horizon still lands against its own base (and fails without the
kept base).

## Consequences

- Repositories can shrink: expire, then `omo gc`. Without expiry, gc only
  removes scratch objects nothing ever named (merge inputs, `omo hash` output
  older than the grace period).
- §5.6 "undo is an inverse operation, not erasure" still holds for every kept
  operation. Before the horizon the log no longer answers, and says so.
- `oplog.jsonl` with a checkpoint line cannot be read by an older `omo`.
- `omo hash` output that nothing names is garbage once it is older than the
  grace period, as in git.
- **Known window:** a writer that finds an object already in a *pack*
  (rather than a loose file) does not refresh anything. If that object was
  unreachable and older than the grace period, and `omo gc` sweeps between the
  writer's dedupe and the operation that names it, the object is lost. This
  needs a concurrent gc, an old unreachable object, and a writer reproducing
  its exact content inside the gc run. Git accepts the same window. Closing it
  means a gc epoch that writers check before recording, which is future work.
- Still future work: automatic expiry policies, cruft packs that keep recent
  garbage apart from live objects, deltas.
