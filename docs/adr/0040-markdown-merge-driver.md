# ADR-0040: Markdown merges by block, table row and list item

**Status:** accepted.

## Context

The trial needs 70% of conflicts resolved, and stops under 40% (ADR-0036). Replaying
the merges of all past pull requests of this repository, `omo` resolved 3 of 86
conflicting files. Of the 83 left, 39 were Markdown, the largest group, because
Markdown had no driver of its own and was merged by lines.

Nearly all of those conflicts were not disagreements. Both sides had added a row to
the ADR index or a section to `verus/README.md`, had edited two rows next to each
other, or had merged the same earlier branch and gone on from there.

The certificate of ADR-0013 can already admit such merges. What the kernel cannot
know is whether two additions are two things or two versions of one. A wrong guess
there is worse than a conflict.

## Decision

`.md` and `.markdown` files get the driver `markdown`
(`crates/omoplata-drivers/src/markdown.rs`).

1. **The line merge goes first.** If it is clean, it is the result. The driver only
   looks at conflicts, so no merge that worked before changes.

2. **A conflict is widened to whole blocks**: headings, paragraphs, tables, lists, code
   blocks. `pulldown-cmark` does the parsing, so a `#` in a code block is not a heading.
   A block with the blank lines before it is one unit. A table or list that both sides
   changed is merged by rows or items.

3. **What one side changed takes that side's version**, also next to a change of the
   other side. If both changed a unit, only a clean line merge of it counts.

4. **Additions of both sides at one place stay only if names tell them apart.**

   | Added | Its name | Order |
   |---|---|---|
   | table rows | the visible text of the first cell | by name if the table is sorted, else left first |
   | list items | the bold text, code or link they start with | the same |
   | sections | the heading; everything under it moves along | left first |
   | paragraphs | the same as items, if the section already has a paragraph like that | left first |

   One name with one text is kept once. These stay conflicts:

   * one name with different text, such as two ADRs with the same number;
   * anything without a name, such as two plain list items;
   * new steps of a numbered list, and two new sections with numbers in their
     headings;
   * new sections of different levels, or ahead of text or a subsection that would
     end up under the last one;
   * additions where a side deleted or replaced the entry next to them;
   * rows for a table whose number of columns changed;
   * a name that two sides added at two places of one table, list or section;
   * a link label that the two sides give different targets, or a footnote they both
     define. Labels count in the whole file, so one side's link would lead to the
     other's target.

   Names are compared by their text, so `` `n` `` and `**n**` are one name.

   Text that one side adds at the end of a section goes before a new section of the
   other side.

5. **The result is parsed again.** Every line must be in the kind of block it was in
   where it came from. This catches a paragraph that runs into the one before it, or
   a fence that swallows what follows. Each line must also be there as often as both
   sides' changes make it, so a line that one side deleted does not come back because
   the other side wrapped it in something.

6. **The kernel decides.** A merge comes with a certificate for `verify_certificate`.
   If one conflict of a file is settled and another is not, the settled part is
   checked the same way and the other stays a conflict value.

`verus/omoplata_additions_model.rs` proves the rule for additions (MD1-MD3): both
sides' entries all survive in order, no name appears twice, two contents for one name
always refuse, and swapping the sides changes at most the order.

## Measurement

The replay of the past merges, at the commit this is based on:

| | Before | After |
|---|---|---|
| Markdown files with a conflict, resolved | 1 of 40 | 33 of 40 |
| All files with a conflict, resolved | 3 of 86 | 35 of 86 |

Compared with what the pull requests ended up with, 27 of the 33 are the same byte for
byte. Five have the same sections in another order. In one, the person merging had
written more text, which no merge could know. None lost, doubled or mixed anything.

The 7 that stay are five where both sides rewrote the same row, heading or paragraph,
and two where one side replaced a heading that the other added a section before.

The rules were made while looking at these conflicts, so the table flatters them. As a
second check, successive edits of the same files were replayed as if made in parallel:
33 more conflicts, 25 merged exactly as history went, 8 left, none merged differently.
That is still this repository, with its habits. The trial is the independent test.

## Consequences

* At 41% of past conflicts, the forecast is just above the point where the trial stops
  and well below its target. Rust and `ci.yml` are most of the rest.
* A clean merge can still be wrong in meaning, as with any merge: two new sections can
  contradict each other.
* A file that carries a conflict value from before is merged by lines (ADR-0032).
* Two sides that both change one nested list, one table cell or one row conflict.
* `pulldown-cmark` is a new dependency of `omoplata-drivers` (MIT, without default
  features). Mergiraf was no alternative: it is optional, and its proposals carry no
  certificate of their own (ADR-0013).
