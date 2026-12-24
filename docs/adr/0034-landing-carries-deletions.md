# ADR-0034: Landing carries deletions

**Status:** accepted. Replaces the consequences of
[ADR-0031](0031-file-kinds-in-trees.md) and
[ADR-0033](0033-workspace-status-and-diff.md) that say a deletion does not land,
and narrows point 3 of ADR-0033.

## Context

`omo land` folded in only the files a change still had. A file deleted in a
workspace stayed on trunk, and `omo status` then said "no changes", because the
landed tree it compares with lacked the file too. Trunk and the workspace
differed and nothing said so. A rename left both names on trunk.

This was left alone on purpose. A workspace added without `--from` starts empty,
so a file missing from its tree is usually one it never had. Treating every
missing file as deleted would let the first landing from such a workspace empty
trunk.

## Decision

1. **A file is deleted if the change held it.** Landing deletes a path that the
   merge base has, the change lacks, and a tree known to have been in the
   change's working copy has. That tree is:
   * the change's landed tree, if that is the base and this working copy landed
     it;
   * otherwise the tree the change started from: its first snapshot, which for
     `workspace add --from` is the checkout.

   A file that an empty workspace created and removed between two landings is
   therefore not a deletion, even if trunk has one of the same name.

2. **`omo status` uses the same tree.** What it lists with `D` is what landing
   deletes. ADR-0033 also counted the change's tip, which made a `D` line vanish
   at the next snapshot. It also listed every missing file as deleted when a
   checkpoint did not say what was held. Landing must not guess that way, so
   status now counts those files and says landing keeps them.

3. **One side deleting what the other changed is refused**, in both directions,
   as `modify/delete`, like a symlink or binary changed on both sides. A conflict
   value holds lines and cannot say "no file". Before, an edit to a file missing
   from the head was merged as if the head had an empty file there. To delete the newer version, land it first and then delete it. To
   keep an edit to a deleted file, save it under a new name.

4. **A workspace name used again starts its change over.** The change id comes
   from the name (`ws/<name>`), so a removed and re-added workspace continues the
   old change. Its new directory never held what the old one landed, and would
   have deleted all of it. `workspace add` now records a `Switch` operation when
   the change already exists. Landing then diffs from the queue as of that
   checkout, and from the old landing no longer. This also removes false
   conflicts with files others changed since that landing.

   A directory that already has files, such as the removed workspace's own, does
   not start over. It may be behind the queue, and diffing it from the current
   head would revert other work. The `Switch` is then marked `resumed`: the change
   keeps the base it diffs from, and holds what the directory has when it is
   added. An older `omo` ignores the mark and starts the change over.

5. **Content that came from outside says nothing about deletions.** A push sets a
   change's tip without telling what its author had on disk, and its change id can
   match another workspace's on the authority. Until a workspace there records a
   snapshot of it, nothing is deleted on its behalf. `omo switch` records the
   checkout of such a change, so a deletion made right after it counts.

6. **A backport does not carry an unreviewed deletion.** An approval carries over
   a file the change no longer has only if the source queue's merged head lacks
   that file too, so a landing took it away. Otherwise the backport is refused:
   land the deletion, then backport.

7. **An expired op log keeps the answer.** The checkpoint already keeps each live
   change's starting tree in `first` (ADR-0033). It now also keeps, in `starts`,
   whether the change was started over and what its working copy landed.

`omo land` names the deleted files on stderr and in `--json` as
`reconciled.deleted_files`.

The rules are machine-checked in `verus/omoplata_deletion_model.rs`:

| | Property |
|---|---|
| F1 | A deleted file leaves the head when nobody else changed it. |
| F2 | A file the working copy never held stays as the head has it. |
| F3 | A file one side deleted and the other changed is refused, both ways, and nothing else is refused by this rule. |
| F4 | A deletion sticks: re-landing the change, or landing another change with its unedited copy, does not bring the file back. |
| F5 | Over every history of checkouts, snapshots, landings and pushes, only a file that was in the current working copy can be deleted; a landed file that is gone is always seen as deleted. |
| F6 | `omo status` lists exactly the files a landing deletes, finds already gone, or refuses. |
| F7 | A backport carries an approval over a deletion only when the source queue's head lost the file too. |

F5 found a bug in the first version of the code: after a push moved a change
that had already landed, the next local snapshot was judged by the old landing.

## Alternatives

* **Record deletions in the tree** (tombstones). It would answer the question
  without the op log, for pushes too, but every reader of a tree would have to
  know about entries that are not files, and git has nothing to map them to.
* **Require `--from` for a workspace on a non-empty queue.** Simpler, but it
  breaks the agent workflow of writing a few files into an empty directory, and
  existing workspaces.
* **Let a push list its deletions.** On a queue that requires attested approval
  (ADR-0018) that list would have to be signed. Otherwise someone could replay
  an approved tree with deletions the reviewer never saw. It needs its own
  decision.

## Consequences

* **`omo push` does not carry deletions.** The remote keeps the file, and the
  client warns with its name.
* A change started with `--from` another workspace does not repeat that
  workspace's deletions. They land with the change that made them.
* A deletion lost by an older `omo` is not repaired: the landed tree already
  lacks the file. Start a new workspace from trunk and delete it there.
* A workspace name that was reused before this version has no `Switch` record. Run
  `omo status` before landing it.
* A backport of an edit to a file the target queue does not have is now refused
  instead of carrying a conflict value.
