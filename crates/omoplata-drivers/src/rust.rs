//! The Rust **Tier-2 structural** driver — the point of milestone M5.
//!
//! Design doc §4, Tier 2:
//!
//! > *Tier 2 — Structural.* Surviving conflicts go to the per-language
//! > structural driver: parse base and both sides to concrete syntax trees,
//! > match nodes … propose a merged tree. … Kills the false-conflict class:
//! > reformatting, moves, renames, reorderings.
//!
//! and §8 scope: "Tier-2 structural merge for **Rust only** (one grammar,
//! dogfooded on the Autumn stack)".
//!
//! [`RustStructuralDriver`] merges at **definition granularity** rather than at
//! the line, so two branches that each append a new top-level item at the same
//! textual location merge cleanly where a pure line merge conflicts. It reuses
//! the tree-sitter extraction and tiered matcher from `omoplata-identity`
//! (definition identity, principle **P6**) to pair items across versions, and
//! reuses [`omoplata_algebra::merge3`] to line-merge the interior of a single
//! definition edited on both sides.
//!
//! # Container recursion (definition granularity inside `impl`/`mod`/`trait`)
//!
//! When a *container* item (an `impl`, `mod`, or `trait` block) is edited on
//! both sides but its header and footer are byte-identical on all three, the
//! driver recurses: the container's **members** are segmented, matched, and
//! merged with the same definition-granularity algorithm as top-level items.
//! Two sides adding *different* methods to the same `impl` merge cleanly; two
//! sides independently adding a method with the **same name** dedupe when the
//! text is identical and otherwise degrade to an honest, member-scoped
//! conflict — never a silently compiled-in duplicate. A container whose header
//! or footer changed on either side falls back to the interior line merge
//! (previous behavior).
//!
//! # Conflicts as values (§5.4, P3)
//!
//! An input side may itself carry **unresolved conflict values** — regions
//! rendered with `<<<<<<<` / `=======` / `>>>>>>>` markers by an earlier merge.
//! Instead of failing the parse gate and degrading the whole file to a line
//! merge, the driver treats each marker block as an opaque **conflict value**
//! pinned to the definition that contains it:
//!
//! * the input is *sanitized* for parsing (each marker block is replaced by its
//!   left variant), so definition identity still works around the conflict;
//! * a definition carrying a conflict value **rides through** the merge
//!   byte-identically when the other side did not touch that definition — the
//!   carried conflicts are reported in [`DriverOutput::carried`], and the rest
//!   of the file merges structurally as normal ("rebase maps over conflicts;
//!   resolution is a commit that collapses the term");
//! * a side whose text *differs* from a conflict-carrying base is a
//!   **resolution** — it wins, collapsing the term;
//! * when the *other* side also edited a conflict-carrying definition, the
//!   driver nests honestly: a fresh definition-level conflict whose sides are
//!   the full texts (markers included) — never a silent pick.
//!
//! A marker block that is malformed, sits between definitions, or spans a
//! definition boundary bails to the [`LineDriver`](crate::LineDriver) —
//! degraded, but honest about it.
//!
//! # Driver-layer trust
//!
//! This driver is **untrusted by design** (design doc §7 crate table, and §4
//! principle **P1**): it is a *proposer*. Alongside a clean merge it emits a
//! [`MergeCertificate`] — one unit per item, each item together with the
//! trivia in front of it, plus the trailing text — and the kernel admits the
//! merge only if the certificate verifies (trivia conservation, invariant
//! **I11**; per-unit admissibility, **I8**). See [`crate::gate`]. The driver's
//! own discipline is still to degrade to an honest
//! [`Conflict`](omoplata_algebra::Conflict) value rather than guess, and never
//! to drop or silently pick a side of a genuine conflict.
//!
//! # Units: trivia belongs to the item it precedes
//!
//! A doc comment, an attribute such as `#[derive(..)]`, and the blank lines
//! before an item are separate syntax nodes, so the segmenter puts them in the
//! gap before the item. The driver merges each item *together with* that gap,
//! so a one-sided edit to a doc comment or attribute is kept when the other side
//! edits elsewhere, and a doc-comment edit on both sides conflicts honestly. The
//! text after the last item is merged three-way too.
//!
//! # Reassembly order
//!
//! The merged output is assembled deterministically: surviving base units in
//! base order, with each unit a side added placed right after the nearest
//! preceding unit on that side that survives from the base (or at the start),
//! left additions before right additions at the same spot, followed by the
//! merged trailing text. Additions therefore land where their author put them,
//! next to the trivia written for that spot. The same order applies to container
//! members during recursion.
//!
//! # `use` declarations
//!
//! `use` declarations are no items, so they are in the text before an item, and
//! a line merge conflicts on two that are next to each other. Such a conflict is
//! merged again one declaration at a time (`uses`, ADR-0041). Two edits of one
//! list of names stay a conflict.
//!
//! # Parse fallback
//!
//! tree-sitter is error-tolerant: it recovers from malformed input and still
//! returns a best-effort tree with `ERROR` / `MISSING` nodes. Structurally
//! merging a partially-parsed tree would be unsound, so if any of the three
//! inputs does not parse cleanly (via
//! [`omoplata_identity::parses_cleanly`], after conflict-value sanitization) —
//! or a hard grammar/parse error occurs — the driver **falls back to
//! [`LineDriver`](crate::LineDriver)** and returns its output (whose `driver`
//! field is therefore `"line"`, honestly reflecting what ran) rather than
//! erroring or guessing on a broken tree.

use omoplata_algebra::{
    certificate::merged_text, merge3, Conflict, Doc, MergeCertificate, Segment, Unit, UnitBody,
    CONFLICT_END, CONFLICT_SEP, CONFLICT_START,
};
use omoplata_identity::{
    extract_definitions, match_definitions, parses_cleanly, Definition, DefinitionKind, MatchStatus,
};

use crate::{DriverError, DriverOutput, LineDriver, MergeDriver, MergeInput};

mod uses;

/// Maximum container-recursion depth (`mod` in `mod` in `impl` …). Rust
/// nesting in practice is shallow; the guard only bounds pathological input.
const MAX_CONTAINER_DEPTH: usize = 3;

/// The Rust Tier-2 structural merge driver.
///
/// Selected by [`select_driver`](crate::select_driver) for `.rs` paths. See the
/// [module docs](crate::rust) for the algorithm, reassembly order, and parse
/// fallback.
#[derive(Debug, Clone, Copy, Default)]
pub struct RustStructuralDriver;

impl RustStructuralDriver {
    /// Create a new structural driver.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl MergeDriver for RustStructuralDriver {
    fn name(&self) -> &'static str {
        "rust-structural"
    }

    /// Structurally merge `base`, `left`, and `right` at definition granularity.
    ///
    /// # Errors
    ///
    /// Does not error on invalid Rust — it falls back to the
    /// [`LineDriver`](crate::LineDriver) (see the [module docs](crate::rust)).
    /// The [`Result`] is retained to satisfy the [`MergeDriver`] contract.
    fn merge(&self, input: &MergeInput) -> Result<DriverOutput, DriverError> {
        // Sanitize conflict values (marker blocks) out of each side first so
        // that a file *carrying* a conflict still parses; a malformed marker
        // structure bails to the line driver.
        let (Some(base_p), Some(left_p), Some(right_p)) = (
            Prepared::of(input.base),
            Prepared::of(input.left),
            Prepared::of(input.right),
        ) else {
            return LineDriver::new().merge(input);
        };

        // tree-sitter is error-tolerant, so a malformed side still parses to a
        // best-effort tree. Merging partially-parsed trees would be unsound, so
        // if any side does not parse cleanly (after sanitization) we fall back
        // to the line driver (documented behavior). A hard grammar/parse error
        // also falls back.
        let clean = [&base_p, &left_p, &right_p]
            .iter()
            .all(|p| parses_cleanly(&p.sanitized).unwrap_or(false));
        if !clean {
            return LineDriver::new().merge(input);
        }

        // Segment all three sides into top-level items + inter-item gaps, then
        // pin each side's conflict values to the item that contains them. A
        // conflict value outside any item (or spanning items) bails.
        let (base, left, right) = match (base_p.segment(), left_p.segment(), right_p.segment()) {
            (Some(b), Some(l), Some(r)) => (b, l, r),
            _ => return LineDriver::new().merge(input),
        };

        Ok(structural_merge(&base, &left, &right, MAX_CONTAINER_DEPTH).0)
    }
}

// ---------------------------------------------------------------------------
// Conflict values: marker scanning and sanitization
// ---------------------------------------------------------------------------

/// One `<<<<<<<` / `=======` / `>>>>>>>` marker block found in an input side:
/// its exact original text and its two variants as line vectors.
pub(crate) struct MarkerBlock {
    /// The block's exact original text (markers included, no trailing `\n`).
    pub(crate) original: String,
    /// Lines of the left variant.
    pub(crate) left: Vec<String>,
    /// Lines of the right variant.
    pub(crate) right: Vec<String>,
}

/// The label-free marker prefixes. Rendering uses the algebra's labeled
/// constants ([`CONFLICT_START`] = `<<<<<<< left`, …), but *recognition*
/// accepts any label so values rendered by other tools (e.g. `<<<<<<< HEAD`)
/// still ride through.
const START_PREFIX: &str = "<<<<<<<";
const END_PREFIX: &str = ">>>>>>>";

/// Scan `text` for conflict marker blocks.
///
/// Returns `Some(blocks)` — possibly empty — when the marker structure is
/// well-formed (every start has a separator and an end, no nesting), else
/// `None`. Markers are recognized line-wise: a line *starting with*
/// `<<<<<<<` / `>>>>>>>` (any label), and a line exactly `=======` (the
/// separator carries no label).
pub(crate) fn scan_marker_blocks(text: &str) -> Option<Vec<(usize, usize, MarkerBlock)>> {
    let mut blocks = Vec::new();
    let mut pos = 0usize;
    let mut cur: Option<(usize, Vec<String>, Option<Vec<String>>)> = None;

    for line in text.split_inclusive('\n') {
        let start = pos;
        pos += line.len();
        let stripped = line.strip_suffix('\n').unwrap_or(line);
        // Member-level conflicts rendered inside a container carry the
        // member's leading indentation on the start marker line, so markers
        // are recognized with leading whitespace; the block's range starts at
        // the line start so splicing reproduces the text byte-identically.
        let trimmed = stripped.trim_start();
        if trimmed.starts_with(START_PREFIX) {
            if cur.is_some() {
                return None; // nested start
            }
            cur = Some((start, Vec::new(), None));
        } else if trimmed == CONFLICT_SEP {
            match cur.as_mut() {
                Some((_, _, sep @ None)) => *sep = Some(Vec::new()),
                _ => return None, // separator outside a block, or doubled
            }
        } else if trimmed.starts_with(END_PREFIX) {
            let Some((bstart, left, Some(right))) = cur.take() else {
                return None; // end without start/separator
            };
            // The block ends at the end of this marker line, *excluding* the
            // trailing newline (kept as surrounding text).
            let bend = start + stripped.len();
            let original = text.get(bstart..bend)?.to_owned();
            blocks.push((
                bstart,
                bend,
                MarkerBlock {
                    original,
                    left,
                    right,
                },
            ));
        } else if let Some((_, left, right)) = cur.as_mut() {
            match right {
                Some(r) => r.push(stripped.to_owned()),
                None => left.push(stripped.to_owned()),
            }
        }
    }
    if cur.is_some() {
        return None; // unterminated block
    }
    Some(blocks)
}

/// An input side prepared for structural merging: its sanitized text (each
/// marker block replaced by its left variant, so the side parses) plus the
/// conflict values found, located by their byte range **in the sanitized
/// text**.
struct Prepared {
    sanitized: String,
    /// `(sanitized_range, block)` per conflict value, in text order.
    values: Vec<(std::ops::Range<usize>, MarkerBlock)>,
}

impl Prepared {
    /// Scan and sanitize `text`. `None` iff the marker structure is malformed.
    fn of(text: &str) -> Option<Self> {
        let blocks = scan_marker_blocks(text)?;
        if blocks.is_empty() {
            return Some(Self {
                sanitized: text.to_owned(),
                values: Vec::new(),
            });
        }
        let mut sanitized = String::with_capacity(text.len());
        let mut values = Vec::new();
        let mut cursor = 0usize;
        for (bstart, bend, block) in blocks {
            sanitized.push_str(text.get(cursor..bstart)?);
            let replacement = block.left.join("\n");
            let rstart = sanitized.len();
            sanitized.push_str(&replacement);
            values.push((rstart..sanitized.len(), block));
            cursor = bend;
        }
        sanitized.push_str(text.get(cursor..)?);
        Some(Self { sanitized, values })
    }

    /// Segment the sanitized text and pin each conflict value to the item that
    /// contains it. `None` when segmentation fails or a value falls outside
    /// every item (gap) or spans an item boundary.
    fn segment(&self) -> Option<Segmentation> {
        let mut seg = Segmentation::of(&self.sanitized).ok()?;
        // Collect (item index, relative range, block) pins first.
        let mut pins: Vec<(usize, std::ops::Range<usize>, &MarkerBlock)> = Vec::new();
        for (range, block) in &self.values {
            let idx = seg.items.iter().position(|it| {
                it.byte_range.start <= range.start && range.end <= it.byte_range.end
            })?;
            let item_start = seg.items[idx].byte_range.start;
            pins.push((idx, range.start - item_start..range.end - item_start, block));
        }
        // Splice originals back per item, last-to-first so offsets stay valid,
        // and record the carried conflict values.
        for (idx, rel, block) in pins.into_iter().rev() {
            let item = seg.items.get_mut(idx)?;
            item.original_text.replace_range(rel, &block.original);
            item.carried.insert(
                0,
                Conflict {
                    base: Vec::new(),
                    left: block.left.clone(),
                    right: block.right.clone(),
                },
            );
        }
        Some(seg)
    }
}

// ---------------------------------------------------------------------------
// Segmentation
// ---------------------------------------------------------------------------

/// One Rust item at the current granularity level: its extracted definition
/// metadata plus its exact source text (byte-faithful slice of the original).
struct Item {
    def: Definition,
    /// The item's sanitized text (conflict values replaced by left variants).
    text: String,
    /// The item's true text, conflict markers included. Equal to `text` for a
    /// conflict-free item.
    original_text: String,
    /// Conflict values pinned to this item (empty for a conflict-free item).
    carried: Vec<Conflict>,
    /// The item's byte range in the (sanitized) source it was cut from.
    byte_range: std::ops::Range<usize>,
}

impl Item {
    fn conflict_free(def: Definition, text: String, byte_range: std::ops::Range<usize>) -> Self {
        Self {
            original_text: text.clone(),
            text,
            def,
            carried: Vec::new(),
            byte_range,
        }
    }
}

/// A source file segmented into [`Item`]s and the text between them.
///
/// `gaps` has exactly `items.len() + 1` entries: `gaps[i]` is the text that
/// precedes `items[i]` (whitespace, free comments), and `gaps[items.len()]` is
/// the trailing text. Concatenating `gaps[0] item[0] gaps[1] item[1] … gaps[n]`
/// reproduces the original source byte-for-byte, so reassembly is faithful.
struct Segmentation {
    items: Vec<Item>,
    gaps: Vec<String>,
}

impl Segmentation {
    /// Segment `source` into top-level items and gaps.
    ///
    /// Reuses [`extract_definitions`] and keeps only top-level items — a
    /// definition is top-level when it does not start inside the byte range of
    /// an already-taken item (nested definitions start within their parent).
    fn of(source: &str) -> Result<Self, DriverError> {
        let defs = extract_definitions(source)?;

        let mut items: Vec<Item> = Vec::new();
        let mut gaps: Vec<String> = Vec::new();
        let mut covered_end = 0usize;
        let mut cursor = 0usize;

        for def in defs {
            // Skip nested definitions: they begin before the end of the
            // top-level item currently being collected.
            if def.byte_range.start < covered_end {
                continue;
            }
            let (start, end) = (def.byte_range.start, def.byte_range.end);
            // The gap preceding this item is everything since the last cursor.
            let gap = source.get(cursor..start).unwrap_or("").to_owned();
            let text = source.get(start..end).unwrap_or("").to_owned();
            gaps.push(gap);
            items.push(Item::conflict_free(def, text, start..end));
            covered_end = end;
            cursor = end;
        }

        // Trailing gap (after the last item, or the whole file if item-free).
        gaps.push(source.get(cursor..).unwrap_or("").to_owned());
        Ok(Self { items, gaps })
    }

    /// The definition metadata of every item, for the identity matcher.
    fn defs(&self) -> Vec<Definition> {
        self.items.iter().map(|it| it.def.clone()).collect()
    }

    /// The item at index `i`, if present.
    fn item_at(&self, i: usize) -> Option<&Item> {
        self.items.get(i)
    }
}

// ---------------------------------------------------------------------------
// Pairing
// ---------------------------------------------------------------------------

/// How each side related a base item to one of its own items.
struct Pairing {
    /// `base_to_side[i]` = the side index paired with base item `i`, or `None`
    /// if the base item was deleted on that side.
    base_to_side: Vec<Option<usize>>,
    /// Side item indices that are additions (no base counterpart).
    added: Vec<usize>,
}

/// Pair `base` items against one side using the identity matcher (§5.5), which
/// carries identity across renames and moves, not just exact `(kind, path)`.
fn pair(base: &Segmentation, side: &Segmentation) -> Pairing {
    let base_defs = base.defs();
    let side_defs = side.defs();
    let mut base_to_side = vec![None; base.items.len()];
    let mut added = Vec::new();

    for m in match_definitions(&base_defs, &side_defs) {
        match m.status {
            MatchStatus::Unchanged | MatchStatus::Modified | MatchStatus::Renamed => {
                if let (Some(o), Some(n)) = (m.old, m.new) {
                    if let Some(slot) = base_to_side.get_mut(o) {
                        *slot = Some(n);
                    }
                }
            }
            MatchStatus::Added => {
                if let Some(n) = m.new {
                    added.push(n);
                }
            }
            MatchStatus::Deleted => { /* leaves base_to_side[o] = None */ }
        }
    }
    Pairing {
        base_to_side,
        added,
    }
}

// ---------------------------------------------------------------------------
// Units: an item together with its leading trivia
// ---------------------------------------------------------------------------

/// One merge unit of a segmentation: item `pos` together with the text that
/// precedes it (blank lines, comments, doc comments, attributes).
///
/// Trivia belongs to the item it precedes. Merging the two together is what
/// keeps a one-sided edit to a doc comment or a `#[derive]` from being dropped
/// when the other side edits elsewhere (I11, trivia conservation).
#[derive(Clone, Copy)]
struct UnitRef<'a> {
    pos: usize,
    lead: &'a str,
    item: &'a Item,
}

impl UnitRef<'_> {
    /// The unit's true text, conflict markers included.
    fn full(&self) -> String {
        format!("{}{}", self.lead, self.item.original_text)
    }

    /// The unit as a certificate segment.
    fn segment(&self) -> Segment {
        Segment::new(self.pos, self.full())
    }
}

impl Segmentation {
    /// Unit `i`: item `i` and the gap before it.
    fn unit(&self, i: usize) -> Option<UnitRef<'_>> {
        Some(UnitRef {
            pos: i,
            lead: self.gaps.get(i)?,
            item: self.items.get(i)?,
        })
    }

    /// The text after the last item.
    fn trailing(&self) -> &str {
        self.gaps.last().map_or("", String::as_str)
    }
}

// ---------------------------------------------------------------------------
// Per-unit resolution
// ---------------------------------------------------------------------------

/// The outcome of resolving a single base unit across both sides. Every text
/// here is a full unit text (leading trivia included).
enum Resolution {
    /// Keep this text as the unit's merged text.
    Keep(String),
    /// The unit is deleted on both sides (or deleted one side, untouched other).
    Drop,
    /// A definition-level conflict: rendered text plus the structured values.
    Conflict {
        rendered: String,
        conflicts: Vec<Conflict>,
    },
    /// A conflict value riding through unchanged (§5.4): the carrier side's
    /// text, markers included, plus the values it carries.
    Carry {
        rendered: String,
        carried: Vec<Conflict>,
    },
}

impl Resolution {
    /// The certificate body for a flat (non-container) resolution.
    fn flat_body(&self) -> UnitBody {
        let merged = match self {
            Self::Keep(t) => Some(t.clone()),
            Self::Drop => None,
            Self::Conflict { rendered, .. } | Self::Carry { rendered, .. } => {
                Some(rendered.clone())
            }
        };
        UnitBody::Flat { merged }
    }
}

/// Split a text into owned lines (the shape of [`Conflict`]'s fields).
fn lines(text: &str) -> Vec<String> {
    text.split('\n').map(str::to_owned).collect()
}

/// Render a definition-level conflict with the same markers the line driver
/// uses. A side without the definition (`None`) has no lines, not a blank one.
fn render_conflict(left: Option<&str>, right: Option<&str>) -> String {
    let side = |text: Option<&str>| text.map_or_else(String::new, |t| format!("{t}\n"));
    format!(
        "{CONFLICT_START}\n{}{CONFLICT_SEP}\n{}{CONFLICT_END}",
        side(left),
        side(right)
    )
}

/// The leading trivia every present unit shares, kept outside the conflict
/// markers: the whole lead when all present leads agree (so a carried value
/// stays pinned inside its item, as before), else their longest common prefix
/// that ends a line (so markers still start at a line start).
fn shared_lead(leads: &[&str]) -> String {
    let Some(first) = leads.first() else {
        return String::new();
    };
    if leads.iter().all(|l| l == first) {
        return (*first).to_owned();
    }
    let common = leads
        .iter()
        .map(|l| {
            first
                .bytes()
                .zip(l.bytes())
                .take_while(|(a, b)| a == b)
                .count()
        })
        .min()
        .unwrap_or(0);
    first
        .get(..common)
        .and_then(|p| p.rfind('\n'))
        .and_then(|nl| first.get(..=nl))
        .unwrap_or("")
        .to_owned()
}

/// A conflict between the unit's versions (`None` = absent on that side).
/// The shared lead stays outside the markers; everything else of each side
/// goes inside, so no side's trivia is lost in the rendering either.
fn unit_conflict(
    base: Option<UnitRef<'_>>,
    left: Option<UnitRef<'_>>,
    right: Option<UnitRef<'_>>,
) -> Resolution {
    let leads: Vec<&str> = [base, left, right]
        .iter()
        .flatten()
        .map(|u| u.lead)
        .collect();
    let shared = shared_lead(&leads);
    let rest = |u: Option<UnitRef<'_>>| -> String {
        u.map(|u| u.full().get(shared.len()..).unwrap_or_default().to_owned())
            .unwrap_or_default()
    };
    let (b, l, r) = (rest(base), rest(left), rest(right));
    let markers = render_conflict(left.map(|_| l.as_str()), right.map(|_| r.as_str()));
    Resolution::Conflict {
        rendered: format!("{shared}{markers}"),
        conflicts: vec![Conflict {
            base: if base.is_some() {
                lines(&b)
            } else {
                Vec::new()
            },
            left: if left.is_some() {
                lines(&l)
            } else {
                Vec::new()
            },
            right: if right.is_some() {
                lines(&r)
            } else {
                Vec::new()
            },
        }],
    }
}

/// Resolve one base unit given its counterpart on each side (`None` = deleted
/// there), returning the resolution and its certificate body. Comparison is on
/// **original** (marker-inclusive) full text, so a side that collapses a
/// carried conflict, or edits only the item's doc comment, registers as a
/// change.
fn resolve_base_item(
    base: UnitRef<'_>,
    left: Option<UnitRef<'_>>,
    right: Option<UnitRef<'_>>,
    depth: usize,
) -> (Resolution, UnitBody) {
    let res = match (left, right) {
        (Some(l), Some(r)) => {
            let (bf, lf, rf) = (base.full(), l.full(), r.full());
            match (lf != bf, rf != bf) {
                (false, false) => keep_or_carry(base),
                (true, false) => keep_or_carry(l),
                (false, true) => keep_or_carry(r),
                (true, true) if lf == rf => keep_or_carry(l),
                (true, true) => {
                    if !l.item.carried.is_empty() || !r.item.carried.is_empty() {
                        // Both sides touched a definition and at least one of
                        // them still carries an unresolved conflict: nest
                        // honestly — full texts, markers included.
                        unit_conflict(Some(base), Some(l), Some(r))
                    } else if let Some(out) = try_container_merge(base, l, r, depth) {
                        // A container (impl/mod/trait) with an unchanged frame:
                        // merge its members at definition granularity.
                        return out;
                    } else {
                        let res = line_merge_unit(base, l, r);
                        if let Resolution::Conflict { .. } = res {
                            let leads = [base, l, r].map(|u| u.lead);
                            let items = [base, l, r].map(|u| u.item.text.as_str());
                            if let Some(inner) = uses::merge(leads, items) {
                                return (Resolution::Keep(merged_text(&inner)), unframed(inner));
                            }
                        }
                        res
                    }
                }
            }
        }
        // Deleted on one side: drop when the other side left it untouched,
        // else delete/modify ⇒ conflict.
        (Some(l), None) if l.full() == base.full() => Resolution::Drop,
        (None, Some(r)) if r.full() == base.full() => Resolution::Drop,
        (Some(_), None) | (None, Some(_)) => unit_conflict(Some(base), left, right),
        // Deleted on both sides.
        (None, None) => Resolution::Drop,
    };
    let body = res.flat_body();
    (res, body)
}

/// A unit that is nothing but its parts.
fn unframed(inner: MergeCertificate) -> UnitBody {
    UnitBody::Container {
        prefix: String::new(),
        inner: Box::new(inner),
        suffix: String::new(),
    }
}

/// Line-merge a unit both sides edited. When all three leads agree the lead
/// is kept outside and only the item interiors are merged (the conflict
/// rendering is unchanged from item-only merging); otherwise the full texts
/// are merged, so trivia edits are merged too.
fn line_merge_unit(base: UnitRef<'_>, l: UnitRef<'_>, r: UnitRef<'_>) -> Resolution {
    let (prefix, b, lt, rt) = if base.lead == l.lead && base.lead == r.lead {
        (
            base.lead,
            base.item.text.clone(),
            l.item.text.clone(),
            r.item.text.clone(),
        )
    } else {
        ("", base.full(), l.full(), r.full())
    };
    let merged = merge3(&Doc::from_str(&b), &Doc::from_str(&lt), &Doc::from_str(&rt));
    let text = format!("{prefix}{}", merged.merged);
    if merged.is_clean() {
        Resolution::Keep(text)
    } else {
        Resolution::Conflict {
            rendered: text,
            conflicts: merged.conflicts,
        }
    }
}

/// Keep a unit's full text, as a ride-through when it carries conflicts.
fn keep_or_carry(side: UnitRef<'_>) -> Resolution {
    if side.item.carried.is_empty() {
        Resolution::Keep(side.full())
    } else {
        Resolution::Carry {
            rendered: side.full(),
            carried: side.item.carried.clone(),
        }
    }
}

/// Merge the text after the last item (the file's trailing comments and
/// newline, or a container's text before its closing brace). One-sided and
/// identical changes are taken as they are; otherwise a line merge, or one of the
/// `use` declarations if that conflicts.
fn merge_trailing(base: &str, left: &str, right: &str) -> (String, Vec<Conflict>, UnitBody) {
    let flat = |text: String, conflicts| {
        let merged = Some(text.clone());
        (text, conflicts, UnitBody::Flat { merged })
    };
    if left == right || right == base {
        return flat(left.to_owned(), Vec::new());
    }
    if left == base {
        return flat(right.to_owned(), Vec::new());
    }
    let m = merge3(
        &Doc::from_str(base),
        &Doc::from_str(left),
        &Doc::from_str(right),
    );
    if !m.is_clean() {
        if let Some(inner) = uses::merge([base, left, right], [""; 3]) {
            return (merged_text(&inner), Vec::new(), unframed(inner));
        }
    }
    flat(m.merged.to_string(), m.conflicts)
}

// ---------------------------------------------------------------------------
// Container recursion
// ---------------------------------------------------------------------------

/// Whether items of this kind get member-granularity recursion.
fn recursable(kind: DefinitionKind) -> bool {
    matches!(
        kind,
        DefinitionKind::Impl | DefinitionKind::Module | DefinitionKind::Trait
    )
}

/// A container item split into `header { members } footer`.
struct ContainerParts {
    header: String,
    members: Segmentation,
    footer: String,
}

/// Split a container item's text into header (through the opening `{`),
/// member segmentation, and footer (from the closing `}`). `None` when the
/// text does not have the expected single-container shape.
fn split_container(text: &str) -> Option<ContainerParts> {
    let defs = extract_definitions(text).ok()?;
    // The first definition must be the container itself, spanning the text.
    let container = defs.first()?;
    if container.byte_range.start != 0 || container.byte_range.end != text.len() {
        return None;
    }
    let header_end = text.find('{')? + 1;
    let footer_start = text.rfind('}')?;
    if footer_start < header_end {
        return None;
    }

    let mut items: Vec<Item> = Vec::new();
    let mut gaps: Vec<String> = Vec::new();
    let mut covered_end = header_end;
    let mut cursor = header_end;
    for def in defs.iter().skip(1) {
        if def.byte_range.start < covered_end {
            continue; // doubly-nested definition; belongs to a member
        }
        if def.byte_range.start < header_end || def.byte_range.end > footer_start {
            return None; // member escapes the braces — unexpected shape
        }
        let (start, end) = (def.byte_range.start, def.byte_range.end);
        gaps.push(text.get(cursor..start)?.to_owned());
        items.push(Item::conflict_free(
            def.clone(),
            text.get(start..end)?.to_owned(),
            start..end,
        ));
        covered_end = end;
        cursor = end;
    }
    gaps.push(text.get(cursor..footer_start)?.to_owned());

    Some(ContainerParts {
        header: text.get(..header_end)?.to_owned(),
        members: Segmentation { items, gaps },
        footer: text.get(footer_start..)?.to_owned(),
    })
}

/// Attempt member-granularity merge of a container unit edited on both sides.
///
/// Applies only when all three items are the same recursable kind and their
/// leads, headers and footers are byte-identical; otherwise `None`, and the
/// caller falls back to the line merge.
fn try_container_merge(
    base: UnitRef<'_>,
    l: UnitRef<'_>,
    r: UnitRef<'_>,
    depth: usize,
) -> Option<(Resolution, UnitBody)> {
    if depth == 0 || base.lead != l.lead || base.lead != r.lead {
        return None;
    }
    let kind = base.item.def.kind;
    if !(recursable(kind) && l.item.def.kind == kind && r.item.def.kind == kind) {
        return None;
    }
    let bp = split_container(&base.item.text)?;
    let lp = split_container(&l.item.text)?;
    let rp = split_container(&r.item.text)?;
    if !(bp.header == lp.header && bp.header == rp.header) {
        return None;
    }
    if !(bp.footer == lp.footer && bp.footer == rp.footer) {
        return None;
    }

    let (out, inner) = structural_merge(&bp.members, &lp.members, &rp.members, depth - 1);
    let prefix = format!("{}{}", base.lead, bp.header);
    let rendered = format!("{prefix}{}{}", out.merged, bp.footer);
    let res = if out.conflicts.is_empty() && out.carried.is_empty() {
        Resolution::Keep(rendered)
    } else if out.conflicts.is_empty() {
        Resolution::Carry {
            rendered,
            carried: out.carried,
        }
    } else {
        // Fresh member-level conflicts (carried ones, if any, are folded into
        // the conflict list so no value is lost at this boundary).
        let mut conflicts = out.conflicts;
        conflicts.extend(out.carried);
        Resolution::Conflict {
            rendered,
            conflicts,
        }
    };
    let body = UnitBody::Container {
        prefix,
        inner: Box::new(inner),
        suffix: bp.footer,
    };
    Some((res, body))
}

// ---------------------------------------------------------------------------
// The merge
// ---------------------------------------------------------------------------

/// Accumulates the merged text, the conflict lists and the certificate.
#[derive(Default)]
struct Assembly {
    merged: String,
    conflicts: Vec<Conflict>,
    carried: Vec<Conflict>,
    units: Vec<Unit>,
}

impl Assembly {
    /// Emit a resolved unit and record it in the certificate.
    fn emit(&mut self, sides: [Option<UnitRef<'_>>; 3], res: Resolution, body: UnitBody) {
        match res {
            Resolution::Keep(text) => self.merged.push_str(&text),
            Resolution::Drop => {}
            Resolution::Conflict {
                rendered,
                mut conflicts,
            } => {
                self.conflicts.append(&mut conflicts);
                self.merged.push_str(&rendered);
            }
            Resolution::Carry {
                rendered,
                mut carried,
            } => {
                self.carried.append(&mut carried);
                self.merged.push_str(&rendered);
            }
        }
        let [b, l, r] = sides;
        self.units.push(Unit {
            base: b.map(|u| u.segment()),
            left: l.map(|u| u.segment()),
            right: r.map(|u| u.segment()),
            body,
        });
    }
}

/// `ids` sorted ascending (side order).
fn sorted(ids: &[usize]) -> Vec<usize> {
    let mut v = ids.to_vec();
    v.sort_unstable();
    v
}

/// For every item of a side, the base index of the nearest item at or before
/// it on that side that pairs with a base item; `None` when there is none.
/// An added item's anchor is where it is emitted.
fn anchors(pairing: &Pairing, side_len: usize) -> Vec<Option<usize>> {
    let mut side_to_base = vec![None; side_len];
    for (b, s) in pairing.base_to_side.iter().enumerate() {
        if let Some(slot) = s.and_then(|s| side_to_base.get_mut(s)) {
            *slot = Some(b);
        }
    }
    let mut out = Vec::with_capacity(side_len);
    let mut last = None;
    for paired in side_to_base {
        if paired.is_some() {
            last = paired;
        }
        out.push(last);
    }
    out
}

/// The added units of both sides and where each is anchored.
struct Adds<'s> {
    left: &'s Segmentation,
    right: &'s Segmentation,
    left_added: Vec<usize>,
    right_added: Vec<usize>,
    left_anchor: &'s [Option<usize>],
    right_anchor: &'s [Option<usize>],
    consumed_right: Vec<bool>,
}

impl Adds<'_> {
    /// Emit the units anchored at `anchor`: left adds in left order (each
    /// deduplicated against a right add of the same identity), then the
    /// remaining right adds in right order.
    fn emit(&mut self, asm: &mut Assembly, anchor: Option<usize>) {
        let left_here: Vec<usize> = self
            .left_added
            .iter()
            .copied()
            .filter(|&j| self.left_anchor.get(j).copied().flatten() == anchor)
            .collect();
        for lj in left_here {
            let Some(lu) = self.left.unit(lj) else {
                continue;
            };
            // Look for an unconsumed right-added item with the same (kind, path).
            let counterpart = self.right_added.iter().copied().find(|&rj| {
                !self.consumed_right.get(rj).copied().unwrap_or(true)
                    && self.right.item_at(rj).is_some_and(|ri| {
                        ri.def.kind == lu.item.def.kind && ri.def.path == lu.item.def.path
                    })
            });
            let Some(ru) = counterpart.and_then(|rj| self.right.unit(rj)) else {
                let res = keep_or_carry(lu);
                let body = res.flat_body();
                asm.emit([None, Some(lu), None], res, body);
                continue;
            };
            if let Some(slot) = self.consumed_right.get_mut(ru.pos) {
                *slot = true;
            }
            // Added on both: identical ⇒ include once; differing ⇒ conflict.
            let res = if ru.full() == lu.full() {
                keep_or_carry(lu)
            } else {
                unit_conflict(None, Some(lu), Some(ru))
            };
            let body = res.flat_body();
            asm.emit([None, Some(lu), Some(ru)], res, body);
        }
        let right_here: Vec<usize> = self
            .right_added
            .iter()
            .copied()
            .filter(|&j| self.right_anchor.get(j).copied().flatten() == anchor)
            .collect();
        for rj in right_here {
            if self.consumed_right.get(rj).copied().unwrap_or(false) {
                continue;
            }
            let Some(ru) = self.right.unit(rj) else {
                continue;
            };
            let res = keep_or_carry(ru);
            let body = res.flat_body();
            asm.emit([None, None, Some(ru)], res, body);
        }
    }
}

/// Run the full definition-granularity structural merge over three
/// segmentations, returning the driver output and the certificate the kernel
/// checks it against.
fn structural_merge(
    base: &Segmentation,
    left: &Segmentation,
    right: &Segmentation,
    depth: usize,
) -> (DriverOutput, MergeCertificate) {
    let left_pair = pair(base, left);
    let right_pair = pair(base, right);
    let mut asm = Assembly::default();

    // Each added unit is anchored after the nearest preceding unit on its own
    // side that survives from the base (or at the start), so it lands where
    // its author put it, with the trivia written for that spot.
    let left_anchor = anchors(&left_pair, left.items.len());
    let right_anchor = anchors(&right_pair, right.items.len());
    let mut adds = Adds {
        left,
        right,
        left_added: sorted(&left_pair.added),
        right_added: sorted(&right_pair.added),
        left_anchor: &left_anchor,
        right_anchor: &right_anchor,
        consumed_right: vec![false; right.items.len()],
    };

    adds.emit(&mut asm, None);
    for i in 0..base.items.len() {
        // A surviving base unit, in base order …
        if let Some(b) = base.unit(i) {
            let paired = |p: &Pairing| p.base_to_side.get(i).copied().flatten();
            let l = paired(&left_pair).and_then(|n| left.unit(n));
            let r = paired(&right_pair).and_then(|n| right.unit(n));
            let (res, body) = resolve_base_item(b, l, r, depth);
            asm.emit([Some(b), l, r], res, body);
        }
        // … then the units each side added right after it.
        adds.emit(&mut asm, Some(i));
    }

    // 4. The trailing text closes the document.
    let (bt, lt, rt) = (base.trailing(), left.trailing(), right.trailing());
    let (trailing, mut tc, body) = merge_trailing(bt, lt, rt);
    asm.merged.push_str(&trailing);
    asm.conflicts.append(&mut tc);
    asm.units.push(Unit {
        base: Some(Segment::new(base.items.len(), bt)),
        left: Some(Segment::new(left.items.len(), lt)),
        right: Some(Segment::new(right.items.len(), rt)),
        body,
    });

    let cert = MergeCertificate { units: asm.units };
    let out = DriverOutput {
        certificate: asm.conflicts.is_empty().then(|| cert.clone()),
        merged: asm.merged,
        conflicts: asm.conflicts,
        carried: asm.carried,
        driver: "rust-structural",
    };
    (out, cert)
}

// ---------------------------------------------------------------------------
// Conflict-value queries
// ---------------------------------------------------------------------------

/// One conflict value found in a source file: where it is and what contains it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictValue {
    /// Qualified path of the definition containing the value, if any
    /// (`None` when the value sits between definitions).
    pub definition: Option<String>,
    /// 1-based line of the `<<<<<<<` marker in the original text.
    pub line: usize,
    /// 1-based line of the closing `>>>>>>>` marker in the original text, so
    /// `line..=end_line` is the value's full span.
    pub end_line: usize,
    /// The left variant's lines.
    pub left: Vec<String>,
    /// The right variant's lines.
    pub right: Vec<String>,
}

/// List the conflict values carried by `source`, each pinned to the definition
/// containing it (§5.4: conflicts are first-class, queryable values).
///
/// Returns an empty list for a conflict-free file, and `None` when the marker
/// structure is malformed.
#[must_use]
pub fn conflict_values(source: &str) -> Option<Vec<ConflictValue>> {
    let prepared = Prepared::of(source)?;
    if prepared.values.is_empty() {
        return Some(Vec::new());
    }
    let defs = extract_definitions(&prepared.sanitized).ok()?;

    // Recover each value's line in the ORIGINAL text by re-scanning blocks.
    let blocks = scan_marker_blocks(source)?;

    let mut out = Vec::new();
    for ((range, _), (bstart, _, block)) in prepared.values.iter().zip(blocks) {
        // The deepest definition containing the sanitized range.
        let definition = defs
            .iter()
            .filter(|d| d.byte_range.start <= range.start && range.end <= d.byte_range.end)
            .max_by_key(|d| d.byte_range.start)
            .map(|d| d.path.clone());
        let line = source[..bstart].matches('\n').count() + 1;
        let end_line = line + block.original.matches('\n').count();
        out.push(ConflictValue {
            definition,
            line,
            end_line,
            left: block.left,
            right: block.right,
        });
    }
    Some(out)
}
