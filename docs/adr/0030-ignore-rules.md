# ADR-0030: Snapshots follow `.gitignore`, and tracked files stay tracked

**Status:** accepted.

## Context

A workspace snapshot records the whole working copy. There is no `add` step, so
nothing asked whether a file belonged in the change, and `.gitignore` was never
read. Building omoplata inside one of its own workspaces landed `target/` on
trunk, and `omo git bridge` then wrote it into git.

`omo switch` had the opposite problem waiting. It deleted everything in the
working directory and wrote the target tree. That was safe only because the
snapshot had recorded everything. Once a snapshot leaves files out, the same
wipe would destroy a build cache or a local `.env` with no copy anywhere.

## Decision

1. **A workspace snapshot leaves out ignored files, unless the change already
   tracks them.** This is git's rule. "Tracked" means present in the change's
   current tip, so `omo workspace add --from trunk` tracks what trunk holds.
   `snapshot_workspace` takes that tip; `auto_snapshot` and `is_dirty` pass it.

2. **Patterns come from `.gitignore` files in the workspace, and nowhere else.**
   The deepest file with a matching pattern decides, and a file cannot be
   re-included when its directory is excluded, as in git. The global excludes
   file, `.git/info/exclude`, and ignore files above the workspace are not
   read: two agents with the same files must get the same tree id. Matching uses
   the `ignore` crate (ripgrep's), not a matcher of our own.

3. **A checkout deletes only what a snapshot records.** `omo switch` uses the new
   `checkout`, so ignored files stay on disk. So do entries a snapshot cannot
   record: symbolic links, non-UTF-8 names and nested `.git` directories. The
   exception is a leftover whose path the target tree needs; it is replaced, as
   git does.

4. **A directory left empty only because its content was withheld is not
   recorded.** Otherwise a leftover `crates/new/target/` would add an empty
   `crates/new` and make every clean checkout look edited. A directory that is
   really empty is still recorded.

5. **`snapshot` and `materialize` keep their meaning.** Reconciled and resolved
   heads are trees omoplata wrote itself, so they are recorded whole. Applying
   the rules there would drop a tracked file that a rule ignores.

One type, `Level` in `crates/omoplata-work/src/ignore_rules.rs`, decides how each
entry is treated. Snapshot and checkout both ask it, so they cannot disagree on
what is recorded.

The rules are machine-checked in `verus/omoplata_ignore_model.rs`:

| | Property |
|---|---|
| U1 | An ignored file the change does not track never enters a snapshot. |
| U2 | Every other file present is recorded with its current content. |
| U3 | The walk may skip an ignored directory with no tracked file below it; it still records exactly the U1/U2 files. |
| U4 | Over any history of edits and snapshots, a path that stays ignored and starts untracked is never recorded. |
| U5 | A checkout deletes only recorded files; an ignored untracked file survives unless the target needs its path. |
| U6 | A snapshot right after a checkout is the target tree, if the leftovers are still ignored. |

The model treats patterns as an uninterpreted predicate, so glob matching is not
proved. A property test covers it by comparing snapshots of generated trees and
patterns with what `git add -A` leaves in the index.

## Consequences

* A repository that already landed `target/` keeps tracking it. To stop, delete
  the directory in a workspace and snapshot (`omo stack`); after that the rule
  applies.
* There is no way to force one ignored file in. Add a `!pattern` line.
* Switching to a change whose `.gitignore` lacks a rule makes the leftovers
  ordinary untracked files, and the next snapshot records them. U6 states this
  condition. Git has the same gap, but there an explicit `add` stands in between.
* Snapshots no longer read or hash build output, so they are faster in a built
  workspace.
* `omo dup` still scans every `.rs` file in a workspace, ignored ones included.
