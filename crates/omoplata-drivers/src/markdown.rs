//! The Markdown driver: a line merge whose conflicts are looked at again as
//! blocks, table rows and list items (ADR-0040).
//!
//! Most conflicts between two edits of a Markdown file are not disagreements:
//! both sides added a row to one table, or a section at one place. To a line
//! merge that is one spot changed twice. This driver
//!
//! 1. runs the line merge, and returns it as it is if it has no conflict. It
//!    never changes a merge that lines can settle;
//! 2. widens each conflict to whole blocks and merges those: a block, row or
//!    item that one side changed takes that side's version, and additions of
//!    both sides at one place stay if their names tell them apart (`entries`);
//! 3. parses the result, and takes it only if every line is still in the kind
//!    of block its author put it in.
//!
//! A region that fails any of this stays the line merge's conflict. What does
//! merge comes with a [`MergeCertificate`], so the kernel checks that nothing
//! either side wrote is lost. What it cannot check is whether two additions
//! belong together, and that is what the rules about names are for.

mod entries;
mod parse;

use std::collections::HashMap;
use std::ops::Range;

use omoplata_algebra::{
    merge3_regions, verify_certificate, Conflict, Doc, MergeCertificate, Region, Segment, Unit,
    UnitBody, CONFLICT_END, CONFLICT_SEP, CONFLICT_START,
};

use pulldown_cmark::HeadingLevel;

use crate::{DriverError, DriverOutput, LineDriver, MergeDriver, MergeInput};
use entries::{merge_blocks, Merged, Piece, Texts};
use parse::{Kind, Name, Text};

/// Merges Markdown by block, table row and list item where lines conflict. See
/// ADR-0040 for what it keeps and what it leaves as a conflict.
#[derive(Debug, Clone, Copy, Default)]
pub struct MarkdownDriver;

impl MarkdownDriver {
    /// Create a new Markdown driver.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl MergeDriver for MarkdownDriver {
    fn name(&self) -> &'static str {
        "markdown"
    }

    /// Merge `base`, `left` and `right`. The output's `driver` is `"line"` when
    /// the line merge was clean or nothing better was found.
    ///
    /// # Errors
    ///
    /// Never fails: the signature is the [`MergeDriver`] contract.
    fn merge(&self, input: &MergeInput) -> Result<DriverOutput, DriverError> {
        let lines = LineDriver::new().merge(input)?;
        if lines.conflicts.is_empty() {
            return Ok(lines);
        }
        Ok(settle(input).unwrap_or(lines))
    }
}

/// A place between two lines of the base, the left and the right version.
type Cut = [usize; 3];

/// A region of the line merge and where it is in each version.
#[derive(Clone)]
struct Placed {
    region: Region,
    lines: [Range<usize>; 3],
}

/// A part of the merged file.
enum Part {
    /// Lines the line merge settled.
    Lines(Placed),
    /// A conflict that stays, and its lines on the left.
    Conflict(Conflict, Range<usize>),
    /// Blocks merged here.
    Blocks(Vec<Merged>),
}

/// Merge again what the line merge left in conflict. `None` if that settles
/// nothing.
fn settle(input: &MergeInput) -> Option<DriverOutput> {
    let sides = [input.base, input.left, input.right];
    let texts = sides.map(Text::parse);
    let [base, left, right] = sides.map(Doc::from_str);
    let regions = placed(merge3_regions(&base, &left, &right));

    let mut parts = Vec::new();
    let mut at = [0; 3];
    for (from, until) in spans(&texts, &regions) {
        if let Some(blocks) = settle_span(&texts, from, until) {
            parts.extend(between(&regions, at, from));
            parts.push(Part::Blocks(blocks));
            at = until;
        }
    }
    if parts.is_empty() {
        return None;
    }
    parts.extend(between(&regions, at, [0, 1, 2].map(|k| texts[k].len())));
    assemble(&texts, parts)
}

fn placed(regions: Vec<Region>) -> Vec<Placed> {
    let mut at = [0; 3];
    regions
        .into_iter()
        .map(|region| {
            let counts = [&region.base, &region.left, &region.right].map(Vec::len);
            let lines = [0, 1, 2].map(|k| at[k]..at[k] + counts[k]);
            at = [0, 1, 2].map(|k| lines[k].end);
            Placed { region, lines }
        })
        .collect()
}

fn is_conflict(r: &Region) -> bool {
    r.left != r.base && r.right != r.base && r.left != r.right
}

fn is_stable(r: &Region) -> bool {
    r.left == r.base && r.right == r.base
}

/// The conflicts widened to whole blocks, in order and without overlaps.
fn spans(texts: &Texts, regions: &[Placed]) -> Vec<(Cut, Cut)> {
    let starts: Vec<Vec<bool>> = texts
        .iter()
        .map(|text| {
            let mut starts = vec![false; text.len() + 1];
            for block in &text.blocks {
                starts[block.lines.start] = true;
            }
            starts[text.len()] = true;
            starts
        })
        .collect();
    // Every place where a block starts in all three versions.
    let mut cuts: Vec<Cut> = Vec::new();
    for placed in regions {
        let inside = if is_stable(&placed.region) {
            placed.lines[0].len()
        } else {
            1
        };
        for i in 0..inside {
            let cut = [0, 1, 2].map(|k| placed.lines[k].start + i);
            if (0..3).all(|k| starts[k][cut[k]]) {
                cuts.push(cut);
            }
        }
    }
    cuts.push([0, 1, 2].map(|k| texts[k].len()));

    let mut out: Vec<(Cut, Cut)> = Vec::new();
    for Placed { region, lines } in regions {
        if !is_conflict(region) {
            continue;
        }
        let (start, end) = (
            [0, 1, 2].map(|k| lines[k].start),
            [0, 1, 2].map(|k| lines[k].end),
        );
        // Cuts only grow, so they are ordered on every side alike.
        let from = cuts.partition_point(|c| *c <= start).saturating_sub(1);
        let until = cuts.partition_point(|c| *c < end);
        let (from, until) = (cuts[from], cuts[until.min(cuts.len() - 1)]);
        match out.last_mut() {
            Some(last) if last.1 > from => last.1 = last.1.max(until),
            _ => out.push((from, until)),
        }
    }
    out
}

/// The regions from one cut to another. A cut is never inside a changed region.
fn between(regions: &[Placed], from: Cut, until: Cut) -> Vec<Part> {
    let mut out = Vec::new();
    for Placed { region, lines } in regions {
        let clipped = [0, 1, 2].map(|k| {
            let start = lines[k].start.max(from[k]);
            start..lines[k].end.min(until[k]).max(start)
        });
        if clipped.iter().all(Range::is_empty) {
            continue;
        }
        let part = |k: usize, all: &[String]| {
            all[clipped[k].start - lines[k].start..clipped[k].end - lines[k].start].to_vec()
        };
        let (base, left, right) = (
            part(0, &region.base),
            part(1, &region.left),
            part(2, &region.right),
        );
        out.push(if is_conflict(region) {
            Part::Conflict(Conflict { base, left, right }, clipped[1].clone())
        } else {
            let region = Region { base, left, right };
            Part::Lines(Placed {
                region,
                lines: clipped,
            })
        });
    }
    out
}

/// Merge the blocks between two cuts, and have the kernel's check confirm it.
fn settle_span(texts: &Texts, from: Cut, until: Cut) -> Option<Vec<Merged>> {
    let at_end = (0..3).all(|k| until[k] == texts[k].len());
    let blocks = [0, 1, 2].map(|k| {
        let index = |line| texts[k].blocks.partition_point(|b| b.lines.start < line);
        let end = if at_end {
            texts[k].blocks.len()
        } else {
            index(until[k])
        };
        index(from[k])..end
    });
    let merged = merge_blocks(texts, &blocks)?;
    let [base, left, right] = [0, 1, 2].map(|k| texts[k].text(from[k]..until[k]));
    let pieces: Vec<&Piece> = merged.iter().flat_map(|m| &m.pieces).collect();
    let certificate = certificate(texts, &pieces);
    let text: String = merged.iter().map(Merged::text).collect();
    verify_certificate(&base, &left, &right, &text, &certificate).ok()?;
    lines_add_up([&base, &left, &right], &text).then_some(merged)
}

/// Whether each line is in the result as often as both sides' changes make it.
///
/// One side can put a line in another kind of block, for example by opening a
/// `<div>` above it. As blocks, that is a deletion and an addition, and what the
/// other side did to the line is not seen to concern the addition.
fn lines_add_up(versions: [&str; 3], merged: &str) -> bool {
    let mut counts: HashMap<&str, [usize; 4]> = HashMap::new();
    for (k, text) in versions.into_iter().chain([merged]).enumerate() {
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            counts.entry(line).or_default()[k] += 1;
        }
    }
    counts.values().all(|[base, left, right, merged]| {
        // Both sides' changes add up, unless both made the same one.
        let sum = (left + right).saturating_sub(*base);
        let same = *left.max(right);
        (sum.min(same)..=sum.max(same)).contains(merged)
    })
}

/// The claim that these pieces, in this order, are the merge.
fn certificate(texts: &Texts, pieces: &[&Piece]) -> MergeCertificate {
    let mut order = [0, 1, 2].map(|_| vec![0; pieces.len()]);
    for (k, positions) in order.iter_mut().enumerate() {
        let start = |i: usize| lines_on(pieces[i], k).map(|r| r.start);
        let mut present: Vec<usize> = (0..pieces.len()).filter(|i| start(*i).is_some()).collect();
        present.sort_by_key(|i| start(*i));
        for (at, i) in present.into_iter().enumerate() {
            positions[i] = at;
        }
    }
    let units = pieces.iter().enumerate().map(|(i, piece)| {
        let side = |k: usize| {
            let lines = lines_on(piece, k)?;
            Some(Segment::new(order[k][i], texts[k].text(lines)))
        };
        Unit {
            base: side(0),
            left: side(1),
            right: side(2),
            body: UnitBody::Flat {
                merged: piece.merged.clone(),
            },
        }
    });
    MergeCertificate {
        units: units.collect(),
    }
}

/// A piece's lines on one side; `None` also for no lines.
fn lines_on(piece: &Piece, side: usize) -> Option<Range<usize>> {
    piece.sides[side].clone().filter(|r| !r.is_empty())
}

/// A line that is in a block: the block's kind, and whether it starts there.
type Mark = (Kind, bool);

/// Put the parts together. `None` if the result does not read as it was merged.
fn assemble(texts: &Texts, parts: Vec<Part>) -> Option<DriverOutput> {
    let outlines = [0, 1, 2].map(|k| texts[k].outline());
    let mut pieces: Vec<Piece> = Vec::new();
    let mut conflicts = Vec::new();
    let mut merged = String::new();
    // The result with the left side of each conflict, to be parsed.
    let mut plain = String::new();
    let mut marks: Vec<Mark> = Vec::new();
    let mut open_end = false;

    for part in parts {
        let whole_lines = |s: &str| s.is_empty() || s.ends_with('\n');
        if !whole_lines(&merged) || !whole_lines(&plain) {
            // A file without a newline at its end got something after it.
            return None;
        }
        open_end = false;
        match part {
            Part::Conflict(conflict, lines) => {
                plain.push_str(&texts[1].text(lines.clone()));
                marks.extend(outlines[1][lines].iter().flatten());
                let mut all = vec![CONFLICT_START];
                all.extend(conflict.left.iter().map(String::as_str));
                all.push(CONFLICT_SEP);
                all.extend(conflict.right.iter().map(String::as_str));
                all.push(CONFLICT_END);
                merged.push_str(&all.join("\n"));
                merged.push('\n');
                open_end = true;
                conflicts.push(conflict);
            }
            Part::Lines(Placed { region, lines }) => {
                // No lines and an empty last line have the same text, but only
                // one of them is a unit for the kernel.
                let [b, l, r] = [0, 1, 2].map(|k| {
                    let lines = lines[k].clone();
                    (!lines.is_empty()).then(|| texts[k].text(lines))
                });
                let (side, text) = if l == r || r == b {
                    (1, l)
                } else if l == b {
                    (2, r)
                } else {
                    return None;
                };
                for i in 0..lines[side].len() {
                    let mark = |k: usize| outlines[k][lines[k].start + i];
                    // An unchanged line can be in a block that one side changed.
                    let mark = if is_stable(&region) && mark(1) == mark(0) {
                        mark(2)
                    } else {
                        mark(side)
                    };
                    marks.extend(mark);
                }
                merged.push_str(text.as_deref().unwrap_or_default());
                plain.push_str(text.as_deref().unwrap_or_default());
                pieces.push(Piece {
                    sides: lines.map(Some),
                    merged: text,
                });
            }
            Part::Blocks(blocks) => {
                for block in blocks {
                    let text = block.text();
                    if !whole_lines(&merged) && !text.is_empty() {
                        return None;
                    }
                    marks.extend(marks_of(block.kind, &text));
                    merged.push_str(&text);
                    plain.push_str(&text);
                    pieces.extend(block.pieces);
                }
            }
        }
    }
    if open_end {
        // Like the line merge, end a file that ends in a conflict at the marker.
        merged.pop();
    }

    let parsed = Text::parse(&plain);
    let read: Vec<Mark> = parsed.outline().into_iter().flatten().collect();
    if read != marks || repeats_a_name(&parsed, texts) || !labels_hold(&parsed, texts) {
        return None;
    }
    let certificate = conflicts
        .is_empty()
        .then(|| certificate(texts, &pieces.iter().collect::<Vec<_>>()));
    Some(DriverOutput {
        merged,
        conflicts,
        carried: Vec::new(),
        driver: "markdown",
        certificate,
    })
}

/// The marks of a block of this kind, which may have blank lines before it.
fn marks_of(kind: Kind, text: &str) -> Vec<Mark> {
    let lines = text.strip_suffix('\n').unwrap_or(text).split('\n');
    let body = lines.skip_while(|line| line.trim().is_empty());
    body.enumerate().map(|(i, _)| (kind, i == 0)).collect()
}

/// Whether a section, or a paragraph with a name, is in the result more often
/// than in any version: both sides then wrote it, at two places.
fn repeats_a_name(merged: &Text, texts: &Texts) -> bool {
    let counts = texts.each_ref().map(name_counts);
    name_counts(merged).iter().any(|(path, count)| {
        let exact = counts.iter().filter_map(|c| c.get(path)).max();
        // Each side can rename another heading above a name, and then no version
        // has the path. The sections it can have been in stand in for it.
        let most = exact.or_else(|| {
            let alike = counts.iter().flatten().filter(|(p, _)| ends_alike(p, path));
            alike.map(|(_, count)| count).max()
        });
        *count > most.copied().unwrap_or(1)
    })
}

/// Whether each link label still leads where it was meant to, and no footnote is
/// defined more often than in any version. Labels count in the whole file, so of
/// two sections that each define `[ref]`, one would get the other's link.
fn labels_hold(merged: &Text, texts: &Texts) -> bool {
    let [base, left, right] = texts;
    let links_hold = texts.iter().flat_map(|t| t.links.keys()).all(|label| {
        let [b, l, r] = [base, left, right].map(|t| t.links.get(label));
        let meant = if l == r || r == b {
            l
        } else if l == b {
            r
        } else {
            return false;
        };
        merged.links.get(label) == meant
    });
    links_hold
        && merged.footnotes.iter().all(|(label, count)| {
            let counts = texts.iter().filter_map(|t| t.footnotes.get(label));
            counts.max().is_some_and(|most| count <= most)
        })
}

/// Whether two paths are for one name, below equally many headings.
fn ends_alike(a: &Path, b: &Path) -> bool {
    let same_heading = || a.0.last() == b.0.last();
    a.0.len() == b.0.len() && a.1 == b.1 && (a.1.is_some() || same_heading())
}

/// The headings above a paragraph and its name, or a section's own heading last.
type Path = (Vec<String>, Option<Name>);

/// How often each name is used. A name is known with the headings above it, so
/// two sections can each have their own "Notes".
fn name_counts(text: &Text) -> HashMap<Path, usize> {
    let mut above: Vec<(HeadingLevel, String)> = Vec::new();
    let mut out = HashMap::new();
    for block in &text.blocks {
        let Some(name) = &block.name else { continue };
        let paragraph = if let Kind::Heading(level) = block.kind {
            above.retain(|(l, _)| *l < level);
            above.push((level, name.text.clone()));
            None
        } else {
            Some(name.clone())
        };
        let path = above.iter().map(|(_, name)| name.clone()).collect();
        *out.entry((path, paragraph)).or_default() += 1;
    }
    out
}

#[cfg(test)]
mod tests;
