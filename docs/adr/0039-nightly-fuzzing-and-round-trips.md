# ADR-0039: A nightly search for corruption, and landings that merge under the lock

**Status:** accepted. Adds to [ADR-0008](0008-multi-writer-concurrency.md) and
[ADR-0010](0010-distributed-omoplata.md) what a landing must read under the
repository lock.

## Context

The daily-use trial allows no corruption at all over 30 days. The checks we had
are proofs of models, tests of cases someone thought of, and one scripted day
([dogfood](0028-ci-through-xtask.md)). None of them looks for sequences nobody
thought of. A search is only worth running if it knows the right answer without
asking `omo`, and if a failure can be seen again.

## Decision

1. **`cargo xtask fuzz` runs random work and compares it with a model.** A case is
   a list of steps by two agents: edits of every file kind, stacks, landings,
   conflicts and their resolution, undo, repack, gc, expiry, trips to git, two
   landings at once, and commands killed part way. After each step, trunk, both
   working copies and every change of both stacks must have the files the model
   expects. An undo must restore the refs.

2. **The model never runs a diff.** A text file has four places to edit with fixed
   lines between them. Two edits hit the same place or are clearly apart, so the
   right merge follows place by place, and the model does not share a mistake
   with the merge it judges. It also knows when a landing must conflict, so a
   conflict reported as clean is a failure too.

3. **`cargo xtask round-trip` lets git judge real repositories.** All history goes
   through `omo git export` and must come back with the same refs and objects.
   Workspaces started from imported tags must match git. The newest commits are
   made again in a workspace, landed and bridged, and each must have the tree of
   the original.

4. **Every finding can be replayed.** Fuzz cases are text, and any subset of a case
   is a case, so a failing one is shrunk by deleting lines. A round trip names the
   repository and the commit.

5. **`nightly.yml` runs both and files what they find as issues.** The title names
   the broken promise, not the case, so a bug found every night has one issue. Two
   bugs can break the same promise, so a case whose title is already open becomes a
   comment there. A pull request that changes the tools runs them on fixed seeds and
   files nothing.

6. **A landing reads the queue's head under the lock it writes it with.** This is
   the first bug the fuzzer found. `land`, `push`, `backport` and `reconcile` read
   the head, merged, and only then took the lock to write. If another landing
   finished in between, its work was overwritten, and both commands reported
   success. One function, `advance_head`, now does all of it in one hold of the
   lock. Validators can be slow, so they still run before it. If a change they
   looked at has moved since, `land` starts over and the others ask to be run
   again.

7. **A deleted definition has no lines in a conflict.** If one side deleted a Rust definition and the other changed it,
   the deleted side was written as one blank line, so taking the deletion left that
   line in the file. `omo resolve apply` also reported a failure after it had
   landed a resolution, if another value in the file had the same two sides. It
   now checks that there is one such value fewer.

The locking rule is machine-checked in `verus/omoplata_head_lock_model.rs`:

| | Property |
|---|---|
| HL1 | For any processes and any order of their steps, the head is the landings in log order, each merged onto the one before. |
| HL2 | A process that dies while landing changes nothing. |
| HL3 | With reads outside the lock, two landings can end at a head without the first. |

## Alternatives

* **cargo-fuzz on the libraries.** Good for parsers, and it can be added. But the
  bug above was in how correct pieces were put together, across processes.
* **Compare with git merges instead of a model.** Git has no stacks, conflict
  values or undo, and its line merge would agree with ours where both are wrong.
* **Check only that the head has not moved, and merge again if it has.** It keeps
  the lock short, but a busy queue could make a landing start over many times.
  A merge takes milliseconds.

## Consequences

* Landings on one repository now merge one after the other. Before, they merged at
  the same time and could lose work.
* The nightly run depends on gitlab.com. If a clone fails, the job fails without a
  finding and files nothing.
* `omo git import` refuses repositories with submodules or with commit headers
  that are not UTF-8. Such repositories are not in the default list, because a
  refusal loses nothing.
* A landing of several changes merges them one by one. If a lower one conflicts
  and a higher one takes the edit back, the model accepts a conflict or a refusal.
* The model covers two agents on one machine. Remotes, attested approval, strict
  queues and the queue runner are not in it yet.
* A race or a kill depends on timing, so a replay tries it five times, and may
  still miss it.
