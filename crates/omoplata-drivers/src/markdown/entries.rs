//! Merging lists of entries: blocks, table rows or list items.
//!
//! Each side is aligned with the base. An entry that one side changed takes that
//! side's version. What needs a judgement is two sides adding entries at one
//! place, and [`Level::combine`] keeps both only when their names tell them apart.
//! Every doubt ends in `None`, and the region stays the conflict it was.

use std::cmp::Ordering;
use std::ops::Range;

use omoplata_algebra::{admit, merge3, Admission, Doc};
use pulldown_cmark::HeadingLevel;

use super::parse::{Entry, Kind, Name, Style, Text};

/// The base, left and right versions of the file.
pub(super) type Texts<'a> = [Text<'a>; 3];

const BASE: usize = 0;
const LEFT: usize = 1;
const RIGHT: usize = 2;

/// Above this many comparisons a table or list is left to the line merge.
const MAX_ALIGN: usize = 16_000_000;

/// Part of the merged file: its lines on each side and its merged text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Piece {
    pub sides: [Option<Range<usize>>; 3],
    /// `None` when the merge drops it.
    pub merged: Option<String>,
}

/// A merged entry. A table or list merged part by part has a piece for each.
#[derive(Debug, Clone)]
pub(super) struct Merged {
    pub kind: Kind,
    pub name: Option<Name>,
    pub pieces: Vec<Piece>,
}

impl Merged {
    pub fn text(&self) -> String {
        self.pieces
            .iter()
            .filter_map(|p| p.merged.as_deref())
            .collect()
    }

    fn is_kept(&self) -> bool {
        self.pieces.iter().any(|p| p.merged.is_some())
    }
}

/// What the entries being merged are, which decides when two additions at one
/// place can both stay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Blocks,
    Rows,
    Items { ordered: bool },
}

/// Merge the blocks in `spans`, one range of block indexes per side.
pub(super) fn merge_blocks(texts: &Texts, spans: &[Range<usize>; 3]) -> Option<Vec<Merged>> {
    let entries = [BASE, LEFT, RIGHT].map(|k| &texts[k].blocks[spans[k].clone()]);
    let before = &texts[BASE].blocks[..spans[BASE].start];
    let after = &texts[BASE].blocks[spans[BASE].end..];
    merge(texts, entries, Level::Blocks, before, after)
}

/// `before` and `after` are the base entries around the ones being merged.
fn merge(
    texts: &Texts,
    entries: [&[Entry]; 3],
    level: Level,
    before: &[Entry],
    after: &[Entry],
) -> Option<Vec<Merged>> {
    let [base, left, right] = entries;
    let to_left = align(texts, LEFT, base, left)?;
    let to_right = align(texts, RIGHT, base, right)?;

    let sorted = level != Level::Blocks && is_sorted(base);
    let mut out = Vec::new();
    // The first entries not merged yet.
    let (mut b, mut l, mut r) = (0, 0, 0);
    loop {
        // The next base entry that both sides still have.
        let next = (b..base.len()).find(|i| to_left[*i].is_some() && to_right[*i].is_some());
        let (b2, l2, r2) = match next {
            Some(i) => (i, to_left[i]?, to_right[i]?),
            None => (base.len(), left.len(), right.len()),
        };
        let gone = b..b2;
        if gone.is_empty() {
            let place = Place {
                level,
                sorted,
                before: [before, &base[..b]],
                after: base.get(b).or_else(|| after.first()),
            };
            place.combine(texts, &left[l..l2], &right[r..r2], &mut out)?;
        } else {
            drop_entries(
                texts,
                [&base[gone.clone()], &left[l..l2], &right[r..r2]],
                [&to_left[gone.clone()], &to_right[gone]],
                [l, r],
                &mut out,
            )?;
        }
        if next.is_none() {
            break;
        }
        out.push(merge_one(texts, [&base[b2], &left[l2], &right[r2]])?);
        (b, l, r) = (b2 + 1, l2 + 1, r2 + 1);
    }
    if level != Level::Blocks && repeats_a_name(&out, entries) {
        return None;
    }
    Some(out)
}

/// A run of base entries that at least one side dropped. The side that dropped
/// them may have written others instead, if the other side left the run alone.
fn drop_entries(
    texts: &Texts,
    [base, left, right]: [&[Entry]; 3],
    maps: [&[Option<usize>]; 2],
    from: [usize; 2],
    out: &mut Vec<Merged>,
) -> Option<()> {
    let sides = [left, right];
    let mut added = [Vec::new(), Vec::new()];
    for k in 0..2 {
        for (i, entry) in sides[k].iter().enumerate() {
            if !maps[k].contains(&Some(from[k] + i)) {
                added[k].push(entry);
            }
        }
    }
    let dropped = |k: usize| maps[k].iter().any(Option::is_none);
    if (!added[0].is_empty() && dropped(1)) || (!added[1].is_empty() && dropped(0)) {
        return None;
    }
    for (i, entry) in base.iter().enumerate() {
        let kept = [0, 1].map(|k| maps[k][i].map(|at| &sides[k][at - from[k]]));
        for (k, side) in kept.iter().enumerate() {
            // One side dropped what the other edited.
            if side.is_some_and(|e| !same(texts, (k + 1, e), (BASE, entry))) {
                return None;
            }
        }
        out.push(Merged {
            kind: entry.kind,
            name: entry.name.clone(),
            pieces: vec![Piece {
                sides: [
                    Some(entry.lines.clone()),
                    kept[0].map(|e| e.lines.clone()),
                    kept[1].map(|e| e.lines.clone()),
                ],
                merged: None,
            }],
        });
    }
    for (k, entries) in added.iter().enumerate() {
        out.extend(entries.iter().map(|e| one_sided(texts, k + 1, e)));
    }
    Some(())
}

/// Merge an entry that all three versions have.
fn merge_one(texts: &Texts, entries: [&Entry; 3]) -> Option<Merged> {
    let [base, left, right] = entries;
    let texts_of = [BASE, LEFT, RIGHT].map(|k| texts[k].text(entries[k].lines.clone()));
    let [b, l, r] = &texts_of;
    let merged = if l == r || r == b {
        l.clone()
    } else if l == b {
        r.clone()
    } else {
        return merge_parts(texts, entries).or_else(|| {
            let docs = [b, l, r].map(|t| Doc::from_str(t));
            // The kernel also admits edits of lines that touch. Whether those
            // belong together is for the rules above to say.
            if !merge3(&docs[0], &docs[1], &docs[2]).is_clean() {
                return None;
            }
            match admit(&docs[0], &docs[1], &docs[2]) {
                Admission::Merged { result, .. } => whole(entries, base.kind, result.to_string()),
                Admission::Conflict(_) => None,
            }
        });
    };
    let kind = if r == b { left.kind } else { right.kind };
    whole(entries, kind, merged)
}

/// One piece for the merged entry. Its name is what the sides made of it; `None`
/// if they renamed it differently.
fn whole(entries: [&Entry; 3], kind: Kind, merged: String) -> Option<Merged> {
    let [base, left, right] = entries.map(|e| &e.name);
    let name = if left == right || right == base {
        left
    } else if left == base {
        right
    } else {
        return None;
    };
    Some(Merged {
        kind,
        name: name.clone(),
        pieces: vec![Piece {
            sides: entries.map(|e| Some(e.lines.clone())),
            merged: Some(merged),
        }],
    })
}

/// Merge a table row by row, or a list item by item.
fn merge_parts(texts: &Texts, entries: [&Entry; 3]) -> Option<Merged> {
    let kind = entries[BASE].kind;
    if entries.iter().any(|e| e.kind != kind || e.parts.is_empty()) {
        return None;
    }
    let level = match kind {
        Kind::Table => Level::Rows,
        Kind::List { ordered } => Level::Items { ordered },
        _ => return None,
    };
    // Rows written for another number of columns do not fit.
    if level == Level::Rows
        && entries
            .iter()
            .any(|e| e.parts[0].kind != entries[BASE].parts[0].kind)
    {
        return None;
    }
    let parts = merge(texts, entries.map(|e| &e.parts[..]), level, &[], &[])?;
    Some(Merged {
        kind,
        name: None,
        pieces: parts.into_iter().flat_map(|m| m.pieces).collect(),
    })
}

fn one_sided(texts: &Texts, side: usize, entry: &Entry) -> Merged {
    let mut sides = [None, None, None];
    sides[side] = Some(entry.lines.clone());
    Merged {
        kind: entry.kind,
        name: entry.name.clone(),
        pieces: vec![Piece {
            sides,
            merged: Some(texts[side].text(entry.lines.clone())),
        }],
    }
}

/// An entry that both sides added, with the same text.
fn shared(texts: &Texts, left: &Entry, right: &Entry) -> Merged {
    let mut merged = one_sided(texts, LEFT, left);
    merged.pieces[0].sides[RIGHT] = Some(right.lines.clone());
    merged
}

fn same(texts: &Texts, (i, a): (usize, &Entry), (j, b): (usize, &Entry)) -> bool {
    a.kind == b.kind && texts[i].text(a.lines.clone()) == texts[j].text(b.lines.clone())
}

fn all_same(texts: &Texts, left: &[Entry], right: &[Entry]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(l, r)| same(texts, (LEFT, l), (RIGHT, r)))
}

/// Whether the merge has a name more often than any of the versions has. Two
/// sides then added the same thing at two places.
fn repeats_a_name(merged: &[Merged], versions: [&[Entry]; 3]) -> bool {
    merged.iter().filter(|m| m.is_kept()).any(|m| {
        let Some(name) = &m.name else { return false };
        let count = merged
            .iter()
            .filter(|o| o.is_kept() && o.name.as_ref() == Some(name))
            .count();
        let most = versions.iter().map(|v| times(v, name)).max();
        most.is_some_and(|most| count > most.max(1))
    })
}

fn times(entries: &[Entry], name: &Name) -> usize {
    entries
        .iter()
        .filter(|e| e.name.as_ref() == Some(name))
        .count()
}

/// For each base entry, the entry of `side` it became. Equal entries are matched
/// first, then entries with one name, then runs of equal length and kinds: such
/// a run was edited in place.
fn align(texts: &Texts, k: usize, base: &[Entry], side: &[Entry]) -> Option<Vec<Option<usize>>> {
    let mut map = vec![None; base.len()];
    let equal = |b: &Entry, s: &Entry| b.kind == s.kind && texts[BASE].body(b) == texts[k].body(s);
    match_run(&mut map, base, side, (0..base.len(), 0..side.len()), &equal)?;
    let named = |b: &Entry, s: &Entry| {
        b.kind == s.kind
            && b.name.as_ref().is_some_and(|n| {
                s.name.as_ref() == Some(n) && times(base, n) == 1 && times(side, n) == 1
            })
    };
    for gap in gaps(&map, side.len()) {
        match_run(&mut map, base, side, gap, &named)?;
    }
    for (b, s) in gaps(&map, side.len()) {
        let kinds = |entries: &[Entry]| entries.iter().map(|e| e.kind).collect::<Vec<_>>();
        if kinds(&base[b.clone()]) == kinds(&side[s.clone()]) {
            for (i, j) in b.zip(s) {
                map[i] = Some(j);
            }
        }
    }
    Some(map)
}

/// The unmatched runs between matched entries.
fn gaps(map: &[Option<usize>], side_len: usize) -> Vec<(Range<usize>, Range<usize>)> {
    let mut out = Vec::new();
    let (mut b, mut s) = (0, 0);
    let end = (map.len(), Some(side_len));
    for (i, to) in map.iter().copied().enumerate().chain([end]) {
        let Some(j) = to else { continue };
        if b < i && s < j {
            out.push((b..i, s..j));
        }
        (b, s) = (i + 1, j + 1);
    }
    out
}

/// Add a longest common subsequence of the two ranges under `eq` to `map`.
fn match_run(
    map: &mut [Option<usize>],
    base: &[Entry],
    side: &[Entry],
    (mut b, mut s): (Range<usize>, Range<usize>),
    eq: &dyn Fn(&Entry, &Entry) -> bool,
) -> Option<()> {
    while !b.is_empty() && !s.is_empty() && eq(&base[b.start], &side[s.start]) {
        map[b.start] = Some(s.start);
        b.start += 1;
        s.start += 1;
    }
    while !b.is_empty() && !s.is_empty() && eq(&base[b.end - 1], &side[s.end - 1]) {
        b.end -= 1;
        s.end -= 1;
        map[b.end] = Some(s.end);
    }
    let (n, m) = (b.len(), s.len());
    if n.checked_mul(m)? > MAX_ALIGN {
        return None;
    }
    // `longest[i][j]` is for the ranges from `i` and from `j`.
    let mut longest = vec![0u32; (n + 1) * (m + 1)];
    let at = |i: usize, j: usize| i * (m + 1) + j;
    let mut hits = vec![false; n * m];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            let hit = eq(&base[b.start + i], &side[s.start + j]);
            hits[i * m + j] = hit;
            longest[at(i, j)] = if hit {
                longest[at(i + 1, j + 1)] + 1
            } else {
                longest[at(i + 1, j)].max(longest[at(i, j + 1)])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if hits[i * m + j] {
            map[b.start + i] = Some(s.start + j);
            i += 1;
            j += 1;
        } else if longest[at(i + 1, j)] >= longest[at(i, j + 1)] {
            i += 1;
        } else {
            j += 1;
        }
    }
    Some(())
}

/// Entries that were added together and stay together, known by the first one's
/// name: a row, an item, or a section with everything in it.
#[derive(Debug, Clone, Copy)]
struct Group<'e> {
    name: &'e Name,
    entries: &'e [Entry],
}

/// A place between two base entries where a side added something.
struct Place<'e> {
    level: Level,
    /// Whether the base entries are in the order of their names.
    sorted: bool,
    /// The base entries before it, in two runs.
    before: [&'e [Entry]; 2],
    after: Option<&'e Entry>,
}

impl Place<'_> {
    /// Merge what the two sides added at one place.
    ///
    /// Entries both sides have are kept once. Of the rest, both sides' are kept
    /// only if names tell them apart: two entries with one name are two versions
    /// of one thing, and entries without names may be too.
    fn combine(
        &self,
        texts: &Texts,
        left: &[Entry],
        right: &[Entry],
        out: &mut Vec<Merged>,
    ) -> Option<()> {
        // What both sides added first, or last, needs no names.
        let same_at = |l: &Entry, r: &Entry| same(texts, (LEFT, l), (RIGHT, r));
        let first = left
            .iter()
            .zip(right)
            .take_while(|(l, r)| same_at(l, r))
            .count();
        let (shared_first, left) = left.split_at(first);
        let (right_first, right) = right.split_at(first);
        let last = left
            .iter()
            .rev()
            .zip(right.iter().rev())
            .take_while(|(l, r)| same_at(l, r))
            .count();
        let (left, shared_last) = left.split_at(left.len() - last);
        let (right, right_last) = right.split_at(right.len() - last);

        let both = |l: &[Entry], r: &[Entry]| -> Vec<Merged> {
            l.iter().zip(r).map(|(l, r)| shared(texts, l, r)).collect()
        };
        out.extend(both(shared_first, right_first));
        if left.is_empty() || right.is_empty() {
            out.extend(left.iter().map(|e| one_sided(texts, LEFT, e)));
            out.extend(right.iter().map(|e| one_sided(texts, RIGHT, e)));
        } else {
            let place = Place {
                after: shared_last.first().or(self.after),
                ..*self
            };
            place.combine_different(texts, left, right, out)?;
        }
        out.extend(both(shared_last, right_last));
        Some(())
    }

    fn combine_different(
        &self,
        texts: &Texts,
        left: &[Entry],
        right: &[Entry],
        out: &mut Vec<Merged>,
    ) -> Option<()> {
        match self.level {
            // The place of a step among the steps is part of what it says.
            Level::Items { ordered: true } => None,
            Level::Rows | Level::Items { .. } => {
                keep_both(texts, &singles(left)?, &singles(right)?, self.sorted, out)
            }
            Level::Blocks => {
                let (left_text, left_sections) = sections(left)?;
                let (right_text, right_sections) = sections(right)?;
                if left_sections.is_empty() && right_sections.is_empty() {
                    let style = self.paragraph_style()?;
                    let left = paragraphs(left, style)?;
                    return keep_both(texts, &left, &paragraphs(right, style)?, false, out);
                }
                // New sections must not take over what follows them: text, or a
                // section below theirs, would go to whichever comes last.
                let tops = [&left_sections, &right_sections]
                    .map(|s| s.first().and_then(|g| heading(&g.entries[0])));
                let clear = self.after.is_none_or(|e| {
                    e.kind == Kind::Tail
                        || heading(e).is_some_and(|next| tops.iter().flatten().all(|t| next <= *t))
                });
                if !clear || (!left_text.is_empty() && !right_text.is_empty()) {
                    return None;
                }
                if let [Some(l), Some(r)] = tops {
                    if l != r || both_numbered(&left_sections, &right_sections) {
                        return None;
                    }
                }
                // Text without a heading continues the section before, so it
                // comes ahead of the other side's new sections.
                out.extend(left_text.iter().map(|e| one_sided(texts, LEFT, e)));
                out.extend(right_text.iter().map(|e| one_sided(texts, RIGHT, e)));
                keep_both(texts, &left_sections, &right_sections, false, out)
            }
        }
    }
}

impl Place<'_> {
    /// How paragraphs in the section around this place show their names. New ones
    /// are taken as separate descriptions only where the section already has one
    /// like them.
    fn paragraph_style(&self) -> Option<Style> {
        let [far, near] = self.before;
        near.iter()
            .rev()
            .chain(far.iter().rev())
            .take_while(|b| heading(b).is_none())
            .filter(|b| b.kind == Kind::Paragraph)
            .find_map(|b| b.name.as_ref())
            .map(|n| n.style)
    }
}

/// Each entry as its own group.
fn singles(entries: &[Entry]) -> Option<Vec<Group<'_>>> {
    entries
        .iter()
        .map(|e| {
            Some(Group {
                name: e.name.as_ref()?,
                entries: std::slice::from_ref(e),
            })
        })
        .collect()
}

const fn heading(entry: &Entry) -> Option<HeadingLevel> {
    match entry.kind {
        Kind::Heading(level) => Some(level),
        _ => None,
    }
}

/// The blocks before the first heading, and a group for each section. `None`
/// when a later heading is above the first one.
fn sections(blocks: &[Entry]) -> Option<(&[Entry], Vec<Group<'_>>)> {
    let first = blocks.iter().position(|b| heading(b).is_some());
    let (text, rest) = blocks.split_at(first.unwrap_or(blocks.len()));
    let Some(top) = rest.first().and_then(heading) else {
        return Some((text, Vec::new()));
    };
    if rest.iter().filter_map(heading).any(|level| level < top) {
        return None;
    }
    Some((text, groups(rest, |b| heading(b) == Some(top))?))
}

/// Cut `entries` before each one that `starts` a group.
fn groups(entries: &[Entry], starts: impl Fn(&Entry) -> bool) -> Option<Vec<Group<'_>>> {
    let mut cuts: Vec<usize> = (0..entries.len())
        .filter(|i| starts(&entries[*i]))
        .collect();
    if cuts.first() != Some(&0) {
        return None;
    }
    cuts.push(entries.len());
    cuts.windows(2)
        .map(|w| {
            Some(Group {
                name: entries[w[0]].name.as_ref()?,
                entries: &entries[w[0]..w[1]],
            })
        })
        .collect()
}

/// A group for each paragraph with a name of this style, up to the next one.
fn paragraphs(blocks: &[Entry], style: Style) -> Option<Vec<Group<'_>>> {
    groups(blocks, |b| {
        b.kind == Kind::Paragraph && b.name.as_ref().is_some_and(|n| n.style == style)
    })
}

/// Whether each side has a section with a number that the other does not have.
/// Two sides that both took "the next number" mean the same place.
fn both_numbered(left: &[Group], right: &[Group]) -> bool {
    let numbered = |groups: &[Group], others: &[Group]| {
        groups.iter().any(|g| {
            let word = g.name.text.split(' ').next().unwrap_or_default();
            word.contains(|c: char| c.is_ascii_digit()) && !others.iter().any(|o| o.name == g.name)
        })
    };
    numbered(left, right) && numbered(right, left)
}

/// Keep both sides' groups: a shared one once, and between shared ones the
/// left's before the right's, or by name where the entries are `sorted`.
fn keep_both(
    texts: &Texts,
    left: &[Group],
    right: &[Group],
    sorted: bool,
    out: &mut Vec<Merged>,
) -> Option<()> {
    let rising = |groups: &[Group]| {
        groups
            .windows(2)
            .all(|w| natural(&w[0].name.text, &w[1].name.text) == Ordering::Less)
    };
    let sorted = sorted && rising(left) && rising(right);
    let emit = |side: usize, group: &Group, out: &mut Vec<Merged>| {
        out.extend(group.entries.iter().map(|e| one_sided(texts, side, e)));
    };
    let find = |groups: &[Group], name: &Name| groups.iter().position(|g| g.name.text == name.text);
    let unique =
        |groups: &[Group]| (0..groups.len()).all(|i| find(groups, groups[i].name) == Some(i));
    if !unique(left) || !unique(right) {
        return None;
    }

    let (mut l, mut r) = (0, 0);
    while l < left.len() || r < right.len() {
        let in_right = left.get(l).map(|g| find(right, g.name));
        let in_left = right.get(r).map(|g| find(left, g.name));
        match (in_right, in_left) {
            (Some(None), Some(None)) if sorted => {
                if natural(&left[l].name.text, &right[r].name.text) == Ordering::Greater {
                    emit(RIGHT, &right[r], out);
                    r += 1;
                } else {
                    emit(LEFT, &left[l], out);
                    l += 1;
                }
            }
            (Some(None), _) => {
                emit(LEFT, &left[l], out);
                l += 1;
            }
            (_, Some(None)) => {
                emit(RIGHT, &right[r], out);
                r += 1;
            }
            // Both sides have the next group: it must be the same one, with the
            // same text.
            (Some(Some(at)), Some(Some(_)))
                if at == r && all_same(texts, left[l].entries, right[r].entries) =>
            {
                let pairs = left[l].entries.iter().zip(right[r].entries);
                out.extend(pairs.map(|(a, b)| shared(texts, a, b)));
                l += 1;
                r += 1;
            }
            _ => return None,
        }
    }
    Some(())
}

/// Whether the entries so far are in the order of their names.
fn is_sorted(entries: &[Entry]) -> bool {
    let names: Vec<&str> = entries
        .iter()
        .filter(|e| !matches!(e.kind, Kind::Head(_)))
        .map(|e| e.name.as_ref().map_or("", |n| &n.text))
        .collect();
    names.len() > 1
        && names
            .windows(2)
            .all(|w| natural(w[0], w[1]) == Ordering::Less)
}

/// Compare names with numbers in them by value, so that `v9` is before `v10`.
fn natural(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) = (a, b);
    loop {
        let digits = |s: &str| s.len() - s.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let (n, m) = (digits(x), digits(y));
        if n > 0 && m > 0 {
            let (p, q) = (
                x[..n].trim_start_matches('0'),
                y[..m].trim_start_matches('0'),
            );
            let order = p.len().cmp(&q.len()).then_with(|| p.cmp(q));
            if order != Ordering::Equal {
                return order;
            }
            (x, y) = (&x[n..], &y[m..]);
            continue;
        }
        let (mut i, mut j) = (x.chars(), y.chars());
        match (i.next(), j.next()) {
            (None, None) => return a.cmp(b),
            (p, q) if p == q => (x, y) = (i.as_str(), j.as_str()),
            (p, q) => return p.cmp(&q),
        }
    }
}
