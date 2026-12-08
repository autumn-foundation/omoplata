# ADR-0023: A re-landed change merges from its own landed tip

**Status:** accepted.

## Context

`omo land` folds each change onto the queue's merged trunk
(`reconciled/<queue>`) as a three-way merge, one file at a time:
`merge(base, left = head, right = change)` (ADR-0010, Phase 3). `base` must be
the content the change's tree was last in sync with, so that `base → change`
is the author's edit and `base → head` is everyone else's.

Until now `base` was always the queue's trunk as of the change's **first**
snapshot (`refs_at` its first `Commit`). That is right for a change's first
landing. It is wrong for every landing after that. A workspace keeps one
change across landings (`ws/<name>`), so once it lands, its old content is in
the head but not in the base. When the author edits and lands again, the old
content and the new content both look like additions on top of the authoring
trunk:

```console
$ omo land s1            # lib.rs: fn a() { 1 }      -> clean
$ omo land s1            # edited: fn a() { 10 }     -> 1 conflict value
reconciled/trunk: 0 file(s) merged clean, 1 carrying 1 conflict value(s)
$ omo land s2            # unchanged since           -> nested markers
[trunk] lib.rs: malformed conflict markers (skipped)
```

A strict queue refused the second landing outright. Every workspace that
landed more than once hit this.

## Decision

1. **A change already landed on the target queue diffs from its own landed
   tip.** `omoplata_work::change_base` reads the change's landing on the queue
   through `find_landing` (so a pre-ADR-0022 trunk ref counts). If there is
   one, `reconcile_core` materializes that tree as the base. If not, it keeps
   the authoring-trunk base, and a backport's first trip into another queue
   keeps its cherry-pick base from the source queue (#36).

   The landed tip, not the trunk after that landing, is the right base. The
   workspace never pulled what landed before or after it, so a trunk-based
   base would read the change's stale copy of other files as reverting them.

2. **The trivial three-way step is one shared function.**
   `omoplata_work::trivial_merge` decides "only one side changed" for
   `reconcile_core` and is what the tests and the model check. With the new
   base, re-landing unchanged content keeps the head, and re-landing an edit
   that nobody else touched yields exactly that edit, without calling a
   driver.

3. **Real conflicts still surface.** If someone else changed the same lines
   after the change last landed, the fold reaches the driver as before and a
   conflict value is carried (or refused on a strict queue).

The rules are machine-checked in `verus/omoplata_reland_model.rs`:

| | Property |
|---|---|
| E1 | Re-landing unchanged content keeps the head exactly, with no conflict, whatever landed since. |
| E2 | Re-landing an edit when the head still holds the change's landed content yields the edit, with no conflict. |
| E3 | The trivial step's result is always the head or the change. |
| E4 | A landed change's base is its landed content; a landing records the next landing's base and leaves other changes' bases alone. |
| E5 | On the land-edit-reland trace the new rule ends at the edit cleanly; the old rule sends the second landing to the driver whenever the authoring base, v1 and v2 differ. |

The model treats file content as opaque and the merge driver as
uninterpreted, so the theorems hold for any driver. Unit and property tests in
`crates/omoplata-work/src/relanding.rs` check the shipping functions, and
`crates/omoplata-cli/tests/reland.rs` covers the CLI: edit and re-land under
the same or a new submission id, unchanged re-lands, work landed by others in
between, a true conflict, and a strict queue.

## Consequences

* No data migration. The landed refs already record each change's landed tip.
* Undoing a landing (`omo op undo`) removes its ref, so the change falls back
  to its authoring base, which is what it was before that landing.
* A change rebased onto newer trunk after landing (`omo autorebase`) still
  diffs from its landed tip. The trunk content it picked up then appears on
  both sides of the merge as the same edit; `trivial_merge` takes it when the
  whole file agrees, and otherwise the driver sees identical edits.
* `omo reconcile` previews use the same base, so previewing a landed change
  that has not moved is now a no-op instead of a conflict.
