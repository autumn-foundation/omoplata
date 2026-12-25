//! Three-way merges of files that may carry conflicts as values.
//!
//! The drivers and the kernel's gate work on text. [`merge_terms`] is the only
//! way conflict values pass through them, and it keeps two promises a text
//! merge alone cannot make:
//!
//! * text that looks like a conflict marker never becomes a conflict, because
//!   it is escaped before any driver sees it;
//! * a carried value is never torn. Only the Rust driver, which treats a value
//!   as part of the definition holding it, is shown a value's interior. Every
//!   other merge sees a value as one indivisible line.
//!
//! The gate checks the escaped texts. Escaping is one-to-one on lines, so what
//! the kernel certifies about them holds for the files they stand for.

use omoplata_algebra::{merge3, same_lines, ConflictTerm, Doc, FileLine, FileTerm};

use crate::gate::{admitted_merge, gate, GatedMerge, Verdict};
use crate::{has_extension, DriverError, LineDriver, MergeDriver, MergeInput};

/// A gated merge of files with conflict values.
#[derive(Debug, Clone)]
pub struct TermMerge {
    /// The merged file.
    pub merged: FileTerm,
    /// How many conflicts this merge produced. Values that rode through from
    /// the inputs are in `merged` but not counted here.
    pub fresh: usize,
    /// The driver that made the proposal.
    pub proposer: &'static str,
    /// What the kernel's gate decided about it.
    pub verdict: Verdict,
}

/// Merge `left` and `right` over `base` with the driver for `path`, through
/// the kernel's admission gate.
///
/// # Errors
///
/// Propagates a [`DriverError`] from the driver.
pub fn merge_terms(
    path: &str,
    base: &FileTerm,
    left: &FileTerm,
    right: &FileTerm,
) -> Result<TermMerge, DriverError> {
    let sides = [base, left, right];
    let carrying = sides.iter().any(|s| s.is_conflicted());
    if !carrying || has_extension(path, "rs") {
        let texts = sides.map(FileTerm::to_exchange);
        let gated = admitted_merge(&input(path, &texts))?;
        // With values present, only the structural driver's own output is
        // known to have kept them whole.
        if !carrying || gated.output.driver == "rust-structural" {
            if let Ok(merged) = FileTerm::from_exchange(&gated.output.merged) {
                return Ok(finish(merged, gated, &sides, &[]));
            }
        }
    }

    let mut table = Vec::new();
    let texts = sides.map(|s| s.to_tokens(&mut table));
    let line_input = input(path, &texts);
    let gated = gate(&line_input, LineDriver::new().merge(&line_input)?);
    let merged =
        FileTerm::from_tokens(&gated.output.merged, &table).map_err(DriverError::Output)?;
    Ok(finish(merged, gated, &sides, &table))
}

/// How many conflicts a plain three-way line merge of these files has: what git
/// would stop at. A carried value counts as one line, whole.
#[must_use]
pub fn line_conflicts(base: &FileTerm, left: &FileTerm, right: &FileTerm) -> usize {
    let mut table = Vec::new();
    let [base, left, right] =
        [base, left, right].map(|side| Doc::from_str(&side.to_tokens(&mut table)));
    merge3(&base, &left, &right).conflicts.len()
}

fn input<'a>(path: &'a str, [base, left, right]: &'a [String; 3]) -> MergeInput<'a> {
    MergeInput {
        base,
        left,
        right,
        path,
    }
}

/// Assemble the result, giving each conflict in `merged` its base: a carried
/// one's from the side it came from, a fresh one's from the driver.
fn finish(
    mut merged: FileTerm,
    gated: GatedMerge,
    sides: &[&FileTerm; 3],
    table: &[ConflictTerm],
) -> TermMerge {
    let carried: Vec<&ConflictTerm> = sides.iter().flat_map(|s| s.conflicts()).collect();
    merged.adopt_bases(&carried);
    let fresh: Vec<ConflictTerm> = gated
        .output
        .conflicts
        .iter()
        .filter_map(|c| {
            Some(ConflictTerm {
                base: Some(side_lines(&c.base, table)?),
                left: side_lines(&c.left, table)?,
                right: side_lines(&c.right, table)?,
            })
        })
        .collect();
    let placed: Vec<ConflictTerm> = merged
        .conflicts()
        .filter(|c| c.base.is_none())
        .filter_map(|c| {
            let source = fresh.iter().find(|f| {
                same_lines(&bare(&f.left), &bare(&c.left))
                    && same_lines(&bare(&f.right), &bare(&c.right))
            })?;
            let mut base = source.base.clone()?;
            if let (Some(FileLine::Text(first)), Some(indent)) = (base.first_mut(), indent_of(c)) {
                if !first.starts_with(char::is_whitespace) {
                    first.insert_str(0, indent);
                }
            }
            Some(ConflictTerm {
                base: Some(base),
                ..c.clone()
            })
        })
        .collect();
    merged.adopt_bases(&placed.iter().collect::<Vec<_>>());
    // A fresh base may hold carried conflicts of its own.
    merged.adopt_bases(&carried);
    TermMerge {
        fresh: gated.output.conflicts.len(),
        merged,
        proposer: gated.proposer,
        verdict: gated.verdict,
    }
}

/// One side of a driver's structured conflict, read back from its lines.
fn side_lines(side: &[String], table: &[ConflictTerm]) -> Option<Vec<FileLine>> {
    if side.is_empty() {
        return Some(Vec::new());
    }
    FileTerm::from_tokens(&side.join("\n"), table)
        .ok()
        .map(|f| f.lines().to_vec())
}

/// The leading whitespace of a conflict's first line of text.
fn indent_of(c: &ConflictTerm) -> Option<&str> {
    c.left.first().or(c.right.first()).and_then(|l| match l {
        FileLine::Text(t) => Some(&t[..t.len() - t.trim_start().len()]),
        FileLine::Conflict(_) => None,
    })
}

/// A side as the structural driver's rendering and its [`Conflict`] agree on
/// it: the driver cuts a definition's indentation off its first line, and
/// before ADR-0039 it rendered a deleted definition as one blank line, which
/// stored values can still hold.
///
/// [`Conflict`]: omoplata_algebra::Conflict
fn bare(side: &[FileLine]) -> Vec<FileLine> {
    let mut out = side.to_vec();
    if let Some(FileLine::Text(first)) = out.first_mut() {
        *first = first.trim_start().to_owned();
    }
    if out == [FileLine::Text(String::new())] {
        out.clear();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn t(text: &str) -> FileTerm {
        FileTerm::from_text(text)
    }

    fn lines(text: &str) -> Vec<FileLine> {
        t(text).lines().to_vec()
    }

    fn merge(path: &str, base: &FileTerm, left: &FileTerm, right: &FileTerm) -> TermMerge {
        merge_terms(path, base, left, right).unwrap()
    }

    const FIXTURE: &str = "const F: &str = \"\\
<<<<<<< left
a
=======
b
>>>>>>> right
\";
";

    #[test]
    fn marker_text_on_every_side_merges_without_a_conflict() {
        for path in ["lib.rs", "notes.md", "data.txt"] {
            let base = t(&format!("{FIXTURE}\nfn a() {{}}\n\nfn b() {{}}\n"));
            let left = t(&base.render().replace("fn a() {}", "fn a() { 1; }"));
            let right = t(&base.render().replace("fn b() {}", "fn b() { 2; }"));
            let out = merge(path, &base, &left, &right);
            assert_eq!(out.fresh, 0, "{path}");
            assert!(!out.merged.is_conflicted(), "{path}");
            let text = out.merged.render();
            assert!(text.starts_with(FIXTURE), "{path}: {text}");
            assert!(text.contains("1;") && text.contains("2;"), "{path}");
        }
    }

    #[test]
    fn line_conflicts_tell_what_only_a_structural_merge_can_do() {
        let base = t("fn a() {}\n");
        let left = t("fn a() {}\n\nfn b() {}\n");
        let right = t("fn a() {}\n\nfn c() {}\n");
        assert_eq!(line_conflicts(&base, &left, &right), 1);
        assert_eq!(merge("lib.rs", &base, &left, &right).fresh, 0);
        assert_eq!(line_conflicts(&base, &left, &base), 0);
        let carried = merge("n.txt", &t("x\n"), &t("L\n"), &t("R\n")).merged;
        assert_eq!(line_conflicts(&carried, &carried, &carried), 0);
    }

    #[test]
    fn a_real_conflict_is_a_value_with_its_base() {
        let out = merge("n.txt", &t("a\nb\nc\n"), &t("a\nL\nc\n"), &t("a\nR\nc\n"));
        assert_eq!(out.fresh, 1);
        let c = out.merged.conflicts().next().unwrap();
        assert_eq!(c.base, Some(lines("b")));
        assert_eq!((&c.left, &c.right), (&lines("L"), &lines("R")));
    }

    #[test]
    fn a_conflict_over_marker_text_keeps_that_text() {
        let base = t("=======\n");
        let out = merge("n.txt", &base, &t("<<<<<<< left\n"), &t(">>>>>>> right\n"));
        let c = out.merged.conflicts().next().unwrap();
        assert_eq!(c.left, lines("<<<<<<< left"));
        assert_eq!(c.right, lines(">>>>>>> right"));
        assert_eq!(c.base, Some(lines("=======")));
    }

    #[test]
    fn a_method_conflict_knows_its_base_and_indentation() {
        let src = |v: u8| {
            t(&format!(
                "impl Q {{\n    fn n(&self) -> u8 {{ {v} }}\n\n    fn m(&self) {{}}\n}}\n"
            ))
        };
        let out = merge("q.rs", &src(0), &src(1), &src(2));
        assert_eq!(out.fresh, 1);
        let c = out.merged.conflicts().next().unwrap();
        let taken = |side: &Vec<FileLine>| out.merged.replace_conflict(0, side.clone()).unwrap();
        assert_eq!(taken(&c.left), src(1));
        assert_eq!(taken(&c.right), src(2));
        assert_eq!(taken(c.base.as_ref().unwrap()), src(0));
    }

    #[test]
    fn a_carried_value_inside_a_fresh_conflict_keeps_its_base() {
        for path in ["n.txt", "lib.rs"] {
            let body = |n: u8| t(&format!("fn a() {{\n    {n};\n}}\n"));
            let carried = merge(path, &body(0), &body(1), &body(2)).merged;
            assert!(carried.conflicts().all(|c| c.base.is_some()), "{path}");
            let around = |text: &str| {
                let mut all = lines(text);
                all.pop();
                all.extend(carried.lines().iter().cloned());
                FileTerm::from_lines(all)
            };
            let out = merge(
                path,
                &around("// x\n"),
                &around("// left\n"),
                &around("// right\n"),
            );
            assert!(out.fresh > 0, "{path}");
            let mut seen = Vec::new();
            bases(out.merged.lines(), &mut seen);
            assert!(seen.len() > 1, "{path}: {:?}", out.merged);
            assert!(seen.iter().all(|has| *has), "{path}: {:?}", out.merged);
        }
    }

    /// Whether each conflict in `lines`, at any depth, has a base.
    fn bases(lines: &[FileLine], out: &mut Vec<bool>) {
        for line in lines {
            if let FileLine::Conflict(c) = line {
                out.push(c.base.is_some());
                bases(&c.left, out);
                bases(&c.right, out);
                bases(c.base.as_deref().unwrap_or_default(), out);
            }
        }
    }

    #[test]
    fn a_carried_value_rides_through_an_edit_elsewhere() {
        for path in ["n.txt", "lib.rs"] {
            let conflicted = merge(
                path,
                &t("fn a() { 0; }\n\nfn b() {}\n"),
                &t("fn a() { 1; }\n\nfn b() {}\n"),
                &t("fn a() { 2; }\n\nfn b() {}\n"),
            )
            .merged;
            assert!(conflicted.is_conflicted());
            let edit = |n: u8| {
                conflicted
                    .reread(
                        &conflicted
                            .render()
                            .replace("fn b() {}", &format!("fn b() {{ {n}; }}")),
                    )
                    .unwrap()
            };
            let resolved = conflicted
                .replace_conflict(0, lines("fn a() { 3; }"))
                .unwrap();
            // Against an edit of `b`, the value stays, with its base.
            let out = merge(path, &conflicted, &edit(7), &conflicted);
            assert_eq!(out.fresh, 0, "{path}");
            assert_eq!(out.merged, edit(7), "{path}");
            // Resolving it on one side and editing `b` on the other combine.
            let out = merge(path, &conflicted, &edit(7), &resolved);
            assert_eq!(out.fresh, 0, "{path}");
            assert_eq!(
                out.merged.render(),
                "fn a() { 3; }\n\nfn b() { 7; }\n",
                "{path}"
            );
        }
    }

    #[test]
    fn two_resolutions_of_one_value_conflict_and_keep_it_as_the_base() {
        let v = merge("n.txt", &t("x\n"), &t("L\n"), &t("R\n")).merged;
        let a = v.replace_conflict(0, lines("A")).unwrap();
        let b = v.replace_conflict(0, lines("B")).unwrap();
        let out = merge("n.txt", &v, &a, &b);
        let c = out.merged.conflicts().next().unwrap();
        assert_eq!((&c.left, &c.right), (&lines("A"), &lines("B")));
        let base = c.base.as_ref().unwrap();
        assert!(matches!(&base[..], [FileLine::Conflict(old)] if old.left == lines("L")));
    }

    fn doc() -> impl Strategy<Value = String> {
        prop::collection::vec(
            prop_oneof![
                "[a-d]",
                Just("<<<<<<< left".to_owned()),
                Just("=======".to_owned()),
                Just(">>>>>>> right".to_owned()),
                Just("\u{E001}0".to_owned()),
            ],
            1..8,
        )
        .prop_map(|v| v.join("\n"))
    }

    proptest! {
        /// V2: a merge reports a conflict exactly when its result holds one,
        /// however much marker text the inputs contain.
        #[test]
        fn text_merges_carry_only_fresh_conflicts(b in doc(), l in doc(), r in doc()) {
            let out = merge("n.txt", &t(&b), &t(&l), &t(&r));
            prop_assert_eq!(out.merged.conflicts().count(), out.fresh);
            let plain = omoplata_algebra::merge3(
                &omoplata_algebra::Doc::from_str(&b),
                &omoplata_algebra::Doc::from_str(&l),
                &omoplata_algebra::Doc::from_str(&r),
            );
            prop_assert_eq!(plain.conflicts.len(), out.fresh);
        }

        /// V4: a value in the result is one of the inputs' or was made by this
        /// merge. None is torn or altered.
        #[test]
        fn carried_values_stay_whole(b in doc(), l in doc(), r in doc(), e in doc()) {
            let v = merge("n.txt", &t(&b), &t(&l), &t(&r)).merged;
            let edited = FileTerm::from_lines(
                v.lines().iter().cloned().chain(lines(&e)).collect(),
            );
            let out = merge("n.txt", &v, &edited, &v);
            prop_assert_eq!(out.fresh, 0);
            prop_assert_eq!(out.merged, edited);
        }
    }
}
