# ADR-0038: `omo dup` compares what each workspace newly wrote

**Status:** accepted.

## Context

`omo dup` exists to catch two agents doing the same work before their edits
collide (§5.7). Between workspaces it embedded every definition in every working
copy and compared all of them. Two workspaces started from trunk therefore
matched all of trunk with itself: on this repository, two real pull requests side
by side gave 9,169 pairs, of which 3,360 were a definition and its own copy.

The daily-use trial counts how many flags are correct and needs 80% (ADR-0036). A
flag is correct if both changes do the same job, so that one of them should have
reused or dropped its version.

## Decision

1. **Only what a workspace newly wrote is compared.** Its files are compared with
   its landing base, as in `omo status` (ADR-0033), and the definitions of both
   versions are matched. What is unchanged or renamed is not new.

2. **A definition that resembles one the change replaced is not new either.** If
   it scores at or above the threshold against a definition that the same change
   edited or deleted, it is that one edited, moved to another file, or extracted
   from it. A definition rewritten into something else does count as new.

3. **A workspace started from another change does not repeat its work.** After
   `omo workspace add --from <change>`, that tree counts as a second base, also
   after `omo op expire`.

4. **Every change of a stack is compared**, each with its own base, and changes of
   one workspace are never compared with each other.

5. **What is left out:** `impl` and `mod` blocks, because their contents are
   compared themselves; functions with a test attribute, because tests of
   different things look alike; and definitions under 20 words. Helper functions
   in test code are compared.

6. **One flag per duplicate.** The same text under the same path in both
   workspaces is a copy they share, not a duplicate. Between two workspaces a
   definition is in one flag at most, with its closest match, and a pair inside
   another flagged pair is dropped.

7. **The hashing embedder uses 4,096 buckets here instead of 256.** With 256,
   the words of two long functions fall into the same buckets and unrelated ones
   pass 0.85. The threshold stays 0.85.

Every flag shown is recorded for `omo stats` (ADR-0036), under the change that has
the definition, which in a stack may not be the one the workspace is on.

`omo dup <files…>` still compares everything in the files it is given.

## Measurement

`bench/dup` replays 44 past pull requests of this repository, from #15 to #74, as
if each pair had been in flight together: 1,141 new definitions, 946 pairs. The
flags were then judged one by one by reading both sides (`labels.tsv`).

| | Flags | Correct |
|---|---|---|
| All flags | 107 | 104 (97%) |
| Neither side in test code | 17 | 16 (94%) |
| Pull requests that were really open at the same time | 8 | 8 |

With 256 buckets the same rules raise 159 flags.

What these numbers do not say:

* The flags are not independent. Most are the same few test helpers written again
  in one test file after another.
* The rules were chosen on this data, and Claude did the judging. The trial is
  the independent test.
* Missed duplicates were not counted. The default embedder only sees shared
  words, so the same job in different words goes unflagged (ADR-0006).

## Consequences

* The two workspaces above (#63 and #64, unrelated work) now give no flag. With
  #65, which contains an older version of #64, 22,832 pairs become 12.
* A duplicate is only seen while both sides are in flight. Once one lands, its
  definitions are part of its base, and the other workspace is not told.
* A change that took over someone's code outside omo, with git say, and then
  edited it is flagged, because nothing records where the code came from.
* If a change's start expired from the op log (ADR-0029), only its edits since its
  last snapshot are compared, and `omo dup` says so.
* Only Rust is compared, and files with conflicts are left out.
* This is advice, not a gate, so it has no Verus model, like the rest of
  `omoplata-sem` (§7). Property tests check that no flag is within one workspace
  or between copies.
