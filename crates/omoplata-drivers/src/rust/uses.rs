//! Merging `use` declarations one at a time (ADR-0041).
//!
//! The order of `use` declarations means nothing to Rust, and each says what it
//! imports from. So two that are next to each other are two things, also where a
//! line merge sees one changed spot. A declaration that one side added, edited or
//! deleted takes that side's version.
//!
//! What stays a conflict: one declaration that both sides changed or added
//! differently, and a name that would be imported twice.

use std::collections::HashMap;

use omoplata_algebra::{
    certificate::merged_text, unit_admissible, verify_certificate, MergeCertificate, Segment, Unit,
    UnitBody,
};
use omoplata_identity::{header_end, outside_of_nodes, parses_cleanly, use_declarations};

use crate::lines_add_up;

/// One version of the text before an item, cut at its `use` declarations.
struct Side<'a> {
    /// The text up to the first declaration, if a blank line ends it. A file's
    /// inner attributes and doc comment are always in it.
    head: &'a str,
    /// What a declaration imports from, and its lines with those before it.
    uses: Vec<(String, &'a str)>,
    /// The text after the last declaration, with the item.
    tail: &'a str,
}

impl<'a> Side<'a> {
    /// Cut `text`, of which the first `lead` bytes are before the item. `None`
    /// if a declaration shares a line with something else, or if two import
    /// from the same place and so cannot be told apart.
    fn cut(text: &'a str, lead: usize) -> Option<Self> {
        let all = use_declarations(text).ok()?;
        let mut uses: Vec<(String, &str)> = Vec::new();
        let mut head = 0;
        let mut at = 0;
        for declaration in all.iter().filter(|u| u.byte_range.start < lead) {
            let (start, end) = (declaration.byte_range.start, declaration.byte_range.end);
            let line = text[..start].rfind('\n').map_or(0, |i| i + 1);
            let next = end + text[end..].find('\n')? + 1;
            let rest = text[end..next].trim();
            if line < at
                || next > lead
                || !text[line..start].trim().is_empty()
                || !(rest.is_empty() || rest.starts_with("//"))
            {
                return None;
            }
            if uses.is_empty() {
                let before = &text[..line];
                head = match before.rfind("\n\n") {
                    Some(blank) => blank + 2,
                    None => usize::from(before.starts_with('\n')),
                };
                // A comment can have a blank line in it.
                let node = outside_of_nodes(text, head).ok()?;
                head = text[..node].rfind('\n').map_or(0, |i| i + 1);
                // Up to the end of its line; a line comment may include that.
                let inner = header_end(text).ok()?;
                if inner > head {
                    let whole = text[..inner].ends_with('\n');
                    head = if whole {
                        inner
                    } else {
                        inner + text[inner..].find('\n')? + 1
                    };
                }
                if head > line {
                    return None;
                }
                at = head;
            }
            if uses.iter().any(|(source, _)| *source == declaration.source) {
                return None;
            }
            uses.push((declaration.source.clone(), &text[at..next]));
            at = next;
        }
        (!uses.is_empty()).then_some(Self {
            head: &text[..head],
            uses,
            tail: &text[at..],
        })
    }

    fn find(&self, source: &str) -> Option<usize> {
        self.uses.iter().position(|(s, _)| s == source)
    }

    fn is_sorted(&self) -> bool {
        self.uses.windows(2).all(|w| w[0].0 < w[1].0)
    }
}

/// Merge the texts before an item, `leads`, one `use` declaration at a time, and
/// the `items` after them, which at most one side may have changed. The result
/// is a certificate for each lead with its item. `None` leaves it a conflict.
pub(super) fn merge(leads: [&str; 3], items: [&str; 3]) -> Option<MergeCertificate> {
    let texts = [0, 1, 2].map(|k| format!("{}{}", leads[k], items[k]));
    let [base, left, right] = [0, 1, 2].map(|k| Side::cut(&texts[k], leads[k].len()));
    let mut sides = [base?, left?, right?];
    name_by_module(&mut sides);
    let sides = [&sides[0], &sides[1], &sides[2]];
    if replaces_a_deletion(sides) {
        return None;
    }

    let mut units = vec![unit(
        [0, 1, 2].map(|k| Some(Segment::new(0, sides[k].head))),
    )?];
    for source in order(sides)? {
        units.push(unit([0, 1, 2].map(|k| {
            let at = sides[k].find(source)?;
            Some(Segment::new(at + 1, sides[k].uses[at].1))
        }))?);
    }
    units.push(unit([0, 1, 2].map(|k| {
        Some(Segment::new(sides[k].uses.len() + 1, sides[k].tail))
    }))?);

    let certificate = MergeCertificate { units };
    let merged = merged_text(&certificate);
    verify_certificate(&texts[0], &texts[1], &texts[2], &merged, &certificate).ok()?;
    // A comment above the first declaration goes to whichever is first, so two
    // additions above that one would each bring a copy.
    if !lines_add_up(texts.each_ref().map(String::as_str), &merged) {
        return None;
    }
    let clean = |text: &str| parses_cleanly(text).unwrap_or(false);
    if texts.iter().all(|text| clean(text)) && !clean(&merged) {
        return None;
    }
    (!imports_twice(&merged, &texts)?).then_some(certificate)
}

/// The module a declaration imports from: `use a::B;` and `use a::{B, C};` both
/// import from `a`.
fn module(source: &str) -> &str {
    let path = source.trim_end_matches('*');
    path.rfind("::").map_or(path, |at| &path[..at + 2])
}

/// Know a declaration by its module alone where no version has two for that
/// module, so that `use a::B;` turned into `use a::{B, C};` is an edit.
fn name_by_module(sides: &mut [Side; 3]) {
    let mut most: HashMap<String, usize> = HashMap::new();
    for side in &*sides {
        let mut here: HashMap<&str, usize> = HashMap::new();
        for (source, _) in &side.uses {
            *here.entry(module(source)).or_default() += 1;
        }
        for (module, count) in here {
            let most = most.entry(module.to_owned()).or_default();
            *most = count.max(*most);
        }
    }
    for (source, _) in sides.iter_mut().flat_map(|side| &mut side.uses) {
        if most.get(module(source)) == Some(&1) {
            *source = module(source).to_owned();
        }
    }
}

/// Whether both sides dropped a declaration and one of them wrote another for
/// the same module. That may be an edit against a deletion.
fn replaces_a_deletion([base, left, right]: [&Side; 3]) -> bool {
    let gone = |source: &str| left.find(source).is_none() && right.find(source).is_none();
    let mut dropped = base.uses.iter().filter(|(source, _)| gone(source));
    dropped.any(|(old, _)| {
        let mut all = left.uses.iter().chain(&right.uses);
        all.any(|(new, _)| module(new) == module(old) && base.find(new).is_none())
    })
}

/// What every declaration of any side imports from, in the order of the result.
fn order<'a>([base, left, right]: [&'a Side; 3]) -> Option<Vec<&'a str>> {
    let sorted = [base, left, right].iter().all(|side| side.is_sorted());
    let mut out: Vec<&str> = Vec::new();
    let (mut l, mut r) = (0, 0);
    loop {
        let next_left = left.uses.get(l).map(|(source, _)| source.as_str());
        let next_right = right.uses.get(r).map(|(source, _)| source.as_str());
        let left_only = next_left.filter(|source| right.find(source).is_none());
        let right_only = next_right.filter(|source| left.find(source).is_none());
        match (left_only, right_only) {
            (Some(a), Some(b)) if sorted && b < a => {
                out.push(b);
                r += 1;
            }
            (Some(a), _) => {
                out.push(a);
                l += 1;
            }
            (None, Some(b)) => {
                out.push(b);
                r += 1;
            }
            (None, None) if next_left == next_right => {
                let Some(source) = next_left else { break };
                out.push(source);
                l += 1;
                r += 1;
            }
            // The sides have them in different orders.
            (None, None) => return None,
        }
    }
    let gone = base.uses.iter().map(|(source, _)| source.as_str());
    let gone: Vec<&str> = gone.filter(|source| !out.contains(source)).collect();
    out.extend(gone);
    Some(out)
}

/// A unit with the changed side's version, `None` if both changed it.
fn unit(sides: [Option<Segment>; 3]) -> Option<Unit> {
    let [b, l, r] = sides
        .each_ref()
        .map(|s| s.as_ref().map(|s| s.text.as_str()));
    let merged = if l == b { r } else { l };
    if !unit_admissible(b, l, r, merged) {
        return None;
    }
    let merged = merged.map(str::to_owned);
    let [base, left, right] = sides;
    Some(Unit {
        base,
        left,
        right,
        body: UnitBody::Flat { merged },
    })
}

/// Whether the merge imports a name more often than any of the versions does.
fn imports_twice(merged: &str, versions: &[String; 3]) -> Option<bool> {
    let versions = versions.each_ref().map(|text| imports(text));
    let [base, left, right] = versions;
    let versions = [base?, left?, right?];
    let twice = imports(merged)?.into_iter().any(|(name, count)| {
        count > 1
            && versions
                .iter()
                .all(|v| v.get(&name).copied().unwrap_or(0) < count)
    });
    Some(twice)
}

fn imports(text: &str) -> Option<HashMap<String, usize>> {
    let mut out = HashMap::new();
    for name in use_declarations(text)
        .ok()?
        .into_iter()
        .flat_map(|u| u.names)
    {
        *out.entry(name).or_default() += 1;
    }
    Some(out)
}

#[cfg(test)]
mod tests;
