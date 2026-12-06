//! **Aligned merge certificates** — kernel admission for a proposal from a
//! driver that hands back only merged text (ADR-0013, "Mergiraf certificate").
//!
//! [Mergiraf](crate::MergirafDriver) returns a merged file and nothing else.
//! The kernel parses nothing, so it cannot ask Mergiraf *why* its output is
//! right. [`align_certificate`] reconstructs the claim from the outside: it
//! lines the proposal up against the three inputs and cuts them into
//! [`Unit`]s that [`verify_certificate`](omoplata_algebra::verify_certificate)
//! can check. The derivation is **untrusted**, exactly like the driver it
//! serves: a wrong cut can only yield a certificate the kernel refuses (or
//! `None` here), never an admitted wrong merge.
//!
//! # The cut
//!
//! Each input is split into lines that keep their `\n`, so units reassemble
//! every input byte for byte (conservation, I11). The left and right sides are
//! each diffed against the base with the kernel's own deterministic line
//! [`diff`]. Each diff is a list of hunks over base line ranges; hunks from the
//! two sides are then grouped:
//!
//! * a hunk the other side does not touch is a **one-sided unit** (an edit,
//!   insertion or deletion); the kernel keeps the changed side's version;
//! * two **pure insertions at the same base position**, one per side, become
//!   two one-sided units. This is the "two agents appended at the end of the
//!   file" case that the whole-file line kernel calls an overlap. Their order
//!   in the result is read from the proposal; both orders respect every side's
//!   order, and both insertions must appear;
//! * hunks whose base ranges overlap become **one unit spanning the union**,
//!   present on all three sides. Its merged text must be what both sides
//!   agree on, or the line kernel's own witnessed merge of that unit
//!   ([`admit`](omoplata_algebra::admit)); otherwise there is no certificate;
//! * lines neither side changed are **stable units**, identical everywhere.
//!
//! An insertion that only *touches* the other side's changed range (it sits
//! right before or right after it) stays a separate unit. Order is still
//! fixed by the side that made the insertion, so the result cannot move it.
//!
//! The proposal must then be exactly the units' merged texts in order. Where
//! Mergiraf did something the line view cannot explain (reformatted untouched
//! code, merged two edits inside one line range, reordered declarations) the
//! cut does not reproduce it and [`align_certificate`] returns `None`; the
//! [gate](crate::gate) then falls back to the kernel's own line merge or to
//! conflict values, as before.

use omoplata_algebra::{
    admit, diff, Admission, Doc, Hunk, MergeCertificate, Segment, Unit, UnitBody,
};

/// Split `text` into lines that keep their `'\n'`. Concatenating the result
/// gives `text` back exactly; `""` has no lines.
fn lines(text: &str) -> Vec<String> {
    text.split_inclusive('\n').map(str::to_owned).collect()
}

/// A changed range of the base on one side: base lines `start..end` become
/// `insert`. A pure insertion has `start == end`.
#[derive(Debug, Clone)]
struct Change {
    start: usize,
    end: usize,
    insert: String,
}

impl Change {
    fn from_hunk(h: &Hunk) -> Self {
        Self {
            start: h.base_start,
            end: h.base_start + h.remove.len(),
            insert: h.insert.concat(),
        }
    }

    const fn is_insertion(&self) -> bool {
        self.start == self.end
    }
}

/// The base-relative changes `side` makes, sorted and pairwise separated by at
/// least one unchanged base line (a property of [`diff`]).
fn changes(base: &[String], side: &[String]) -> Vec<Change> {
    let patch = diff(
        &Doc::from_lines(base.to_vec()),
        &Doc::from_lines(side.to_vec()),
    );
    patch.hunks().iter().map(Change::from_hunk).collect()
}

/// Whether two changes from opposite sides must be merged as one unit.
///
/// They interact when their base ranges share a line, or when one is an
/// insertion strictly inside the other's range. Two insertions at the same
/// position are handled separately (see [`Group::Twins`]); touching ranges do
/// not interact.
const fn interacts(a_start: usize, a_end: usize, b_start: usize, b_end: usize) -> bool {
    let overlap = a_start < b_end && b_start < a_end;
    let a_inside = a_start == a_end && b_start < a_start && a_start < b_end;
    let b_inside = b_start == b_end && a_start < b_start && b_start < a_end;
    overlap || a_inside || b_inside
}

/// A group of changes that the certificate handles together.
#[derive(Debug)]
enum Group {
    /// A change on one side only.
    One { left: bool, change: Change },
    /// One pure insertion per side at the same base position.
    Twins {
        at: usize,
        left: String,
        right: String,
    },
    /// Interacting changes over base lines `start..end`.
    Joint {
        start: usize,
        end: usize,
        left: Vec<Change>,
        right: Vec<Change>,
    },
}

impl Group {
    const fn start(&self) -> usize {
        match self {
            Self::One { change, .. } => change.start,
            Self::Twins { at, .. } => *at,
            Self::Joint { start, .. } => *start,
        }
    }

    const fn end(&self) -> usize {
        match self {
            Self::One { change, .. } => change.end,
            Self::Twins { at, .. } => *at,
            Self::Joint { end, .. } => *end,
        }
    }
}

/// Group both sides' changes, in base order. `None` when the changes do not
/// fit the shapes above (not produced by [`diff`] output).
fn group(left: Vec<Change>, right: Vec<Change>) -> Option<Vec<Group>> {
    // Every change, tagged with its side, ordered by base position. At one
    // position an insertion sorts before a change that removes lines there.
    let mut all: Vec<(bool, Change)> = left
        .into_iter()
        .map(|c| (true, c))
        .chain(right.into_iter().map(|c| (false, c)))
        .collect();
    all.sort_by_key(|(is_left, c)| (c.start, c.end, !*is_left));

    let mut groups: Vec<Group> = Vec::new();
    for (is_left, change) in all {
        let Some(last) = groups.last_mut() else {
            groups.push(Group::One {
                left: is_left,
                change,
            });
            continue;
        };
        match last {
            Group::One {
                left: last_left,
                change: prev,
            } if *last_left != is_left => {
                if prev.is_insertion() && change.is_insertion() && prev.start == change.start {
                    let (l, r) = if *last_left {
                        (prev.insert.clone(), change.insert)
                    } else {
                        (change.insert, prev.insert.clone())
                    };
                    *last = Group::Twins {
                        at: change.start,
                        left: l,
                        right: r,
                    };
                } else if interacts(prev.start, prev.end, change.start, change.end) {
                    let start = prev.start.min(change.start);
                    let end = prev.end.max(change.end);
                    let prev = prev.clone();
                    let (left, right) = if *last_left {
                        (vec![prev], vec![change])
                    } else {
                        (vec![change], vec![prev])
                    };
                    *last = Group::Joint {
                        start,
                        end,
                        left,
                        right,
                    };
                } else {
                    groups.push(Group::One {
                        left: is_left,
                        change,
                    });
                }
            }
            Group::Joint {
                start,
                end,
                left,
                right,
            } if interacts(*start, *end, change.start, change.end) => {
                *start = (*start).min(change.start);
                *end = (*end).max(change.end);
                if is_left {
                    left.push(change);
                } else {
                    right.push(change);
                }
            }
            Group::Twins { at, .. } if interacts(*at, *at, change.start, change.end) => {
                // Not produced by `diff` output: each side's changes are
                // separated by an unchanged base line. Refuse rather than guess.
                return None;
            }
            _ => groups.push(Group::One {
                left: is_left,
                change,
            }),
        }
    }
    Some(groups)
}

/// One side's text over base lines `start..end`, with `changes` (all inside
/// that range) applied.
fn side_text(base: &[String], start: usize, end: usize, changes: &[Change]) -> String {
    let mut out = String::new();
    let mut pos = start;
    for c in changes {
        out.push_str(&base[pos..c.start].concat());
        out.push_str(&c.insert);
        pos = c.end;
    }
    out.push_str(&base[pos..end].concat());
    out
}

/// Builds a certificate unit by unit, assigning each side's positions and
/// checking each merged text against the proposal as it goes.
struct Builder<'a> {
    proposed: &'a str,
    cursor: usize,
    pos: [usize; 3],
    units: Vec<Unit>,
}

impl<'a> Builder<'a> {
    const fn new(proposed: &'a str) -> Self {
        Self {
            proposed,
            cursor: 0,
            pos: [0; 3],
            units: Vec::new(),
        }
    }

    /// Whether the proposal continues with `text` at the cursor.
    fn continues_with(&self, text: &str) -> bool {
        self.proposed[self.cursor..].starts_with(text)
    }

    fn segment(&mut self, k: usize, text: Option<String>) -> Option<Segment> {
        let text = text.filter(|t| !t.is_empty())?;
        let seg = Segment::new(self.pos[k], text);
        self.pos[k] += 1;
        Some(seg)
    }

    /// Append a unit with these side texts (`None` or empty = absent) and
    /// merged text (`None` = dropped). `None` when the proposal does not continue with `merged`.
    fn push(
        &mut self,
        base: Option<String>,
        left: Option<String>,
        right: Option<String>,
        merged: Option<String>,
    ) -> Option<()> {
        // An empty merged text stays `Some("")`: the line kernel can merge a
        // unit present everywhere down to nothing, and the kernel compares
        // the option as given.
        if let Some(m) = &merged {
            if !self.continues_with(m) {
                return None;
            }
            self.cursor += m.len();
        }
        let base = self.segment(0, base);
        let left = self.segment(1, left);
        let right = self.segment(2, right);
        if base.is_none() && left.is_none() && right.is_none() {
            return Some(());
        }
        self.units.push(Unit {
            base,
            left,
            right,
            body: UnitBody::Flat { merged },
        });
        Some(())
    }

    /// Stable base lines `start..end`, unchanged on both sides.
    fn stable(&mut self, base: &[String], start: usize, end: usize) -> Option<()> {
        if start == end {
            return Some(());
        }
        let text = base[start..end].concat();
        self.push(
            Some(text.clone()),
            Some(text.clone()),
            Some(text.clone()),
            Some(text),
        )
    }
}

/// `Some(text)` unless `text` is empty: an empty unit text means the unit is
/// absent on that side.
fn present(text: String) -> Option<String> {
    (!text.is_empty()).then_some(text)
}

/// The merged text the kernel's per-unit rule would accept for a unit changed
/// on both sides: what both agree on, the changed side when the other is
/// unchanged, or the line kernel's witnessed merge. `Err(())` when there is
/// none.
fn joint_merge(b: Option<&str>, l: Option<&str>, r: Option<&str>) -> Result<Option<String>, ()> {
    if l == r || r == b {
        return Ok(l.map(str::to_owned));
    }
    if l == b {
        return Ok(r.map(str::to_owned));
    }
    let (Some(b), Some(l), Some(r)) = (b, l, r) else {
        return Err(());
    };
    match admit(&Doc::from_str(b), &Doc::from_str(l), &Doc::from_str(r)) {
        Admission::Merged { result, .. } => Ok(Some(result.to_string())),
        Admission::Conflict(_) => Err(()),
    }
}

/// Derive a [`MergeCertificate`] that explains `proposed` as a merge of
/// `base`, `left` and `right`, or `None` when the line-aligned cut described in
/// the [module docs](self) does not reproduce it.
///
/// The certificate is a proposer's claim, not a verdict: the
/// [gate](crate::gate) still runs
/// [`verify_certificate`](omoplata_algebra::verify_certificate) on it. Every
/// certificate this returns reassembles all three inputs and `proposed`
/// exactly; this is guarded by the `align_certificate_*` property tests.
#[must_use]
pub fn align_certificate(
    base: &str,
    left: &str,
    right: &str,
    proposed: &str,
) -> Option<MergeCertificate> {
    let base_lines = lines(base);
    let groups = group(
        changes(&base_lines, &lines(left)),
        changes(&base_lines, &lines(right)),
    )?;
    let b = &base_lines;

    let mut out = Builder::new(proposed);
    let mut at = 0usize;
    for g in &groups {
        out.stable(b, at, g.start())?;
        match g {
            Group::One {
                left: is_left,
                change,
            } => {
                let base_text = present(b[change.start..change.end].concat());
                let changed = present(change.insert.clone());
                let (lt, rt) = if *is_left {
                    (changed.clone(), base_text.clone())
                } else {
                    (base_text.clone(), changed.clone())
                };
                out.push(base_text, lt, rt, changed)?;
            }
            Group::Twins {
                left: ins_l,
                right: ins_r,
                ..
            } => {
                let (x, y) = (ins_l, ins_r);
                if x == y {
                    out.push(None, Some(x.clone()), Some(y.clone()), Some(x.clone()))?;
                } else if out.continues_with(&format!("{x}{y}")) {
                    out.push(None, Some(x.clone()), None, Some(x.clone()))?;
                    out.push(None, None, Some(y.clone()), Some(y.clone()))?;
                } else {
                    out.push(None, None, Some(y.clone()), Some(y.clone()))?;
                    out.push(None, Some(x.clone()), None, Some(x.clone()))?;
                }
            }
            Group::Joint {
                start,
                end,
                left: lc,
                right: rc,
            } => {
                let bt = present(b[*start..*end].concat());
                let lt = present(side_text(b, *start, *end, lc));
                let rt = present(side_text(b, *start, *end, rc));
                let merged = joint_merge(bt.as_deref(), lt.as_deref(), rt.as_deref()).ok()?;
                out.push(bt, lt, rt, merged)?;
            }
        }
        at = g.end();
    }
    out.stable(b, at, b.len())?;

    (out.cursor == proposed.len()).then_some(MergeCertificate { units: out.units })
}
