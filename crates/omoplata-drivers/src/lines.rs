//! A check on the lines of a merge that units alone cannot make.

use std::collections::HashMap;

/// Whether each line is in the result as often as both sides' changes make it.
///
/// In Markdown, one side can put a line in another kind of block, for example by
/// opening a `<div>` above it. As blocks, that is a deletion and an addition, and
/// what the other side did to the line is not seen to concern the addition. In
/// Rust, two sides that each add an import on top both move the comment above it.
pub(crate) fn lines_add_up(versions: [&str; 3], merged: &str) -> bool {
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
