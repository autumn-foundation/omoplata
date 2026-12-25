# ADR-0036: The trial is measured from a journal

**Status:** accepted

## Context

The design doc makes M3 a gate with three metrics and calls disappointing
numbers "a kill-signal, not a marketing problem" (§9): the share of merge
conflicts resolved automatically per tier, duplicate-work flags with their
precision sampled, and no interop corruption over a soak window. Mark approved
the bounds on 2026-12-24, for a 30-day trial:

| | Continue | Stop |
|---|---|---|
| Conflicts resolved automatically | 70% or more | under 40% |
| Duplicate flags that are correct | 80% or more | under 50% |
| Corruption | none | any |

Nothing recorded any of this. A merge that went well left no trace, `omo dup`
forgot what it printed, and nobody would know of corruption unless they ran into
it.

## Decision

1. **A journal, not the operation log.** Commands append what they did to
   `.omoplata/stats.jsonl`, one JSON record a line. It is evidence about past
   runs, not repository state: an undo does not take back that a merge
   conflicted, and `omo op expire` must not forget it. Recording never fails a
   command; it prints a note instead. Records hold no full object id, because
   `omo gc` would keep the object it names.

2. **A conflict is a file that a line merge cannot settle.** Every file whose
   content both sides changed is recorded where all repository merges pass
   (`tree_merge::merge_file`: land, push, reconcile, backport, `git import
   --merge`, and stack rebases), with the number of conflicts omo has and the
   number a plain three-way line merge has. That gives its tier:

   | Tier | Line merge | Omo |
   |---|---|---|
   | 1, commutation | clean | clean |
   | 2, structural | conflicts | clean |
   | 3, a person | either | conflicts, or no merge is possible |

   The target is judged on tier 2 out of tiers 2 and 3. Git merges the files in
   tier 1 as well, so counting them would let the trial pass on work omo did not
   do. The report shows the share over all files too. A tier 3 file that a line
   merge settles counts against omo, and the report names how many there are.
   Tier 0 is work with no file in common, so it has nothing to record.

   The unit is the file. Conflict regions of a line merge and of a structural
   merge are not the same things, so their counts cannot be compared.

3. **What is seen twice counts once.** A refused landing is tried again and
   `omo reconcile` previews one, so each merge has a key made of its path and
   three versions, and a flag has one made of its two sides.

4. **A person judges a flag.** `omo stats judge <id> correct` means both changes
   do the same job, so one should have reused or dropped its version. Only judged
   flags enter the precision, and the last verdict counts. `omo stats flags`
   lists unjudged flags in the order of their ids. Those are digests, so working
   from the top is a random sample, not a pick of the obvious ones. Scanning named
   files with `omo dup` is not recorded: only work in flight can be duplicate.

5. **Corruption is looked for.** It is any of:
   * an object whose bytes do not hash to its id, a broken pack, or a file of
     omo's own that no longer parses, met by any command;
   * a git object that does not round-trip (I9), or, in the repository that
     `omo verify --git` checks, one whose stored bytes cannot be unpacked;
   * a git commit that does not hold exactly the omo tree it stands for. Every
     bridged commit and every imported ref is compared path by path. The
     comparison reads both trees in full and ignores the id map, so it does not
     trust what the bridge trusts;
   * an object missing from landed content or a workspace's change;
   * a git object that a ref of the checked repository needs, directly or through
     its history, and that is gone (issue #77). Parents left out of a shallow
     clone and submodule commits are not needed. In a partial clone, or one that
     borrows objects from another, a gap can be intended, so this check is
     skipped with a note. A bridged commit that no ref needs is not damage: the
     clone may never have had the branch;
   * whatever a person reports with `omo stats incident`. A merge that silently
     dropped an edit is only found this way.

   `omo verify [--git <dir>]` runs all the checks at once. Checks that pass are
   recorded too, so **no incidents without a check is "no data", not a pass**.
   `omo stats dismiss` with a reason stops an incident from counting. It stays in
   the report, and counts again if it is found again.

6. **An interop failure is not corruption.** Git work that omo refuses or cannot
   finish, such as a repository with submodules, is listed apart. Mistakes in the
   command and refusals by design (a branch that moved) are not recorded.

7. **The verdict waits for the end.** `omo stats` shows how each target stands at
   any time, and an overall verdict after 30 days. Corruption alone ends the
   trial early.

8. **Journals add up.** `omo stats --also <clone or journal file>` joins the
   journals of several clones; the keys keep a shared event from counting twice.

The counting rules Z1-Z5 are machine-checked in
`verus/omoplata_stats_model.rs`, and the search for lost git objects, Z6, in
`verus/omoplata_reach_model.rs`:

| Rule | |
|---|---|
| Z1 | Every counted merge is in exactly one tier; line merges never raise the judged share. |
| Z2 | Recording a merge or flag again changes nothing. |
| Z3 | A flag's verdict is the last one given; correct flags are among the judged ones. |
| Z4 | Corruption found and not dismissed always means stop; without a check the answer is never "continue". |
| Z5 | A share is never both good enough to continue and bad enough to stop, and a better one never gets a worse verdict. |
| Z6 | A git object is reported lost if and only if the repository lacks it and a ref needs it. |

## Consequences

* A landing compares each contested file with a second, plain line merge. That
  costs one line merge a file, only for files both sides changed.
* `omo git import` and `omo git bridge` now read back what they wrote and fail if
  it differs.
* An amend low in a stack replays the changes above it, and each new content is a
  new merge. A conflict carried through many amends therefore counts many times.
* `omo merge-file`, `omo autorebase` and `omo absorb` are not recorded. The first
  two work on loose files, and the last moves one change's own edits.
* Two flags that name the same definitions in the same two changes are one flag,
  even after both were rewritten.
* The journal of a clone that is thrown away is lost with it. Copy it out first.
