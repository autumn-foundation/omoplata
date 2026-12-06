# ADR-0013: Kernel admission on every merge path

**Status:** accepted.

## Context

The design doc's soundness promise is I8: every merge the system emits either
carries a checked witness or is a conflict value (P1, untrusted proposers and a
trusted kernel). Before this decision, only `omo merge-file` enforced it. The
reconciliation behind `omo land`, `omo push` and `omo reconcile` called the
merge driver and wrote its output to `reconciled/<queue>` unchecked.

Two things made simply calling `kernel::certify` there the wrong fix:

1. **The line kernel refuses the headline case.** `certify` admits a proposal
   only if it equals the kernel's whole-file line merge. Two agents appending
   different functions at the end of one file anchor at the same line, so the
   line kernel calls it an overlap. Gating landing on it would turn the merges
   omoplata exists for into conflicts.
2. **The structural driver was losing changes.** It kept the base's text
   between items. Doc comments, attributes such as `#[derive(..)]`, and comments
   after the last item are separate syntax nodes that live in that gap. A
   one-sided edit to any of them vanished when the other side edited elsewhere,
   and `omo land` put the result on trunk. The driver also moved every added
   item to the end of the file.

## Decision

### 1. Merge certificates (`omoplata_algebra::certificate`)

A proposer may hand the kernel a `MergeCertificate`: each input cut into units,
each unit's text on every side where it is present, and each unit's merged
text. The kernel parses nothing. `verify_certificate` checks:

- **Conservation (I11):** each side's units, in that side's order, concatenate
  to exactly that side's text.
- **Per-unit admissibility (I8):** `unit_admissible` accepts a unit's merged
  text only if both sides agree, or one side is unchanged and the other side's
  version wins (an edit, add or delete), or the unit is present on all three
  sides and the line kernel `admit`s it with a commutation witness. A delete
  against an edit is refused.
- **Order:** emitted units appear in every side's own order, so a move made on
  one side is never undone and an added unit stays where its author put it.
- **Result:** the merged units concatenate to exactly the proposal.

A container unit (`impl`, `mod`, `trait` merged member by member) carries a
nested certificate between a prefix and suffix shared byte for byte by all
three sides.

A bad cut can only produce a refused certificate. Every byte of every input is
placed, and every placed difference is merged by a rule the kernel checks.

C1-C4 in `verus/omoplata_certificate_model.rs` prove what the per-unit rule
buys: a one-sided change is never lost, an admitted text is never one neither
side wrote except via the line kernel, the rule is symmetric, and over a whole
level the result is exactly the changed side.

### 2. Drivers emit certificates

- The **Rust driver** treats each item *together with the trivia before it* as
  one unit, and merges the trailing text three-way. This fixes the dropped doc
  comment, attribute and trailing comment. An added item is placed right after
  the nearest preceding item on its side that survives from the base, instead
  of at the end of the file.
- The **line driver** certifies a clean `merge3` with one unit per aligned
  region (`merge3_regions`). This admits identical edits on both sides, which
  the whole-file line kernel cannot witness.
- **Mergiraf** emits no certificate.

### 3. One gate (`omoplata_drivers::gate::admitted_merge`)

`omo merge-file` and the reconciliation behind `land`/`push`/`reconcile` both
call the same gate:

1. driver conflicts are returned as they are;
2. a clean proposal whose certificate verifies is admitted;
3. else one equal to the kernel's witnessed whole-file line merge is admitted;
4. else the kernel's own clean line merge, itself certificate-checked, replaces
   the proposal;
5. else the merge is downgraded to the kernel's conflict values, rendered with
   markers so the queue counts them as carried.

The gate has two kinds of output, a checked merge or conflict values, as I8
requires. Admitted merges that carry conflict values from their inputs are now
checked too; `merge-file` used to skip the kernel for them.

## Consequences

- `omo merge-file` admits clean Rust structural merges it used to downgrade;
  the two-appends example exits 0 with `kernel: admitted (merge certificate: N
  units)`.
- `omo land` cannot put an unchecked driver merge on trunk. When the kernel
  refuses a proposal, `land` says so on stderr.
- Two sides adding an identical item with different blank lines before it no
  longer dedupe; they conflict. Units compare with their trivia.
- Mergiraf proposals are admitted only when they equal the kernel's own line
  merge. A Mergiraf certificate is future work.
- Order checking assumes the proposer's added units can sit next to surviving
  ones in any order the sides allow; for Rust items that order carries no
  meaning beyond `macro_rules!` textual scoping, which the driver keeps by
  placing additions where they were written.
