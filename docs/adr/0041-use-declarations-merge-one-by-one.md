# ADR-0041: `use` declarations merge one by one

**Status:** accepted.

## Context

`use` declarations are no items to the Rust driver. They are part of the text before
an item, which it merges by lines. `cargo fmt` puts them in one block without blank
lines, so two changes that each add one, or edit two next to each other, conflict.
Replaying the merges of all past pull requests, 7 of the 23 Rust files left in
conflict had no other conflict than this.

## Decision

1. Where the line merge of the text before an item, or at the end of a file,
   conflicts, the driver cuts that text at its `use` declarations
   (`crates/omoplata-drivers/src/rust/uses.rs`). A declaration with the comments and
   attributes before it is one unit. What is about the whole file (`#![..]`, `//!`)
   stays above them all.

2. **A declaration is known by its visibility and the module it imports from**, so
   `use a::B;` turned into `use a::{B, C};` is an edit. If a version has two for one
   module, the full path tells them apart. If that is not enough either, the conflict
   stays.

3. One side's addition, edit or deletion is taken. Both sides' additions at one place
   are ordered by path if every version is, else left first.

4. **These stay a conflict:** a declaration that both sides changed or added
   differently, one that both dropped while one of them wrote another for the same
   module, sides with different orders, and any merge that would import a name more
   often than each version does. A comment above the first declaration may be for
   the whole list, so two declarations added under it conflict too.

5. The units are a certificate inside the item's own (ADR-0013), so the kernel checks
   them. It needed no change, and C1-C5 cover this as they are. The item itself may
   have changed on one side.

## Two edits of one list

Merging the names of `use a::{A, B}` when both sides changed the list was planned and
left out. The result has to be wrapped again, which writes lines neither side wrote, so
the kernel would need a new rule. The past conflicts do not justify that. Of the three
files that needed it, a union of the names is right in one. In another it brings back a
function that the merge had removed, and in the third both sides had added different
lists for a module whose functions one of them renamed.

## Measurement

4 of the 7 files now merge, each byte for byte as the pull request ended up. Together
with ADR-0040, 39 of 86 past conflicts resolve (45%). The other 19 Rust files conflict
in lists as above or in code. The rules were made while looking at these files.

## Consequences

* A clean merge can still fail to compile, for instance if one side stops importing a
  name that the other starts to use. The queue's validator is for that (ADR-0007).
* `use` declarations inside functions are merged with the function, by lines.
