//! Listing and resolving carried conflict values (§5.4, issue #33, ADR-0011).
//!
//! A carried conflict is a [`ConflictTerm`](omoplata_algebra::ConflictTerm)
//! among a file's lines. Resolving it means replacing exactly that entry with a
//! chosen resolution and leaving every other line of the file alone.
//!
//! [`resolve_value`] is the executable twin of the Verus model in
//! `verus/omoplata_resolve_model.rs`, which proves the splice's invariants:
//!
//! * **R1 locality** — text before the value is unchanged; text after it is
//!   unchanged, only shifted.
//! * **R2 exactly one value removed** — other values in the file survive. (A
//!   side that itself holds a nested conflict brings that conflict to the
//!   surface when taken.)
//! * **R3 a side is a resolution** — taking the left or right side satisfies R2.
//! * **R4 no accidental deletion** — an empty resolution is refused unless the
//!   caller explicitly allows deleting the value outright.
//!
//! The unit tests below check R1-R4 on concrete documents, including the two
//! value shapes the pilot observed: whole-definition blocks and line-granular
//! blocks.

use omoplata_algebra::term::render_side;
use omoplata_algebra::{FileLine, FileTerm};

use crate::has_extension;
use crate::rust::{conflict_values, scan_marker_blocks, ConflictValue};

/// Which side of a two-sided marker block to keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// The block's first (`<<<<<<<`) side. In a reconciled queue head this is
    /// the landed mainline (*onto*).
    Left,
    /// The block's second (`>>>>>>>`) side. In a reconciled queue head this is
    /// the incoming change (*mine*).
    Right,
}

/// How to resolve one carried conflict value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// Keep one side's lines verbatim.
    Take(Side),
    /// Replace the whole block with these lines (a hand edit).
    Replace(Vec<String>),
}

/// Why a resolution could not be applied.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResolveError {
    /// The requested value index does not exist.
    #[error("no conflict value #{index} (the file carries {count})")]
    NoSuchValue {
        /// The 0-based index that was requested.
        index: usize,
        /// How many values the file actually carries.
        count: usize,
    },
    /// The resolution would delete the value outright (both sides gone) and
    /// the caller did not allow that (R4).
    #[error(
        "the resolution is empty and would delete both sides of the value; \
         pass an explicit allow-delete to really remove it"
    )]
    EmptyResolution,
    /// The replacement text contains conflict marker lines and the caller did
    /// not say they are meant as text. They could not become a conflict, but
    /// they usually mean a hand edit was left unfinished.
    #[error(
        "the replacement still contains conflict marker lines; \
         pass an explicit allow-markers if they are part of the file"
    )]
    MarkersInReplacement,
}

/// The length of the markers values are shown with, whatever the file's own
/// text made the working copy use, so a value reads the same everywhere.
const SHOWN_MARKER_LEN: usize = 7;

/// List the conflicts `file` carries, in order, each with the lines it spans in
/// the file's working-copy text and, in a Rust file, the definition around it.
#[must_use]
pub fn term_values(path: &str, file: &FileTerm) -> Vec<ConflictValue> {
    // The file with every conflict replaced by its left side, so it parses, and
    // where in it each conflict's side landed.
    let mut sanitized = String::new();
    let mut spans = Vec::new();
    let mut values = Vec::new();
    let marker_len = file.marker_len();
    let mut line_no = 1;
    for (i, line) in file.lines().iter().enumerate() {
        if i > 0 {
            sanitized.push('\n');
        }
        match line {
            FileLine::Text(t) => {
                sanitized.push_str(t);
                line_no += 1;
            }
            FileLine::Conflict(c) => {
                let height = render_side(std::slice::from_ref(line), marker_len).len();
                let start = sanitized.len();
                push_left(&c.left, &mut sanitized);
                let side = &sanitized[start..];
                let indent = side.len() - side.trim_start().len();
                spans.push(start + indent..sanitized.len());
                values.push(ConflictValue {
                    definition: None,
                    line: line_no,
                    end_line: line_no + height - 1,
                    left: render_side(&c.left, SHOWN_MARKER_LEN),
                    right: render_side(&c.right, SHOWN_MARKER_LEN),
                });
                line_no += height;
            }
        }
    }
    if !values.is_empty() && has_extension(path, "rs") {
        if let Ok(defs) = omoplata_identity::extract_definitions(&sanitized) {
            for (value, span) in values.iter_mut().zip(&spans) {
                value.definition = defs
                    .iter()
                    .filter(|d| d.byte_range.start <= span.start && span.end <= d.byte_range.end)
                    .max_by_key(|d| d.byte_range.start)
                    .map(|d| d.path.clone());
            }
        }
    }
    values
}

/// Append a side's text, taking the left side of any conflict nested in it.
fn push_left(side: &[FileLine], out: &mut String) {
    for (i, line) in side.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        match line {
            FileLine::Text(t) => out.push_str(t),
            FileLine::Conflict(c) => push_left(&c.left, out),
        }
    }
}

/// List the marker blocks in `text`, choosing the scanner by `path`.
///
/// For text with no record behind it, such as a file outside any repository:
/// whether a block is a conflict or an example of one cannot be known, so this
/// reports what the text looks like. Repository content is listed with
/// [`term_values`].
///
/// Rust files (`.rs`) are scanned with definition pinning
/// ([`conflict_values`]); every other file is scanned for marker blocks with no
/// definition (`definition: None`), so a line-driver conflict in a `.txt` or
/// `.toml` is still reported. Returns `None` for malformed marker structure.
#[must_use]
pub fn carried_values(path: &str, text: &str) -> Option<Vec<ConflictValue>> {
    if std::path::Path::new(path)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("rs"))
    {
        if let Some(values) = conflict_values(text) {
            return Some(values);
        }
        // A Rust file whose sanitized text no longer parses still carries its
        // marker blocks: fall through to the plain scan rather than hiding them.
    }
    let blocks = scan_marker_blocks(text)?;
    Some(
        blocks
            .into_iter()
            .map(|(bstart, _, block)| {
                let line = text[..bstart].matches('\n').count() + 1;
                ConflictValue {
                    definition: None,
                    line,
                    end_line: line + block.original.matches('\n').count(),
                    left: block.left,
                    right: block.right,
                }
            })
            .collect(),
    )
}

/// The source text of the definition `def_path` (qualified, e.g. `Q::len`)
/// in the Rust `source`, or `None` when it is absent or `source` does not
/// parse. Used to show a carried value's *base* version (issue #33).
#[must_use]
pub fn definition_text(source: &str, def_path: &str) -> Option<String> {
    let defs = omoplata_identity::extract_definitions(source).ok()?;
    let def = defs.iter().find(|d| d.path == def_path)?;
    source.get(def.byte_range.clone()).map(str::to_owned)
}

/// Whether `line` is a conflict marker line (any label, leading whitespace
/// allowed), matching the recognition rules of the marker scanner.
fn is_marker_line(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("<<<<<<<") || t.starts_with(">>>>>>>") || t == "======="
}

/// How strictly [`resolve_value`] reads a resolution.
#[derive(Debug, Clone, Copy, Default)]
pub struct Allow {
    /// Accept a resolution without lines, deleting the value outright (R4).
    pub empty: bool,
    /// Accept marker-like lines in a hand edit; they are recorded as text.
    pub markers: bool,
}

/// Replace the `index`-th (0-based, in file order) conflict of `file` with
/// `resolution`, returning the new file.
///
/// Only that entry changes; every other line, and every other conflict, is
/// preserved (R1, R2). A resolution without lines is refused unless allowed
/// (R4), and then leaves no blank line behind.
///
/// # Errors
///
/// [`ResolveError::NoSuchValue`] for an out-of-range index,
/// [`ResolveError::EmptyResolution`] for a refused empty resolution, and
/// [`ResolveError::MarkersInReplacement`] when a hand edit still contains
/// marker lines and `allow` does not accept them.
pub fn resolve_value(
    file: &FileTerm,
    index: usize,
    resolution: &Resolution,
    allow: Allow,
) -> Result<FileTerm, ResolveError> {
    let missing = || ResolveError::NoSuchValue {
        index,
        count: file.conflicts().count(),
    };
    let value = file.conflicts().nth(index).ok_or_else(missing)?;
    let lines: Vec<FileLine> = match resolution {
        Resolution::Take(Side::Left) => value.left.clone(),
        Resolution::Take(Side::Right) => value.right.clone(),
        Resolution::Replace(lines) => {
            if !allow.markers && lines.iter().any(|l| is_marker_line(l)) {
                return Err(ResolveError::MarkersInReplacement);
            }
            lines.iter().cloned().map(FileLine::Text).collect()
        }
    };
    if lines.is_empty() && !allow.empty {
        return Err(ResolveError::EmptyResolution);
    }
    file.replace_conflict(index, lines).ok_or_else(missing)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Resolve in a document written with ordinary markers.
    fn resolve_value(
        text: &str,
        index: usize,
        resolution: &Resolution,
        empty: bool,
    ) -> Result<String, ResolveError> {
        let markers = false;
        let file = FileTerm::from_exchange(text).unwrap();
        super::resolve_value(&file, index, resolution, Allow { empty, markers }).map(|f| f.render())
    }

    /// A whole-definition value (the shape `reconcile` produces for a top-level
    /// function), plus an untouched neighbour.
    const WHOLE: &str = "\
<<<<<<< left
pub fn greeting() -> &'static str { \"hello from w1\" }
=======
pub fn greeting() -> &'static str { \"hello from w2\" }
>>>>>>> right
pub fn other() -> u32 { 1 }
";

    /// A line-granular value inside a function body, between two other lines.
    const GRANULAR: &str = "\
fn foo() -> i32 {
    let a = 1;
<<<<<<< left
    a + 111
=======
    a + 999
>>>>>>> right
}
";

    /// Two values in one file.
    const TWO: &str = "\
<<<<<<< left
fn a() {}
=======
fn a() { () }
>>>>>>> right
fn mid() {}
<<<<<<< left
fn b() -> u8 { 1 }
=======
fn b() -> u8 { 2 }
>>>>>>> right
";

    #[test]
    fn take_left_and_right_whole_definition() {
        let left = resolve_value(WHOLE, 0, &Resolution::Take(Side::Left), false).unwrap();
        assert_eq!(
            left,
            "pub fn greeting() -> &'static str { \"hello from w1\" }\npub fn other() -> u32 { 1 }\n"
        );
        let right = resolve_value(WHOLE, 0, &Resolution::Take(Side::Right), false).unwrap();
        assert!(right.contains("hello from w2"));
        assert!(!right.contains("hello from w1"));
        assert_eq!(carried_values("lib.rs", &right).unwrap().len(), 0);
    }

    #[test]
    fn take_side_line_granular_keeps_surroundings() {
        let out = resolve_value(GRANULAR, 0, &Resolution::Take(Side::Right), false).unwrap();
        assert_eq!(out, "fn foo() -> i32 {\n    let a = 1;\n    a + 999\n}\n");
    }

    #[test]
    fn r1_r2_resolving_one_value_leaves_the_other_byte_identical() {
        let out = resolve_value(TWO, 1, &Resolution::Take(Side::Left), false).unwrap();
        // The first value and the text between survive verbatim (R1 prefix).
        let first_block_end = TWO.find("fn mid() {}\n").unwrap() + "fn mid() {}\n".len();
        assert_eq!(&out[..first_block_end], &TWO[..first_block_end]);
        // Exactly one value is gone (R2).
        assert_eq!(carried_values("lib.rs", &out).unwrap().len(), 1);
        assert!(out.ends_with("fn b() -> u8 { 1 }\n"));
    }

    #[test]
    fn hand_edit_replaces_only_the_block() {
        let edit = vec!["pub fn greeting() -> &'static str { \"hello from both\" }".to_owned()];
        let out = resolve_value(WHOLE, 0, &Resolution::Replace(edit), false).unwrap();
        assert_eq!(
            out,
            "pub fn greeting() -> &'static str { \"hello from both\" }\npub fn other() -> u32 { 1 }\n"
        );
    }

    #[test]
    fn r4_empty_resolution_is_refused_unless_allowed() {
        let err = resolve_value(WHOLE, 0, &Resolution::Replace(vec![]), false).unwrap_err();
        assert_eq!(err, ResolveError::EmptyResolution);
        let out = resolve_value(WHOLE, 0, &Resolution::Replace(vec![]), true).unwrap();
        assert_eq!(out, "pub fn other() -> u32 { 1 }\n");
    }

    #[test]
    fn r4_taking_an_empty_side_is_also_guarded() {
        let src = "<<<<<<< left\nfn gone() {}\n=======\n>>>>>>> right\nfn keep() {}\n";
        assert_eq!(
            resolve_value(src, 0, &Resolution::Take(Side::Right), false).unwrap_err(),
            ResolveError::EmptyResolution
        );
        assert_eq!(
            resolve_value(src, 0, &Resolution::Take(Side::Right), true).unwrap(),
            "fn keep() {}\n"
        );
    }

    #[test]
    fn replacement_with_markers_is_refused() {
        let edit = vec!["<<<<<<< oops".to_owned(), "x".to_owned()];
        assert_eq!(
            resolve_value(WHOLE, 0, &Resolution::Replace(edit), false).unwrap_err(),
            ResolveError::MarkersInReplacement
        );
    }

    #[test]
    fn replacement_with_markers_is_recorded_as_text_when_allowed() {
        let file = FileTerm::from_exchange(WHOLE).unwrap();
        let edit: Vec<String> = GRANULAR.lines().map(str::to_owned).collect();
        let allow = Allow {
            markers: true,
            ..Allow::default()
        };
        let out = super::resolve_value(&file, 0, &Resolution::Replace(edit), allow).unwrap();
        assert!(!out.is_conflicted());
        assert!(out.render().starts_with(GRANULAR));
    }

    #[test]
    fn term_values_agree_with_the_scan_of_what_they_render_to() {
        for (path, text) in [
            ("a.rs", WHOLE),
            ("a.rs", GRANULAR),
            ("a.rs", TWO),
            ("a.txt", TWO),
        ] {
            let file = FileTerm::from_exchange(text).unwrap();
            assert_eq!(
                term_values(path, &file),
                carried_values(path, text).unwrap()
            );
        }
        assert!(term_values("a.rs", &FileTerm::from_text(TWO)).is_empty());
    }

    #[test]
    fn a_method_conflict_is_pinned_to_the_method() {
        let text = "impl Q {\n    fn a() {}\n    <<<<<<< left\nfn n() -> u8 { 1 }\n=======\n\
                    fn n() -> u8 { 2 }\n>>>>>>> right\n}\n";
        let file = FileTerm::from_exchange(text).unwrap();
        let values = term_values("q.rs", &file);
        assert_eq!(values[0].definition.as_deref(), Some("Q::n"));
        assert_eq!((values[0].line, values[0].end_line), (3, 7));
        assert_eq!(values[0].left, ["    fn n() -> u8 { 1 }"]);
    }

    #[test]
    fn out_of_range_is_an_error() {
        assert_eq!(
            resolve_value(WHOLE, 3, &Resolution::Take(Side::Left), false).unwrap_err(),
            ResolveError::NoSuchValue { index: 3, count: 1 }
        );
    }

    #[test]
    fn block_at_end_of_file_without_trailing_newline() {
        let src = "fn keep() {}\n<<<<<<< left\nfn a() {}\n=======\nfn b() {}\n>>>>>>> right";
        let out = resolve_value(src, 0, &Resolution::Take(Side::Right), false).unwrap();
        assert_eq!(out, "fn keep() {}\nfn b() {}");
    }

    #[test]
    fn definition_text_finds_qualified_members() {
        let src = "struct Q;\nimpl Q {\n    fn len(&self) -> usize {\n        0\n    }\n}\nfn free() {}\n";
        assert_eq!(
            definition_text(src, "free").as_deref(),
            Some("fn free() {}")
        );
        let len = definition_text(src, "Q::len").unwrap();
        assert!(len.starts_with("fn len(&self)"), "{len}");
        assert_eq!(definition_text(src, "missing"), None);
    }

    #[test]
    fn carried_values_pins_rust_and_scans_other_files() {
        let rs = carried_values("src/lib.rs", WHOLE).unwrap();
        assert_eq!(rs.len(), 1);
        assert_eq!(rs[0].definition.as_deref(), Some("greeting"));
        assert_eq!((rs[0].line, rs[0].end_line), (1, 5));

        let txt = "a\n<<<<<<< left\nb\n=======\nc\n>>>>>>> right\nd\n";
        let vals = carried_values("notes.txt", txt).unwrap();
        assert_eq!(vals.len(), 1);
        assert_eq!(vals[0].definition, None);
        assert_eq!((vals[0].line, vals[0].end_line), (2, 6));
        assert!(carried_values("notes.txt", "x\n=======\n").is_none());
    }

    mod props {
        use super::*;
        use proptest::prelude::*;

        /// A plain (marker-free) line.
        fn plain() -> impl Strategy<Value = String> {
            "[a-z ]{0,6}".prop_map(|l| format!("x{l}"))
        }

        /// A document of plain segments interleaved with `k >= 1` value blocks.
        fn doc() -> impl Strategy<Value = (String, usize)> {
            let block = (
                prop::collection::vec(plain(), 0..3),
                prop::collection::vec(plain(), 0..3),
            );
            (
                prop::collection::vec((prop::collection::vec(plain(), 0..3), block), 1..4),
                prop::collection::vec(plain(), 0..3),
            )
                .prop_map(|(parts, tail)| {
                    let mut lines = Vec::new();
                    for (pre, (l, r)) in &parts {
                        lines.extend(pre.iter().cloned());
                        lines.push("<<<<<<< left".to_owned());
                        lines.extend(l.iter().cloned());
                        lines.push("=======".to_owned());
                        lines.extend(r.iter().cloned());
                        lines.push(">>>>>>> right".to_owned());
                    }
                    lines.extend(tail);
                    (format!("{}\n", lines.join("\n")), parts.len())
                })
        }

        proptest! {
            /// R1 + R2 on arbitrary documents: resolving value `i` with a
            /// non-empty side keeps the text before it byte-identical and
            /// removes exactly one value.
            #[test]
            fn resolving_one_value_is_local_and_removes_exactly_one(
                (src, k) in doc(),
                pick in 0usize..4,
                left in any::<bool>(),
            ) {
                let i = pick % k;
                let before = carried_values("lib.txt", &src).unwrap();
                prop_assert_eq!(before.len(), k);
                let side = if left { Side::Left } else { Side::Right };
                match resolve_value(&src, i, &Resolution::Take(side), true) {
                    Ok(out) => {
                        let after = carried_values("lib.txt", &out).unwrap();
                        prop_assert_eq!(after.len(), k - 1);
                        // Prefix up to the resolved block's first line is unchanged.
                        let start_line = before[i].line;
                        let prefix: Vec<&str> = src.lines().take(start_line - 1).collect();
                        let out_prefix: Vec<&str> = out.lines().take(start_line - 1).collect();
                        prop_assert_eq!(prefix, out_prefix);
                        // Values before i are untouched, values after i keep their sides.
                        let mut expect = before.clone();
                        expect.remove(i);
                        for (a, b) in expect.iter().zip(&after) {
                            prop_assert_eq!(&a.left, &b.left);
                            prop_assert_eq!(&a.right, &b.right);
                        }
                    }
                    Err(e) => prop_assert!(false, "unexpected error {e}"),
                }
            }
        }
    }
}
