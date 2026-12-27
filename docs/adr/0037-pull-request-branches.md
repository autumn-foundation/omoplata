# ADR-0037: Changes leave omo as pull request branches

**Status:** accepted. Adds to [ADR-0012](0012-git-round-trip-on-real-repos.md),
[ADR-0014](0014-merging-diverged-git-work-into-trunk.md) and
[ADR-0035](0035-stacks-of-changes.md).

## Context

Phase 3 of the roadmap is to develop omoplata in omoplata. Work on this
repository is reviewed and squash merged as GitHub pull requests, so GitHub's
`main` decides what lands. `omo git bridge` assumes the opposite. It writes all
that landed on a queue to one branch. Trying the whole cycle with it showed three
problems:

* One repository gives one branch, so two changes cannot be two pull requests.
* After a squash merge, `trunk` and `main` have different histories. `omo git
  import --merge` reconciles them, but the next branch starts with the commits of
  every earlier pull request.
* A conflict that `trunk` carries reaches the branch as marker text.

Also, a workspace had no way to take in what landed after it was started, apart
from landing.

## Decision

1. **`main` is the authority and `trunk` mirrors it.** Changes are not landed in
   omo. `omo git import --trunk origin/main` fast-forwards `trunk`, which always
   works because nothing else moves it.

2. **`omo git publish` writes chosen changes to a branch.** The content is their
   edits applied to the git commit `trunk` came from, through the same gated merge
   as a landing. A new branch, or one that `main` already contains, gets one commit
   on top of `main`. Any other branch gets a commit on top of itself, with `main`
   as a second parent if `trunk` has moved. A branch only moves forward, so a push
   never needs force. A branch keeps every change that was published to it.

3. **Conflicts do not leave omo.** If the result has conflicts, publish exits with 1
   and writes nothing.

4. **`omo update` moves a stack onto the queue as it is now.** It replays each
   change from what its author wrote, like any other rebase of a stack, and carries
   conflicts into the working copy. The bottom change then has a recorded base, the
   new trunk, so what is resolved in the workspace is what gets published. It
   refuses a change that has landed.

5. **Publishing never takes off what omo has not seen.** A publish replaces the
   branch's content. So it is refused if a reviewer, or an earlier container,
   committed content that omo does not hold. `omo git pull` merges that into the
   workspace's change. It also continues a branch in a repository that never saw
   it, which is what a new cloud container needs. A pull goes into one change, and
   another change on the branch may make the very edit that someone took back. So a
   pull is refused unless the changes then publish what the branch and they add up
   to. One into the topmost change on the branch, or into the change that has the
   edit, goes through.

6. **What omo holds of a branch is a ref,** `git/published/<branch>`, set in the
   same undo step as the edits it speaks for. Undoing a pull also undoes the claim,
   and the next publish asks for the pull again. The claim is void if the workspace
   was made anew since. A checkpoint (ADR-0029) keeps when the claim was made, so
   expiring history does not void it.

```mermaid
flowchart LR
  main[(GitHub main)] -->|"git fetch, omo git import"| trunk
  trunk -->|"workspace add, omo update"| ws[workspace]
  ws -->|omo git publish| branch[(pull request branch)]
  branch -->|omo git pull| ws
  branch -->|squash merge| main
```

The rules are machine-checked in `verus/omoplata_publish_model.rs`:

| | Property |
|---|---|
| O1 | A publish builds on a branch only if omo holds its content or `main` has all of it. |
| O2 | A branch only moves forward, over every history. |
| O3 | Over every history of publishes, pulls, undos and other people's commits, a publish replaces only content that omo had taken in. |
| O4 | A refused publish changes nothing, and a pull ends the refusal. |
| O5 | The published content is the changes' edits and nothing else; a whole stack publishes as its top. |
| O6 | After an update, what is in the workspace is what gets published. |
| O7 | A pull that passes its check publishes what others committed; one into the top of a stack passes. |

## Alternatives

* **Land in omo, then bridge one branch per queue.** Each pull request would need a
  queue of its own, and `trunk` would still diverge at every squash merge.
* **Rebase and force-push the branch.** The history would be cleaner, but a force
  push can drop a reviewer's commit, and review comments lose their place. Pull
  requests are squash merged here, so the extra commits do not reach `main`.
* **Share one omo repository between cloud threads.** Each runs in its own container
  with no network path to the others, and the shared folder is a network mount whose
  locks cannot be relied on. Each thread has its own omo repository, and git is what
  they share.

## Consequences

* A change stays a draft in omo after its pull request is merged. New work starts in
  a new workspace from `trunk`.
* Most real merges of this repository now happen in `publish`, `pull` and `update`,
  not in `land`. The trial's journal (ADR-0036) records them, and every publish
  checks that the commit it wrote holds exactly the omo tree.
* An older `omo` cannot read an op log that has an `omo update` in it.
* If a commit someone else made repeats an edit that a lower, unpublished change of
  the same stack has, a pull into an upper change is refused. Pull into the lower one,
  which then joins the branch.
* A branch whose local and remote versions diverged is refused. Fix that in git.
