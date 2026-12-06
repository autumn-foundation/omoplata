# ADR-0012: The git round trip on real repositories

**Status:** accepted. Implements issues #30, #31, #32 and #34.

## Context

Dogfooding omo 0.1.0 against a real 365-commit repository showed that the git
bridge from ADR-0005 worked on hand-built fixtures but not as a migration path:

- **#30** `omo git import` died on a shallow clone with "referenced git object
  not present", although nothing was corrupt. Shallow clones are the default in
  CI and agent environments.
- **#31** Importing 8,801 objects took 5 min 55 s of wall time for about 16 s
  of CPU.
- **#32** After a successful import, nothing in the working model could see the
  history: no refs, an empty op log, no readable git → omo id map, and so no way
  to start a workspace from it.
- **#34** `omo git export` could only echo the imported git objects. Work landed
  natively in omo never reached git, so "work in omo, publish through GitHub"
  had no path.

## Decisions

### 1. Shallow boundaries are roots (#30)

Import reads `<git-dir>/shallow` and treats each listed commit as a root, as
`git log` and `git fsck` do. The boundary commit still passes the I9 gate with
its parent links intact; the walk just does not follow them. `GitImport`
records the boundary, and export writes the same `shallow` file back, so the
export is the same shallow repository git started with (`git fsck` passes on
it). A missing parent of a commit that is *not* a listed boundary is real damage
and now fails with `MissingParent`, naming both commits, instead of the old
generic error.

We considered refusing shallow clones with a clearer message. We rejected it:
git itself treats these repositories as valid, and refusing would block the
most common clone shape.

### 2. Batched durability for bulk writes (#31)

**Root cause.** `Repository::write_object` made every object durable on its own:
`fsync` the temp file, rename, `fsync` the shard directory. On macOS Rust's
`sync_all` is `fcntl(F_FULLFSYNC)`, which flushes the drive's write cache and
costs roughly 20 ms on Apple SSDs. 8,436 objects × 2 flushes × ~20 ms ≈ 340 s,
which is the missing wall time. On Linux in our CI container the same import
made 6,070 `fsync` calls for 3,035 objects (measured with `strace -c`).

**Decision.** Add `ObjectBatch` (`Repository::batch()`): stage every object as a
temp file, run **one durability barrier** over all of them, then rename each
into place, then run a second barrier for the renames. The barrier is
platform-specific:

- Linux / Android: one `syncfs(2)`.
- macOS / iOS: a plain `fsync(2)` per file (on Darwin that hands data to the
  drive without flushing its cache, so it is cheap), then one `F_FULLFSYNC`.
- Elsewhere: `sync_all` per file. Correct, but not faster; Windows can be
  improved later without changing callers.

Import and the wire fetch path write through one batch. The single-object
`write_object` keeps its per-object durability for every other caller.

**Invariant kept.** An object visible at its content address is complete and
durable (B1). Nothing is renamed into place before the first barrier, so a
crash leaves only temp files, which nothing reads. This is machine-checked as a
state machine in `verus/omoplata_git_bridge_model.rs`. The regression test
asserts that the number of barriers does not grow with the number of objects.

We considered dropping durability for imported objects, since an import can be
re-run. We rejected it: a torn object file at its final name would be skipped by
`write_object`'s "already present" check forever after.

### 3. Imports seed the working model (#32)

After an import, `omo git import` (and `omo git fetch`) now:

- writes the git ↔ omo id map to `.omoplata/git/map` as sorted plain text
  (`<git-oid> <blob|tree|commit> <omo-id>`); a commit maps to the omo id of its
  root tree, because in omoplata a commit *is* its snapshot tree;
- records every git ref as an omo ref under `git/` (`refs/heads/main` →
  `git/heads/main`, `HEAD` → `git/HEAD`) through the op log, so `omo ref list`,
  `omo op log` and revsets see it, and `omo op undo` can undo it;
- seeds an empty `trunk` from the imported `HEAD` (or `--trunk <ref>`): it sets
  `reconciled/trunk` and lands the tip as change `git-import`
  (`public/git-import`), so `landed(trunk)` includes it.

`omo git id <git-oid>` and `omo cat <git-oid>` resolve through the map, and
`omo workspace add <name> <dir> --from trunk` starts a workspace on the
imported tip (the directory must be empty; the start is recorded as a `Commit`
op on the workspace's change).

Re-importing never rewrites trunk behind omo's back. It moves trunk only when
trunk is exactly where the last import or bridge left it **and** the new git tip
descends from the last agreed commit (a fast-forward). Otherwise it reports why
trunk was left alone.

### 4. `omo git bridge` writes omo landings into git (#34)

`omo git bridge <git-dir>` walks the op log from the last bridged point and
writes one git commit for each new state of `reconciled/<queue>`, parented on
the previous bridged commit (or the imported commit trunk was seeded from),
then fast-forwards a git branch, `refs/heads/omo/<queue>` by default. Publishing
is then plain git: `git push origin omo/trunk:main`.

- **Modes and reuse.** An omo tree does not record executable or symlink bits,
  so conversion inherits each path's mode from the parent commit's tree; new
  paths get `100644`. A subtree whose omo id matches the parent's mapped subtree
  is reused by git oid, so unchanged directories stay bit-identical.
- **Messages.** The subject is the landed submission's title (landing notes in
  the op log now name the submission); the body lists the landed changes and
  `Omo-Tree:` / `Omo-Op:` trailers.
- **State.** `.omoplata/git/bridge/<queue>.json` stores the op-log seq, omo tree
  and git commit of the last point where omo and git agreed. The state is saved
  before the branch moves, so a crash in between leaves the branch at an
  ancestor and the next run moves it.
- **Safety.** The branch moves only if it is absent or at an ancestor of the new
  tip; a branch moved in git is never overwritten. The branch checked out in a
  worktree is refused (git's `receive.denyCurrentBranch` rule).

The run-level properties (fast-forward only, tip equals trunk, no empty
commits, incremental equals one-shot, idempotent) are proven as G1–G5 in the
Verus model.

We chose one commit per trunk state over one squashed commit per run because it
keeps git history as fine-grained as the omo landings, and because it makes the
run incremental for free.

## Consequences

- A shallow clone, a full clone, and a `git gc`'d repository all import, and
  import time is bounded by CPU, not by flush latency.
- `git → omo → git` is a loop: import, start a workspace from trunk, land, bridge,
  push, and import again.
- Imported git refs live under `git/`. They are recorded as-is and are not
  landing targets.
- The bridge does not yet emit merge commits: concurrent git-side and omo-side
  work is reported (import leaves trunk alone, bridge refuses a moved branch)
  and must be merged in git. A two-parent bridge commit is future work.
  *(Done in ADR-0014: `omo git import --merge` and two-parent bridge commits.)*
