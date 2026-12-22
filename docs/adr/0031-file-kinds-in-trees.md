# ADR-0031: Trees record executable bits and symlinks

**Status:** accepted. Replaces the mode handling of
[ADR-0012](0012-git-round-trip-on-real-repos.md) and
[ADR-0014](0014-merging-diverged-git-work-into-trunk.md), and lifts the fidelity
limitation in [ADR-0005](0005-git-interop-roundtrip-gate.md).

## Context

A tree entry was a blob or a tree. Whether a file was executable or a symlink had
nowhere to go:

- a snapshot skipped symlinks without a word, and dropped executable bits;
- a checkout wrote scripts without the bit and symlinks as text files;
- the git bridge guessed: a path that git already had kept its old mode, and a new
  one became `100644`. `chmod -x` in omo could never reach git.

Landing had a related gap. It read trees through scratch directories as UTF-8
text, so a binary file was dropped from `reconciled/<queue>` as well.

## Decision

1. **The entry's kind word says what the file is.** A tree line stays
   `{kind} {id} {name}`. To `blob` and `tree` we add `exec` and `symlink`. A
   symlink's object is a blob holding the raw target, as in git.

   A tree of plain files and directories keeps its bytes and its id, so old
   repositories load as they are. A separate mode column would have changed every
   tree id. A later kind is one more word.

2. **Landing and merging work on `path -> (kind, id)`, not on text in a
   directory** (`omoplata_work::tree_files`). Only a file both sides changed is
   read as text.

3. **The executable bit merges on its own, apart from the content.** `chmod +x`
   on one side and an edit on the other both land. The bit never conflicts: when
   the sides differ, one of them equals the base.

4. **A symlink is taken whole from one side.** Two different changes to one, or
   to a binary file, refuse the landing and name the paths. They cannot be carried
   as conflict values, which are lines of text.

5. **A change that replaces a directory with a symlink (or a file) removes what
   was in it.** If someone else changed a file in there meanwhile, the landing is
   refused.

6. **A changed kind counts as a change.** `omo backport` refuses to carry an
   approval forward over a `chmod` nobody reviewed.

7. **A filesystem that cannot show kinds does not erase them.** Windows has no
   executable bit, and some mounts (FAT, a Windows drive under WSL) show the same
   bits for every file. There, a file keeps the kind the change already tracks.
   This is git's `core.fileMode=false`, but detected: when a bit looks changed,
   the scan tests one temporary file. Windows checkouts write a symlink as a text
   file holding its target, as Git for Windows does by default.

8. **A checkout refuses a tree with an entry named `.git` or `.omoplata`**, in any
   case, before it touches the disk. Without executable bits, a planted
   `.git/hooks/post-commit` was inert. With them it would run.

### Old repositories

An omo before this ADR recorded every imported file as plain. Reading that as
"someone removed the bit" would strip every mode in git on the next bridge.

- **The bridge compares with what was recorded.** Each parent is now a pair: its
  git tree, and the omo tree it was recorded as. If git has a mode the record does
  not show, a still-plain file keeps git's mode. Otherwise the kind decides.
- **Importing the commit trunk is at re-records trunk with its kinds.** A
  fast-forward import does the same. An import that merges first restores the
  kinds the old record lost, and then merges.
- **The git id map takes the new id** for a tree or commit imported again. Blob
  entries still never change.

## Verification

`verus/omoplata_file_kind_model.rs`:

| | Property |
|---|---|
| X1 | Kind words and git modes read back as written, and old trees keep their bytes. |
| X2 | A merge keeps every one-sided change to the bit and to the content. |
| X3 | The bit always merges, and swapping the sides changes nothing. |
| X4 | A scan right after a checkout records the tree's kinds on every filesystem. |
| X5 | The bridge writes the kind's mode; only a mode the record lost is inherited. |
| X6 | Restoring kinds repairs exactly the files whose kind was lost. |

`crates/omoplata-cli/tests/file_kinds.rs` runs import, checkout, edit, land and
bridge through the binary, for new repositories and for old ones.

## Consequences

- An older `omo` cannot read a tree that uses the new kinds. It stops with
  `corrupt object: tree entry: bad kind`. Upgrade every machine that shares a
  repository, remotes included, before landing an executable or a symlink.
- A workspace checked out by an older `omo` keeps its text-file symlinks and plain
  scripts until the next `omo switch`. Landing it does not undo the kinds on
  trunk.
- A symlink that an older `omo` skipped shows up as a new file in the first
  snapshot after the upgrade.
- Only the owner's executable bit is recorded, as in git. Other permission bits
  are not. Submodules are still refused.
- Deleting a file in a change still does not remove it from trunk, except as in
  point 5. A workspace started without `--from` holds none of trunk's files, so a
  missing file does not mean a deleted one.
