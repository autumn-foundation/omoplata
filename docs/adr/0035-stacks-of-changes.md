# ADR-0035: Stacks are saved in the operation log

**Status:** accepted. Replaces the "one change per workspace" limit and the
in-memory stack behind `omo stack`. Adds to
[ADR-0023](0023-reland-from-landed-tip.md) what a stacked change is landed from.

## Context

The design (§5.9) makes a stack, a linear chain of draft changes, a primary
object. The code had a change graph and a rebase engine, but both were rebuilt in
memory by each command and never saved. A workspace held one change, and
`omo absorb` and `omo reorder` returned an error.

Three questions had to be answered: where the graph lives, what a change edits
once the change below it moves, and what landing one change of a stack means.

## Decision

1. **The graph is a fold of the op log**, like the refs. One new operation,
   `Restack`, records what a stack verb did: the workspace, the verb, and the
   whole stack before and after. Folding it moves every ref and sets every parent
   at once. Undo, as-of queries, expiry and the repository lock then cover stacks
   with no second store to keep consistent. A checkpoint keeps the graph with
   each change's current revision.

   ```mermaid
   flowchart LR
     cmd[stack command] -->|"Restack {before, after}"| log[(op log)]
     log -->|fold| refs[refs]
     log -->|fold| graph[saved graph:<br/>parents, revisions, landings]
     graph --> stack["omo stack, log, show"]
     graph --> base[landing base]
     refs --> base
     base --> land["omo land, status, diff"]
   ```

2. **A change is an edit from a base tree to a tip tree, and remembers the edit
   its author made.** When the change below moves, the edit is replayed onto the
   new tree. Every replay starts from the author's edit, not from the last replay.
   So the result depends on where the change is now and not on how it got there:
   take a lower edit back, and the conflicts it caused are gone.

3. **A replay never stops on a conflict that can be a value** (P3). A path that
   cannot hold one (binary, symlink, modify/delete, file against directory)
   leaves the change and those above it on the version they were made on. A
   snapshot reports that and succeeds, and the next one tries again. The verbs
   refuse to work on such a stack.

4. **The verbs keep the tree at the top.** `new`, `reorder`, `split`, `fold` and
   `absorb` change how the work is divided, not the work. `reorder` replays the
   upper change without the lower one, and the lower one becomes whatever leads
   to the old result. `split` works by path. They refuse a landed change (P5);
   an edit to one is a new revision that can land again.

5. **Absorb does not guess.** An edit inside a Rust definition goes to the last
   change that touched the definition, as §5.9 asks. Other edits go to the change
   that wrote the lines they replace, or the lines on both sides. An edit that is
   new, ambiguous or would not merge cleanly on the way up stays, and the command
   says why.

6. **A stacked change lands its own edit.** Its merge base is the tree of the
   change below, so it can land first and does not bring the lower change along.
   Changes of one landing are applied bottom first, whatever order they were
   named in. After a landing, the base is the landed tree (ADR-0023). If the
   changes below have moved since, that tree is first replayed onto the current
   one below, or their edits would count as this change's. A strict queue does not
   count a conflict in a change if one above it, which may resolve it, lands too.

   A change can also land after one above it, which may have undone or replaced
   part of it. Landing its own edit then would bring that part back. So the landed
   changes are replayed on top of both its base and its tip, and the difference
   lands. Either order ends at the same tree.

7. **Undo works in steps.** The operations one command records share a `step`, and
   `omo op undo` takes back all of them, so a landing comes back whole.
   `--to SEQ` goes back to right after an operation. Undo now takes the workspace
   along: it returns to the change it was on, and its files follow. Edits not in a
   snapshot are merged onto the older files, or the undo is refused. Before, an
   undone snapshot left the files as they were, and the next command recorded
   them again.

8. **One workspace edits a stack at a time.** A verb rewrites the whole stack and
   one working copy. A second one would be left behind, and its next snapshot
   would take the rewrite back. This holds for undo too. Redoing a step can bring
   a stack back around a change that another workspace has switched to since, and
   such an undo is refused.

9. **A change starts where the step that made it says.** A name is free again once
   the step that made its change is undone. So where a change started, which its
   landing base depends on, comes from the `new` or `split` in effect and not from
   the first one of that name.

## Proofs

`verus/omoplata_stack_model.rs`:

| | |
|---|---|
| J1 | I6: a replaced or folded revision names a newer one that exists. |
| J2 | Parents form separate chains, with no cycle and no two children. |
| J3 | Every verb leaves the stack in step, with the right changes. |
| J4 | No verb changes the tree at the top or the changes above. |
| J5 | Swapping two independent changes twice is the identity. |
| J6 | A stack depends only on what its authors wrote; amending and taking it back restores it. |
| J7 | A change lands none of the unlanded edits below it, a whole stack lands as its top tree, two changes end there in either order, and a change that only moved lands nothing. |
| J8 | Undoing to an operation restores the state right after it, for every log. |
| J9 | An undo never adds a second editor to a stack, and is refused only if it would. |
| J10 | A change starts where the step in effect that made it says, and going back to an earlier one of that name brings its start back. |

## Alternatives

* **A graph file next to the op log.** Simple to read, but undo, expiry and crash
  safety would each need a second implementation that agrees with the first.
* **Derive parents from trees.** Nothing says which of two equal trees a change
  was built on, and an empty change could not exist.
* **Rebase from the last result.** No need to store the author's edit, but a
  conflict would stay after its cause is gone, and results would depend on order.
* **Push the stack too.** A remote with an attested queue would have to trust the
  sender's word for each base, and a false base turns an approved tree into
  deletions the reviewer never saw, as for deletions in ADR-0034. It needs the
  attestation to cover the base, which is its own decision.

## Consequences

* An older `omo` cannot read an op log with a `Restack` in it and says so. Until
  the first `omo new`, logs stay readable.
* `omo push` warns that it does not carry the stack. The remote diffs each change
  from its own trunk, so two changes of one submission that edit the same lines
  can conflict there. One submission per change, bottom first, avoids it.
* Declared-intent objects for `split` and `fold` (§5.9, §5.5 Tier A) are not
  built. Definition identity is still inferred.
* Undoing a plain snapshot now changes files on disk. The undone content stays in
  the store, and undoing the undo brings it back.
