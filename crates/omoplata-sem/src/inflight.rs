//! Duplicate work between in-flight changes (§5.7, ADR-0038).
//!
//! Two agents that write the same thing do it in *new* definitions. So this
//! module first reduces each change to the definitions it newly wrote, and only
//! then compares them by embedding. What is left out, and why, is measured in
//! `docs/adr/0038-dup-compares-new-definitions.md`.

use std::collections::HashSet;

use omoplata_identity::{
    extract_definitions, match_definitions, Definition, DefinitionKind, MatchStatus,
};

use crate::{cosine, cosine_with_norms, definition_text, norm_sq, Embedder, SemError};

/// Definitions with fewer words than this are not compared: a one-line getter
/// or a `path_in` looks like every other one whatever it is for.
pub const MIN_WORDS: usize = 20;

/// The [`crate::HashingEmbedder`] dimension to compare changes with.
///
/// At [`crate::DEFAULT_DIM`] the features of two long functions fall into the
/// same few buckets, and unrelated ones score above 0.85.
pub const IN_FLIGHT_DIM: usize = 4096;

/// One Rust file that a change edits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileEdit {
    /// The file's path from the root of the tree.
    pub path: String,
    /// The versions the change started from: none for a file it adds, more than
    /// one if it builds on several trees.
    pub old: Vec<String>,
    /// The change's version, or `None` if it deletes the file.
    pub new: Option<String>,
}

/// A definition that a change newly wrote.
#[derive(Debug, Clone, PartialEq)]
pub struct NewDefinition {
    /// Which of its workspace's changes wrote it. Changes of a stack have their
    /// own version of each file, so byte ranges compare only within one.
    /// [`new_definitions`] sets 0.
    pub change: usize,
    /// The file it is in.
    pub path: String,
    /// The definition.
    pub def: Definition,
    /// Its embedding.
    pub vector: Vec<f32>,
}

/// Two workspaces' definitions that look like the same work.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DuplicateWork {
    /// The workspace and the index of its definition, for each side. The left
    /// workspace is the lower one.
    pub left: (usize, usize),
    /// See `left`.
    pub right: (usize, usize),
    /// The cosine similarity of the two.
    pub score: f32,
}

/// The definitions that the change made of `edits` newly wrote.
///
/// A definition that still resembles (cosine at or above `threshold`) one the
/// change edited or deleted is that one edited, moved or extracted, so it is not
/// new. Also left out are:
///
/// * `impl` and `mod` blocks, because what is in them is compared itself;
/// * test functions, which look alike when they test different things (helpers in
///   test code are kept);
/// * definitions shorter than [`MIN_WORDS`].
///
/// # Errors
///
/// [`SemError::Extraction`] if the tree-sitter grammar cannot be loaded.
pub fn new_definitions<E: Embedder + ?Sized>(
    embedder: &E,
    edits: &[FileEdit],
    threshold: f32,
) -> Result<Vec<NewDefinition>, SemError> {
    let mut candidates = Vec::new();
    let mut replaced: Vec<(DefinitionKind, Vec<f32>)> = Vec::new();
    for edit in edits {
        let new = edit.new.as_deref().unwrap_or("");
        let new_defs = extract_definitions(new)?;
        let mut kept = vec![false; new_defs.len()];
        for old in &edit.old {
            let old_defs = extract_definitions(old)?;
            for m in match_definitions(&old_defs, &new_defs) {
                match (m.status, m.old, m.new) {
                    (MatchStatus::Unchanged | MatchStatus::Renamed, _, Some(n)) => kept[n] = true,
                    (MatchStatus::Modified | MatchStatus::Deleted, Some(o), _) => {
                        let def = &old_defs[o];
                        if is_compared(def, old) {
                            let vector = embedder.embed(&definition_text(old, def));
                            replaced.push((def.kind, vector));
                        }
                    }
                    _ => {}
                }
            }
        }
        for (def, kept) in new_defs.into_iter().zip(kept) {
            if !kept && is_compared(&def, new) {
                candidates.push(NewDefinition {
                    change: 0,
                    path: edit.path.clone(),
                    vector: embedder.embed(&definition_text(new, &def)),
                    def,
                });
            }
        }
    }
    candidates.retain(|c| {
        !replaced
            .iter()
            .any(|(kind, old)| *kind == c.def.kind && cosine(old, &c.vector) >= threshold)
    });
    Ok(candidates)
}

fn is_compared(def: &Definition, source: &str) -> bool {
    let body = source.get(def.byte_range.clone()).unwrap_or("");
    let words = body
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty());
    !matches!(def.kind, DefinitionKind::Impl | DefinitionKind::Module)
        && !def.is_test
        && words.take(MIN_WORDS).count() == MIN_WORDS
}

/// The pairs of definitions from two different workspaces that look like the
/// same work, most similar first. `workspaces[w]` is what workspace `w` newly
/// wrote ([`new_definitions`]).
///
/// * Only definitions of one kind are compared.
/// * The same text under the same path is one definition that both have, not
///   work done twice: landing both keeps one. It is not compared at all.
/// * For each two workspaces, a definition is in one pair at most, the most
///   similar one, so that a helper with three relatives is reported once.
/// * A pair inside another reported pair is left out.
#[must_use]
pub fn duplicate_work(workspaces: &[Vec<NewDefinition>], threshold: f32) -> Vec<DuplicateWork> {
    let norms: Vec<Vec<f32>> = workspaces
        .iter()
        .map(|defs| defs.iter().map(|d| norm_sq(&d.vector)).collect())
        .collect();
    let mut found = Vec::new();
    for a in 0..workspaces.len() {
        for b in a + 1..workspaces.len() {
            let (mut pairs, others) = (Vec::new(), not_shared(&workspaces[b], &workspaces[a]));
            for (i, x) in not_shared(&workspaces[a], &workspaces[b]) {
                for &(j, y) in &others {
                    if x.def.kind != y.def.kind {
                        continue;
                    }
                    let score = cosine_with_norms(&x.vector, norms[a][i], &y.vector, norms[b][j]);
                    if score >= threshold {
                        pairs.push((i, j, score));
                    }
                }
            }
            pairs.sort_by(|p, q| q.2.total_cmp(&p.2).then((p.0, p.1).cmp(&(q.0, q.1))));
            let (mut used_a, mut used_b) = (HashSet::new(), HashSet::new());
            pairs.retain(|&(i, j, _)| {
                let free = !used_a.contains(&i) && !used_b.contains(&j);
                if free {
                    used_a.insert(i);
                    used_b.insert(j);
                }
                free
            });
            let inside_another = |i: usize, j: usize| {
                pairs.iter().any(|&(oi, oj, _)| {
                    encloses(&workspaces[a][oi], &workspaces[a][i])
                        && encloses(&workspaces[b][oj], &workspaces[b][j])
                })
            };
            found.extend(
                pairs
                    .iter()
                    .filter(|&&(i, j, _)| !inside_another(i, j))
                    .map(|&(i, j, score)| DuplicateWork {
                        left: (a, i),
                        right: (b, j),
                        score,
                    }),
            );
        }
    }
    found.sort_by(|p, q| {
        q.score
            .total_cmp(&p.score)
            .then((p.left, p.right).cmp(&(q.left, q.right)))
    });
    found
}

/// The definitions of `of`, with their indices, that `with` has no copy of.
fn not_shared<'a>(
    of: &'a [NewDefinition],
    with: &[NewDefinition],
) -> Vec<(usize, &'a NewDefinition)> {
    of.iter()
        .enumerate()
        .filter(|(_, x)| !with.iter().any(|y| is_same_definition(x, y)))
        .collect()
}

fn is_same_definition(x: &NewDefinition, y: &NewDefinition) -> bool {
    x.path == y.path && x.def.path == y.def.path && x.def.body_hash == y.def.body_hash
}

fn encloses(outer: &NewDefinition, inner: &NewDefinition) -> bool {
    let (o, i) = (&outer.def.byte_range, &inner.def.byte_range);
    (outer.change, &outer.path) == (inner.change, &inner.path)
        && o != i
        && o.start <= i.start
        && i.end <= o.end
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HashingEmbedder;
    use proptest::prelude::*;

    const THRESHOLD: f32 = 0.85;

    /// A function long enough to compare; `unit` makes it a different one.
    fn load(name: &str, unit: &str) -> String {
        format!(
            "fn {name}(path: &Path) -> Result<Vec<{unit}>, Error> {{\n    \
             let text = std::fs::read_to_string(path)?;\n    \
             let mut out = Vec::new();\n    \
             for line in text.lines() {{\n        out.push({unit}::parse(line)?);\n    }}\n    \
             Ok(out)\n}}\n"
        )
    }

    const SCALE: &str =
        "fn scale(points: &mut [Point], by: f64) {\n    for p in points.iter_mut() \
        {\n        p.x *= by;\n        p.y *= by;\n        p.z *= by;\n        \
        p.norm = (p.x * p.x + p.y * p.y).sqrt();\n    }\n}\n";

    fn edit(path: &str, old: Option<&str>, new: Option<&str>) -> FileEdit {
        FileEdit {
            path: path.to_owned(),
            old: old.map(str::to_owned).into_iter().collect(),
            new: new.map(str::to_owned),
        }
    }

    fn wrote(edits: &[FileEdit]) -> Vec<NewDefinition> {
        new_definitions(&HashingEmbedder::new(IN_FLIGHT_DIM), edits, THRESHOLD).unwrap()
    }

    fn names(defs: &[NewDefinition]) -> Vec<&str> {
        defs.iter().map(|d| d.def.path.as_str()).collect()
    }

    #[test]
    fn only_added_definitions_are_new() {
        let old = format!("{}{}", load("kept", "Line"), load("edited", "Row"));
        let new = format!(
            "{}{}{SCALE}",
            load("kept", "Line"),
            load("edited", "Row").replace("Vec::new()", "Vec::with_capacity(8)")
        );
        assert_eq!(
            names(&wrote(&[edit("a.rs", Some(&old), Some(&new))])),
            ["scale"]
        );
    }

    #[test]
    fn a_rewritten_definition_is_new() {
        let old = load("work", "Line");
        let new = SCALE.replace("scale", "work");
        assert_eq!(
            names(&wrote(&[edit("a.rs", Some(&old), Some(&new))])),
            ["work"]
        );
    }

    #[test]
    fn a_definition_moved_to_another_file_is_not_new() {
        let old = load("read", "Line");
        // Visibility changes on the way, as it does when a module is split.
        let new = format!("pub(crate) {}", load("read", "Line"));
        let edits = [
            edit("lib.rs", Some(&old), Some("mod read;\n")),
            edit("read.rs", None, Some(&new)),
        ];
        assert!(wrote(&edits).is_empty());
        let gone = [
            edit("lib.rs", Some(&old), None),
            edit("read.rs", None, Some(&new)),
        ];
        assert!(wrote(&gone).is_empty());
    }

    #[test]
    fn every_version_a_change_builds_on_counts() {
        let built_on = load("read", "Line");
        let new = format!("{built_on}{SCALE}");
        let mut e = edit("a.rs", Some("// empty\n"), Some(&new));
        assert_eq!(names(&wrote(std::slice::from_ref(&e))), ["read", "scale"]);
        e.old.push(built_on);
        assert_eq!(names(&wrote(&[e])), ["scale"]);
    }

    #[test]
    fn blocks_tests_and_short_definitions_are_left_out() {
        let new = format!(
            "impl Reader {{\n{}\nfn short() -> u8 {{ 1 }}\n}}\n\
             mod tests {{\n{}\n#[test]\n{SCALE}\n}}\n",
            load("read", "Line"),
            load("helper", "Row"),
        );
        assert_eq!(
            names(&wrote(&[edit("a.rs", None, Some(&new))])),
            ["Reader::read", "tests::helper"]
        );
    }

    #[test]
    fn the_same_job_under_another_name_is_flagged() {
        let a = wrote(&[edit("a.rs", None, Some(&load("read_lines", "Line")))]);
        let b = wrote(&[edit(
            "b.rs",
            None,
            Some(&format!("{SCALE}{}", load("lines_of", "Line"))),
        )]);
        let found = duplicate_work(&[a, b], THRESHOLD);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].left, found[0].right), ((0, 0), (1, 1)));
    }

    #[test]
    fn a_shared_copy_is_not_a_duplicate_but_a_variant_of_it_is() {
        let text = load("read", "Line");
        let ours = wrote(&[edit("a.rs", None, Some(&text))]);
        assert!(duplicate_work(&[ours.clone(), ours.clone()], THRESHOLD).is_empty());
        // Nor is the shared one matched with something else the other wrote.
        let mut more = ours.clone();
        more.extend(wrote(&[edit("c.rs", None, Some(&load("read", "Lines")))]));
        assert!(duplicate_work(&[ours.clone(), more], THRESHOLD).is_empty());
        let elsewhere = wrote(&[edit("b.rs", None, Some(&text))]);
        assert_eq!(
            duplicate_work(&[ours.clone(), elsewhere], THRESHOLD).len(),
            1
        );
        let varied = wrote(&[edit("a.rs", None, Some(&text.replace("out", "lines")))]);
        assert_eq!(duplicate_work(&[ours, varied], THRESHOLD).len(), 1);
    }

    #[test]
    fn a_definition_is_reported_with_its_closest_match_only() {
        let a = wrote(&[edit("a.rs", None, Some(&load("read", "Line")))]);
        let b = wrote(&[
            edit("b.rs", None, Some(&load("read", "Lines"))),
            edit("c.rs", None, Some(&load("read", "Line"))),
        ]);
        let found = duplicate_work(&[a, b], THRESHOLD);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].right, (1, 1));
    }

    #[test]
    fn a_pair_inside_a_reported_pair_is_left_out() {
        let nested = |outer: &str| {
            let inner = load("inner", "Line");
            format!("fn {outer}(path: &Path) {{\n{inner}\n    inner(path).unwrap();\n}}\n")
        };
        let a = wrote(&[edit("a.rs", None, Some(&nested("first")))]);
        let b = wrote(&[edit("b.rs", None, Some(&nested("second")))]);
        assert_eq!((a.len(), b.len()), (2, 2));
        let found = duplicate_work(&[a, b], THRESHOLD);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].left, found[0].right), ((0, 0), (1, 0)));
    }

    #[test]
    fn ranges_from_two_changes_of_a_stack_are_not_nested() {
        // The lower change wrote the reader at the top of the file, and the upper
        // one put a longer function in front of it.
        let stack = |reader: &str, scale: &str| {
            let lower = load(reader, "Line");
            let upper = format!("{}{lower}", SCALE.repeat(2).replacen("scale", scale, 1));
            let mut defs = wrote(&[edit("a.rs", None, Some(&lower))]);
            let mut top = wrote(&[edit("a.rs", Some(&lower), Some(&upper))]);
            top.truncate(1);
            top[0].def.byte_range.end = upper.len();
            top[0].change = 1;
            defs.append(&mut top);
            defs
        };
        let found = duplicate_work(&[stack("read", "grow"), stack("load", "zoom")], THRESHOLD);
        assert_eq!(found.len(), 2, "{found:?}");
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// Whatever the workspaces wrote: no pair is within one workspace, no
        /// pair is a definition and its own copy, each definition is in one pair
        /// at most per two workspaces, and the order is by score.
        #[test]
        fn flags_are_between_workspaces_and_one_to_one(
            written in prop::collection::vec(
                prop::collection::vec((0usize..3, 0usize..3, 0usize..3), 0..5), 0..4),
        ) {
            let workspaces: Vec<_> = written
                .iter()
                .map(|defs| {
                    let edits: Vec<_> = defs
                        .iter()
                        .map(|(file, name, unit)| {
                            let unit = ["Line", "Lines", "Row"][*unit];
                            let name = ["read", "load", "parse"][*name];
                            edit(["a.rs", "b.rs", "c.rs"][*file], None, Some(&load(name, unit)))
                        })
                        .collect();
                    wrote(&edits)
                })
                .collect();
            let found = duplicate_work(&workspaces, THRESHOLD);
            let mut seen = HashSet::new();
            for d in &found {
                prop_assert!(d.left.0 < d.right.0 && d.score >= THRESHOLD);
                prop_assert!(seen.insert((d.left, d.right.0)) && seen.insert((d.right, d.left.0)));
                let (x, y) =
                    (&workspaces[d.left.0][d.left.1], &workspaces[d.right.0][d.right.1]);
                prop_assert!(!is_same_definition(x, y));
            }
            prop_assert!(found.windows(2).all(|w| w[0].score >= w[1].score));
        }

        /// A change compared with an unchanged tree has written nothing.
        #[test]
        fn an_unedited_file_has_no_new_definitions(units in prop::collection::vec("[A-Z][a-z]{2,6}", 0..5)) {
            let text: String = units.iter().map(|u| load(&u.to_lowercase(), u)).collect();
            prop_assert!(wrote(&[edit("a.rs", Some(&text), Some(&text))]).is_empty());
        }
    }
}
