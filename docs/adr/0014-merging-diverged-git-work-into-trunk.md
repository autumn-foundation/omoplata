# ADR-0014: Merging diverged git work into trunk

**Status:** accepted. Closes the "two-parent bridge commit" future work of
ADR-0012.

## Context

ADR-0012 made `git → omo → git` a loop, but only while one side stands still.
If someone pushed to the git branch while omo had landings that were not in
git yet, `omo git import` left trunk alone ("trunk has omo landings that are
not in git yet") and `omo git bridge` kept writing a branch that no longer
fast-forwards onto the git branch. The only way out was to merge `omo/trunk`
in git by hand. That loses the thing omo is for: its merge (definition-level
Rust merging behind the kernel gate) never saw the git-side work, and the
"daily-drivable against existing GitHub remotes" bar of design doc §9 M3 is
not met while any concurrent push stops the loop.

## Decisions

### 1. `omo git import --merge` merges a diverged trunk

`omo git import <git-dir> --merge` (and `omo git fetch <repo> --merge`) merges
the imported tip into trunk when both sides moved since they last agreed.
Without `--merge`, import still leaves trunk alone, and now says to rerun with
`--merge`. Merging stays opt-in because it moves trunk to a tree no one has
reviewed as a whole.

The decision on import, in order:

1. Trunk empty: seed it (ADR-0012).
2. Trunk already is the tip: unchanged.
3. The tip is already in what trunk holds of git (the last bridged commit, or
   a git commit merged since): nothing new. Import says whether trunk is ahead
   (bridge and push) or holds an unbridged merge (bridge).
4. Trunk has not moved and the tip descends from the last agreed commit:
   fast-forward (ADR-0012).
5. Otherwise trunk and git diverged. With `--merge`, merge them.

### 2. The base is the best common ancestor of what trunk holds of git

"What trunk holds of git" is the bridge's agreement commit plus every git
commit merged since and not yet bridged. The base is the best common ancestor
of that set and the tip: a common ancestor with no child that is also a common
ancestor (`GitImport::merge_bases`; the set of common ancestors is closed
under "parent of", so this is git's "not an ancestor of another common
ancestor", found in linear time).

Counting unbridged merges matters: if git moves again before the merge is
bridged, the next merge uses the git commit already merged as its base, not
the original fork. Otherwise every git edit since the fork would be merged a
second time and would conflict with itself.

No common ancestor (the bridged commit is not in this repository) and a
criss-cross history (two best bases) are refused with a reason. We did not
build a recursive merge base: criss-crosses need concurrent merges on both
sides, which this flow does not produce, and git can merge them.

### 3. The tree merge is per path, with both-sides edits through the kernel gate

`tree_merge::merge_trees` merges the flattened base, trunk and git trees path
by path. A path one side left alone, or both changed the same way, takes the
other side's content, including deletions (no driver). A path both sides
changed differently goes to its driver through
`omoplata_drivers::admitted_merge`, so a driver proposal reaches trunk only if
the kernel checked it (ADR-0013). A gated conflict, a modify/delete pair, a
non-UTF-8 file changed on both sides, or a file on one side where the other
has a directory of the same name (`x` against `x/y`) is a conflict.

On any conflict, nothing is written: import lists the paths and exits **1**
(a fresh conflict, ADR-0011). We did not carry conflict values into trunk here.
Git cannot represent them, so the next bridge would write conflict markers
into a git commit someone may push. The way out is unchanged: merge the
bridged branch in git, and the next import fast-forwards.

On a clean merge, import moves `reconciled/trunk` to the merged tree through
the op log (so `omo op undo` reverts it), points `public/git-import` at the
merged git tip, and records the merge in the bridge state
(`.omoplata/git/bridge/trunk.json`, `merges`: op seq → git commit and ref).

The merge does not run the trunk queue's validator or approval rule. It is
the same trust decision as seeding and fast-forwarding from git, which do not
either: the git side is input, and the merge itself is kernel-checked.

### 4. The bridge writes a two-parent commit for a merge state

When the bridge reaches a trunk state that the bridge state marks as a merge,
it writes a commit whose parents are the previous bridged commit and the
merged git commit, with the subject `Merge git <branch> (<short>) into omo
<queue>` and the usual `Omo-Tree`/`Omo-Op` trailers. It writes the commit even
if the merged tree equals the parent's, because the second parent is the
point. The merged git commit must be in the repository the bridge writes to;
otherwise the bridge refuses.

An omo tree records no file modes, so the merge itself cannot see a git-side
`chmod +x`. The bridge merges modes three-way instead (`write_git_tree_from`,
with the merge base recorded next to the merge in the bridge state): a path
takes the mode of the first parent whose mode differs from the merge base's,
else the mode of the first parent that has it. Blobs and subtrees are reused
from whichever parent already has that exact content, and a subtree is reused
whole only when both parents have the same git subtree. So an executable added
on the git side stays `100755`, a mode-only change on either side survives,
and untouched directories stay bit-identical.

Since the merge commit descends from the git tip, `git push origin
omo/trunk:main` is a fast-forward, and after it the next import finds trunk at
the git tip.

## Verification

Added to `verus/omoplata_git_bridge_model.rs`:

| Property | Theorem |
|----------|---------|
| **T1** a path only one side changed takes that side's content; a change either side made reaches the result whenever no driver is needed | `t1_one_sided`, `t1_changes_reach_the_result` |
| **T2** the per-path decision is symmetric in ours/theirs | `t2_symmetric` |
| **T3** a side with nothing new leaves the other tree unchanged on every path | `t3_nothing_new` |
| **M1** a merge commit fast-forwards both its parents' branches | `m1_merge_fast_forwards_both` |
| **M2** with merge states the bridge still only appends and ends at trunk's latest state; with none it is exactly the ADR-0012 bridge, so G3–G5 carry over | `fold_m_extends`, `fold_m_tip`, `fold_m_without_merges` |

The both-sides case is the gate's, already modeled by C1–C4 (ADR-0013). The
shipping `trivial` and `merge_trees` are tested against T1–T3
(`tree_merge` unit tests); merge-base selection is unit-tested on fork,
ancestor, merged-head, merge-commit, criss-cross and unrelated graphs; the
whole flow is tested against real `git` in `tests/git_roundtrip.rs` (clean
merge with a both-sides Rust file and a git-side executable, a second merge
before bridging, and a conflict that exits 1 and records nothing).

## Consequences

- Concurrent git-side and omo-side work no longer stops the round trip:
  `omo git import --merge`, `omo git bridge`, `git push` is the loop.
- Git history shows the merge as a real merge commit, so `git log --graph`,
  `git blame` and `git merge-base` see both lines of work.
- Conflicting merges still have to be done in git. Carrying them as values
  needs a git-side representation for conflict values, which is future work.
- `omo op undo` of a merge before it is bridged reverts trunk, but the bridge
  state keeps the merge record; the next bridge writes the merge commit and
  then a commit that reverts it. That is honest history, but not invisible.
