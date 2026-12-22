# ADR-0033: `omo status` and `omo diff` compare a workspace with its landing base

**Status:** accepted.

## Context

`omo status` printed a placeholder, and `omo diff` could only compare two files
on disk. To see what a workspace had changed, a user had to land it or export
both trees.

Both commands need one tree to compare the working copy with. The change's tip
is the obvious candidate, but any command that snapshots (`omo stack`,
`omo submit`) moves the tip to the working copy, so the changes would vanish
from view the moment they were recorded. The queue's current head is wrong the
other way: everything others landed since would look like something this
workspace reverted.

## Decision

1. **The base is the one landing uses (ADR-0023).** If the change has landed on
   the queue, it is that landed tree. Otherwise it is the queue's merged head as
   of the change's first snapshot. A change with no snapshot yet uses the
   current head, because that is what its first snapshot would be authored
   against. `--queue` picks the queue, `trunk` by default, as for `omo land`.

2. **The working copy is read with `snapshot_workspace` (ADR-0030).** What is
   shown is exactly what the next snapshot would record, so ignored files stay
   out. The scan stores the objects it reads, as `omo switch`'s dirty check
   already does; `omo gc` removes any that never get used. Neither command
   writes to the op log.

3. **A base file the workspace never held is not a deletion.** A workspace added
   without `--from` starts empty, and listing all of trunk as deleted would
   bury the real changes. A missing file counts as deleted only if the change's
   first snapshot, its tip or its landed tree has it. `omo status` counts the
   others in one line.
   `omo op expire` keeps each live change's first tree in the checkpoint
   (`first`) for this. A checkpoint written before that lacks it, and then every
   missing base file is listed as deleted: hiding a real deletion would be worse.

4. **If the authoring base has expired** (ADR-0029), the last snapshot is the
   base, and `omo status` says so. Landing refuses such a change, but a report
   can be less than complete as long as it says what it is compared with.

5. **`omo status` shows every workspace when none is implied**, by `--workspace`,
   by being the only one, or by the current directory. `omo diff` asks for
   `--workspace` instead. `omo diff <base> <target>` still compares two files.

The rules are machine-checked in `verus/omoplata_changes_model.rs`:

| | Property |
|---|---|
| Y1 | Nothing is reported exactly when the working copy equals the base, up to base files the workspace never held. |
| Y2 | Applying the report to the base, and dropping the never-held files, gives the working copy. |
| Y3 | Skipping a directory whose two subtrees have one id loses no change. |
| Y4 | A base file missing from the working copy is reported as deleted or counted as never held, never both and never neither. |
| Y5 | Right after a landing the report is empty, and after one edit it is exactly that edit, whatever else landed. |

## Consequences

* **A deletion is shown but does not land.** `omo land` folds in only files the
  change still has, so a deleted file stays on trunk. This was already so; the
  `D` line makes it visible. After such a landing the base is the landed tree,
  so the deletion is no longer shown although trunk still has the file.
* A rename shows as a delete and an add. `omo track` follows definitions across
  one.
* A changed executable bit, a new symlink and a conflicted file (ADR-0031,
  ADR-0032) are named after the path, in the words `omo cat` uses.
* The diff has no context lines, like the two-file form.
