# ADR-0011: Scriptable conflict outcomes and `omo resolve`

**Status:** accepted. Implements issues #35 (scriptable outcomes) and #33
(`omo resolve`). Builds on ADR-0009 (queues) and ADR-0010 (reconciliation).

## Context

A permissive queue lands work that carries conflict values (§5.4): its
`reconciled/<queue>` head holds `<<<<<<<` / `=======` / `>>>>>>>` blocks. That
is the point of the working model (the queue never blocks), but a dogfooding
pilot on 0.1.0 found that the outcome was hard to see and the values were hard
to clear:

- **Carrying was reported only in human prose on stderr.** `omo land` exits 0
  (correctly) and prints `reconciled/trunk: … 1 carrying 1 conflict value(s)`
  on stderr. A script had to regex that line or be silently wrong.
- **Exit 2 meant two things.** `omo conflicts`, `omo reconcile` and
  `omo merge-file` exited 2 for "values present", which is also clap's exit
  code for a usage error and `omo`'s code for any runtime error. `omo conflicts`
  also rejected `--repo`, and that rejection was exit 2 too.
- **Resolution had no verb.** The only recipe was: switch a workspace onto
  `reconciled/<queue>`, hand-edit the markers out, snapshot, submit against the
  reconciled change, land, and check from a fresh materialization. Nothing
  printed that recipe, nothing showed the common ancestor (the block shows only
  *onto* and *mine*), nothing recorded that a resolution happened, and nothing
  stopped a resolver deleting both sides by accident.

## Decision

### 1. One exit code per outcome

| code | meaning |
|------|---------|
| 0 | success; nothing unresolved |
| 1 | a fresh conflict (merge / admit / rebase did not produce a clean result) |
| 2 | the command failed: usage error (clap) or runtime error |
| 3 | success, but conflict values are carried |

Code 2 stays "failed" because clap owns it. "Values present" moves to 3 in
`omo conflicts`, `omo reconcile`, `omo merge-file` and `omo resolve list/show`.
`omo land` and `omo resolve apply` still exit 0 when the queue carries values:
landing on a permissive queue succeeded, and `set -e` scripts should not break
on it. They report the count as data instead (below). The constants live in
`crates/omoplata-cli/src/exit.rs`.

This is a breaking change for scripts that tested `== 2` for "values present".
It is deliberate: those scripts could not tell values from a typo.

### 2. `--json` on the commands automation builds on

`omo land`, `omo reconcile`, `omo conflicts` and every `omo resolve` verb take
`--json` and print one JSON object on stdout. The land and reconcile reports
include `reconciled.carried` and `reconciled.conflicted_files`; the conflicts
listing includes, per value, `queue`, `path`, `index`, `definition`, `line`,
`end_line`, `onto_lines` and `mine_lines`. Field names are interface: they may
be added to, never renamed or removed. Errors still go to stderr with exit 2.

### 3. `omo conflicts` gets a repository mode

With only a path, `omo conflicts` scans a working file exactly as before. With
`--repo` or `--queue` (or with no arguments at all), it materializes every
`reconciled/<queue>` head from the object store and lists the values in them,
optionally filtered by a tree-relative path. No workspace is needed. Empty
`omo ref list` and `omo op log` now print `(no refs)` / `(no operations)` on
stderr, keeping stdout parseable.

### 4. `omo resolve list | show | apply`

- **list** — the repository-mode listing (requirement 1 of #33).
- **show** — for one value (picked by `--def`, `--index`, or as the file's only
  value): the definition in the common ancestor (*base*), the landed mainline
  (*onto*, the block's left side) and the incoming change (*mine*, its right
  side), labeled, and only that definition (requirement 2).
- **apply** — `--take onto|mine` or `--with <file|->`:
  1. materialize the head and splice the resolution over exactly that value;
  2. snapshot it and append an `OpKind::Resolve` operation making it the tip
     of a fresh `resolve/<queue>/<seq>` change, inside the op-log lock and only
     if `reconciled/<queue>` has not moved since step 1;
  3. submit it (`resolve-<queue>-<seq>`), approved by the resolver unless
     `--pending`, and land it through the queue's normal gates;
  4. re-materialize the new head from the object store and check the value is
     gone; fail loudly if it is not (requirements 3 to 5).

  `--pending` stops after the submission and prints the approve/land commands,
  for queues that want a second reviewer on resolutions.

**Why land instead of moving `reconciled/<queue>` directly.** A direct ref move
would be simpler, but it would bypass the queue's approval rule and P9
validator for content that is, after all, new code. Landing keeps one path into
a queue's state.

**Why base needs provenance.** The block carries only two sides; the common
ancestor is gone by the time anyone looks. Reconciliation knows all three, so
when a merge produces a new value it records `{queue, path, definition, change,
base, onto, mine}` in `.omoplata/conflicts/<key>.json`, keyed by a content hash
of the value's two sides. The key survives the value riding through later
reconciliations unchanged, and recording is idempotent. The record is metadata,
not state: a missing one only means `show` says the base was not recorded.

**Trivial three-way folds.** Landing a resolution folds
`merge(base = carrying head, left = carrying head, right = resolved)`. When one
side equals the base, reconciliation now takes the other side byte for byte
instead of re-rendering it through a driver. This is the standard three-way
identity, and it also fixed a structural-driver quirk that dropped the trailing
newline of a newly added file on first landing.

### 5. The splice is specified and proved

`verus/omoplata_resolve_model.rs` models the document as `Seq<int>` and proves:

- **R1 locality** — lines before the block keep their index; lines after it
  keep their content, shifted by `|r| - (e - s)`.
- **R2 exactly one value removed** — a block with one start marker, replaced by
  a marker-free resolution, leaves every other value in place.
- **R3 sides are resolutions** — both sides of a well-formed block are
  marker-free, so taking either satisfies R2.
- **R4 no accidental deletion** — an empty resolution is admitted only with
  `--allow-delete`. A hand edit that still contains marker lines is refused.

`omoplata_drivers::resolve::resolve_value` is the shipping twin, checked by unit
tests on whole-definition and line-granular values.

## Consequences

- Scripts branch on exit codes and read counts from JSON; nothing scrapes
  stderr.
- Resolving is one command with an op-log record, a submission and a landing,
  and its success is verified rather than assumed.
- Resolution changes land like any other change, so they appear as
  `public/resolve/<queue>/<seq>` refs and in the op log.
- Values produced before this change have no provenance; `show` still prints
  onto and mine and says the base was not recorded.

## Non-goals

- An interactive editor flow (`$EDITOR`). `--with -` reads stdin, which an
  editor wrapper can feed.
- Resolving a value inside a workspace's own draft change. `omo conflicts
  <file>` still lists those; hand-editing remains the path there.
- `--json` for every command. Added where automation was observed to need it.
