# ADR-0032: Conflicts are stored as values, not marker text

**Status:** accepted. Implements design doc §5.4 in storage. Amends
[ADR-0011](0011-scriptable-conflict-outcomes-and-resolve.md) (what
`omo conflicts --repo` and `omo resolve` read) and
[ADR-0009](0009-named-landing-queues.md) (what the strict rule checks).

## Context

Omoplata said a conflict is a value, but a landed conflict was a file with
`<<<<<<<` lines in it. Every later step (the strict rule, `omo conflicts`,
`omo resolve`, a merge on top) searched the text for those lines to find out
whether the file was conflicted.

Text cannot answer that question. A test fixture, a merge tool's source or a
page of documentation may contain a complete marker block and carry nothing.
On this repository the search found 13 conflict values, none real, so no
strict queue would accept omoplata's own source. The search could be wrong in
the other direction too: a line merge could tear a marker block, and the
pieces no longer counted.

## Decision

Whether a file is conflicted is a fact about how it is stored. No repository
command decides it by looking at text.

### The value

`omoplata_algebra::FileTerm` is a file as a list of `FileLine`s. Each is a line
of text or a whole `ConflictTerm { base, left, right }`, whose sides are lists
of `FileLine`s again, so conflicts nest. `base` is optional: a value edited by
hand, or read from an old repository, may not have one.

### The stored form

A file with conflicts is an `Object::Conflict`, and its tree entry has the
kind `conflict`, or `conflict-exec` for an executable file
([ADR-0031](0031-file-kinds-in-trees.md) merges that bit on its own).
Each record is one line that starts with a tag:

```text
 fn greeting() -> &'static str {
<
     "hello from w1"
|
     "hello"
=
     "hello from w2"
>
 }
```

A space tags text; `<`, `|`, `=` and `>` are structure. Text can never be read
as structure because it always follows a space. A file without conflicts is
always an ordinary blob, so its id does not change, and a tree is free of
conflicts exactly when it has no entry of either kind. That is what a strict queue
checks.

### Four boundaries where a value meets text

```mermaid
flowchart LR
    S[(object store<br/>tagged records)] -->|render| W[working copy<br/>marker blocks]
    W -->|reread| S
    S -->|escape or token| D[merge drivers<br/>and kernel gate]
    D -->|unescape| S
    S -->|render| G[git]
    G -->|reread| S
```

1. **Working copy.** `omo switch` and `omo workspace add --from` write marker
   blocks, as before. If the file's own text already has a marker of seven
   characters, the real ones are written longer. When the workspace is
   snapshotted, only files that were conflicted in its last tip are read for
   markers, and only markers of that length count. The stored value records
   that length when its text no longer needs it (#68): otherwise deleting the
   marker-like text would hide the conflict from the next snapshot of the same
   working copy. Removing a block resolves
   it. A block with missing or misplaced markers is a half-finished resolution:
   `omo submit` and `omo land` refuse it (exit 2) and name the file, and
   `omo switch --force` can still discard it.
2. **Merges.** `omoplata_drivers::merge_terms` is the only way values pass
   through a driver. Marker-like text is escaped with a private-use character
   first, so every marker a driver sees is real. Only the Rust driver sees
   inside a value. Every other merge sees one line per value, so it can move or
   drop a value and cannot tear it. Escaping is one-to-one on lines, so what
   the kernel certifies about the escaped files holds for the files.
3. **`omo resolve`.** It replaces the stored value. The replacement is text, so
   it cannot add a value. A `--with` file that contains marker lines is still
   refused by default, since that is usually a mistake; `--allow-markers`
   accepts it.
4. **Git.** Git has no conflict entry, so the bridge writes marker blocks. The
   git id of such a file is not recorded as equal to the omoplata object. On
   import, the text is read back by the same rules as a working copy
   (`PriorConflicts`), so an unchanged, edited or renamed file keeps its value.

### Repositories written before this change

Their landed conflicts are marker text in blobs. The provenance record that
`omo resolve` uses for bases (ADR-0011) already lists each one by path and
content. A block that matches a record is lifted into a value when the tree is
read; other marker text is text. Nothing is rewritten in place, and the next
landing stores the new form. Their markers always have seven characters. If
such a file has other marker-like text and someone edits a side of its
conflict, nothing tells the two apart, so `omo submit` and `omo land` refuse
the file until the block is removed.

## Invariants

`verus/omoplata_conflict_term_model.rs` proves, with no `assume` or `admit`:

- **V1** escaping a text line and unescaping it gives the same line.
- **V2** an escaped line is never a marker, and a file made from text carries
  no conflict, whatever the text is.
- **V3** a written file reads back as itself, with conflicts, bases and nesting
  intact, so one file has one stored form.
- **V4** the token that stands for a value in a line merge names that value for
  as long as the table grows.
- **V5** the chosen marker length is one no text line has, so every line of a
  working copy reads back as what it was, however often it is read.
- **V6** a file is stored as a conflict object exactly when it carries a
  conflict, and a strict queue admits a tree exactly when no file does.

The model covers the format, not the shipping code. Unit and property tests in
`term.rs` and `terms.rs` check the same statements on real text, and
`crates/omoplata-cli/tests/conflict_values.rs` checks them through the binary.
One of those tests lands this repository's own source on a strict queue.

## Consequences

- This repository lands on a strict queue with 0 conflict values, down from 13.
- Typing a marker block into a clean file does not create a conflict. Before,
  a strict queue refused such a file. A leftover marker is now a job for the
  queue's validator, like any other mistake in the text.
- An older `omo` cannot read a tree that has a conflict entry. It can read
  every tree that has none.

## Limitations

- A value is recognized in a working copy through the workspace's last tip. If
  a conflicted file is renamed **and** edited in one snapshot, its markers
  become text. A rename alone is recognized.
- In an old repository, a file can hold both a real conflict and its own
  seven-character markers. Editing that file turns the conflict into text;
  `omo resolve` still resolves it as a value.
- In an old repository, a conflict nested in another's side was never recorded,
  so the inner one stays text inside the outer one's side.
- `omo conflicts <file>`, `omo merge-file` and `omo rebase` work on loose files
  with no repository behind them, so they still read and write markers.
- Only text can hold a conflict. A symlink or a binary file changed on both
  sides still refuses the landing (ADR-0031).
- `omo autorebase` stores single rendered files, not trees. They never reach a
  queue.

## Alternatives considered

- **Escape marker-like text in blobs.** This changes the ids and bytes of
  ordinary files and breaks the exact git round trip (I9) for every file that
  mentions a marker.
- **Keep marker text and list the real blocks beside the tree.** Two records of
  one fact can disagree, and every merge would have to update line positions.
- **Store base, left and right as whole files.** One conflicted definition
  would make the entire file conflicted, so later landings on the other
  definitions could not merge.
