# ADR-0016: Line-disjoint batch landing for a shared definition

**Status:** accepted. Closes the "incompatible-change batch disjointness"
future work of [ADR-0009](0009-named-landing-queues.md).

## Context

Tier-0 batch landing (ADR-0009, §5.10) decides whether several submissions can
land as one batch by intersecting their **definition supports**: the set of
definitions each changed relative to the queue's landed base. Two agents that
touched the same definition always collided, even when one edited the first
line of a function and the other its last line. ADR-0009 listed sharpening
this to "changed the same definition *incompatibly*" as future work.

ADR-0010 Phase 3 then made `omo land` auto-reconcile: the CLI folds every
landing through the gated structural merge against each change's true base, so
line-disjoint edits to one definition already land together through the CLI,
and the strict/permissive queue rule decides what happens to a real conflict.
The library rule, `land_batch_in_queue`, did not follow. It still refused every
shared definition, and the user guide still described that refusal. Library
callers and the CLI disagreed on the same pair.

## Decision

### 1. A shared definition collides only on lines that are not separated

`BatchGates` gains `line_edits`: per submission, per changed path, the line
edit (`Patch`) from the queue's landed base, computed by the new
`omoplata_work::line_edit(base, new)`. Two submissions collide on a path iff

1. their definition supports intersect (unchanged from ADR-0009), **and**
2. their line edits for that path are not **separated**: some hunk of one and
   some hunk of the other have no unchanged base line strictly between them.

So two edits to different lines of `fn priority_of` with at least one untouched
line between them batch. Edits to the same line, to adjacent lines, or two
insertions at one point refuse the batch as before. The `BatchOverlap` error
now names the first overlapping base line:
`src/lib.rs (fn priority_of) at base line 3`.

### 2. Separated, not merely commuting

The algebra's `commute` test (I10) admits two hunks that touch with no gap
between them, for example deleting line 3 and inserting before line 3. Both
application orders agree, but the line merge (`merge3`, diff3 semantics) treats
touching edits as one conflict region, and every landing path reconciles through
that merge (ADR-0013). If Tier-0 admitted a pair that the merge then carried as
a conflict value, a strict queue would refuse a batch that Tier-0 had approved.
Separation requires an unchanged line between hunks, which implies commutation
and is what `merge3` needs to merge cleanly. A proptest in
`crates/omoplata-work/src/queue.rs` checks both on random edits: every admitted
pair commutes, the two application orders agree, and `merge3` is clean and
equal to them. The proptest found the touching-hunk case, which is why the
rule is separation and not `commute`.

### 3. Missing line information can only refuse

A path with no recorded line edit on either side is judged by definition
support alone, exactly the ADR-0009 rule. Callers that build `BatchGates` by
hand keep working unchanged (they get the old rule). A caller that wants the
sharpened rule records `line_edit(base, new)` for every changed file, Rust or
not, so whole-file supports of non-Rust files also batch when their edits are
separated. `line_edit` is an LCS diff, quadratic in the file's line count, so
compute it only where the Tier-0 decision is used.

### 4. The CLI landing path is unchanged

`omo land` keeps landing through reconciliation (ADR-0010), which merges against
each change's *true* base and is the authority on content. The Tier-0 check is
not added in front of it: computed against the current landed base, it would
see two changes authored before an intervening landing as both "reverting" that
landing and refuse a pair that reconciliation merges cleanly. New CLI tests pin
the end-to-end behaviour that matches the library rule: line-separated edits to
one function land together on a strict queue with both edits in
`reconciled/<queue>`, and adjacent edits are refused there because they carry a
conflict value.

The CLI's `observe_batch_gates` leaves `line_edits` empty for the same reason:
nothing on its landing paths consumes the Tier-0 decision, and diffing a large
file there would cost memory and time for no admission change.

## Verification

`verus/omoplata_batch_model.rs` machine-checks the rule (17 verified, no
`assume` / `admit` / `external_body`):

- **L1** collision is symmetric;
- **L2** the sharpened rule admits every batch the definition rule admitted (no
  batch that landed before is refused now);
- **L3** in an admitted batch, two submissions sharing a definition have
  separated, hence commuting, line edits there (the I10 premise);
- **L4** any permutation of an admitted batch is admitted, so landing order
  inside a batch carries no meaning;
- **L5** with no line edits the rule is exactly the definition rule;
- **L6** the executable separation test equals the spec.

The commutation itself (disjoint edits applied in either order agree) is I10 in
`omoplata_algebra_model.rs`, proven for the length-preserving core; the general
length-changing case is ADR-0003's I5 item. The shipping Rust is guarded by the
unit tests, the proptest above and the CLI tests, not verified directly.

## Consequences

- Fleets editing different parts of one large function batch instead of
  serializing.
- `BatchGates` has a new public field. Code that constructs it with a struct
  literal must add `line_edits` (or use `..Default::default()`); leaving it empty
  keeps the old behaviour.
- The rule is line-based, so a reformat that touches every line of a definition
  still collides with any other edit to it. Structural (AST-level) disjointness
  inside one definition is not attempted.
