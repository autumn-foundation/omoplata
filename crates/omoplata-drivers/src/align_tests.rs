//! Tests for [`align_certificate`](crate::align_certificate) and the Mergiraf
//! certificate path through the admission gate (ADR-0013).

use omoplata_algebra::{merge3, verify_certificate, Doc};
use proptest::prelude::*;

use crate::gate::{gate, Evidence, Verdict};
use crate::{
    admitted_merge, align_certificate, mergiraf_available, DriverOutput, MergeDriver, MergeInput,
    MergirafDriver,
};

/// Derive a certificate for `proposed` and check that the kernel admits it.
/// Returns the number of top-level units.
fn admitted(base: &str, left: &str, right: &str, proposed: &str) -> usize {
    let cert = align_certificate(base, left, right, proposed)
        .unwrap_or_else(|| panic!("no certificate for proposal:\n{proposed}"));
    assert_eq!(
        verify_certificate(base, left, right, proposed, &cert),
        Ok(()),
        "kernel refused the aligned certificate for:\n{proposed}"
    );
    cert.units.len()
}

/// Gate a proposal as if Mergiraf had produced it (no binary needed).
fn gate_as_mergiraf(path: &str, base: &str, left: &str, right: &str, merged: &str) -> Verdict {
    let input = MergeInput {
        base,
        left,
        right,
        path,
    };
    let out = DriverOutput {
        merged: merged.to_owned(),
        conflicts: Vec::new(),
        carried: Vec::new(),
        driver: "mergiraf",
        certificate: align_certificate(base, left, right, merged),
    };
    gate(&input, out).verdict
}

const PY_BASE: &str = "class A:\n    def a(self):\n        return 1\n";
const PY_LEFT: &str =
    "class A:\n    def a(self):\n        return 1\n\n    def b(self):\n        return 2\n";
const PY_RIGHT: &str =
    "class A:\n    def a(self):\n        return 1\n\n    def c(self):\n        return 3\n";
/// What Mergiraf 0.18 produces for the two appends above.
const PY_MERGED: &str = "class A:\n    def a(self):\n        return 1\n\n    def b(self):\n        return 2\n\n    def c(self):\n        return 3\n";

const JS_BASE: &str = "class A {\n  a() {\n    return 1;\n  }\n}\n";
const JS_LEFT: &str = "class A {\n  a() {\n    return 1;\n  }\n\n  b() {\n    return 2;\n  }\n}\n";
const JS_RIGHT: &str = "class A {\n  a() {\n    return 1;\n  }\n\n  c() {\n    return 3;\n  }\n}\n";
const JS_MERGED: &str = "class A {\n  a() {\n    return 1;\n  }\n\n  b() {\n    return 2;\n  }\n\n  c() {\n    return 3;\n  }\n}\n";

// ---------------------------------------------------------------------------
// The cut, without Mergiraf
// ---------------------------------------------------------------------------

#[test]
fn two_appends_are_certified_in_either_order() {
    assert_eq!(admitted(PY_BASE, PY_LEFT, PY_RIGHT, PY_MERGED), 3);
    let right_first = "class A:\n    def a(self):\n        return 1\n\n    def c(self):\n        return 3\n\n    def b(self):\n        return 2\n";
    assert_eq!(admitted(PY_BASE, PY_LEFT, PY_RIGHT, right_first), 3);
    // Inside a closing brace: the insertions share an anchor before `}`.
    assert_eq!(admitted(JS_BASE, JS_LEFT, JS_RIGHT, JS_MERGED), 4);
}

#[test]
fn the_whole_file_line_kernel_refuses_the_same_proposal() {
    // The reason this module exists: both appends anchor at one line.
    let m = merge3(
        &Doc::from_str(PY_BASE),
        &Doc::from_str(PY_LEFT),
        &Doc::from_str(PY_RIGHT),
    );
    assert!(!m.is_clean());
}

#[test]
fn a_dropped_append_is_refused() {
    // Only the left append survives: the right's change would be lost.
    assert!(align_certificate(PY_BASE, PY_LEFT, PY_RIGHT, PY_LEFT).is_none());
}

#[test]
fn a_duplicated_or_invented_line_is_refused() {
    let dup = format!("{PY_MERGED}    def c(self):\n        return 3\n");
    assert!(align_certificate(PY_BASE, PY_LEFT, PY_RIGHT, &dup).is_none());
    let invented = PY_MERGED.replace("return 3", "return 4");
    assert!(align_certificate(PY_BASE, PY_LEFT, PY_RIGHT, &invented).is_none());
}

#[test]
fn reformatted_untouched_code_is_refused() {
    let reformatted = PY_MERGED.replace("    def a(self):", "    def a(self) :");
    assert!(align_certificate(PY_BASE, PY_LEFT, PY_RIGHT, &reformatted).is_none());
}

#[test]
fn conflicting_edits_to_one_line_have_no_certificate() {
    let base = "x = 1\ny = 2\n";
    let left = "x = 10\ny = 2\n";
    let right = "x = 20\ny = 2\n";
    for proposed in [
        "x = 10\ny = 2\n",
        "x = 20\ny = 2\n",
        "x = 10\nx = 20\ny = 2\n",
    ] {
        assert!(
            align_certificate(base, left, right, proposed).is_none(),
            "admitted a resolution of a real conflict: {proposed:?}"
        );
    }
}

#[test]
fn delete_against_edit_has_no_certificate() {
    let base = "a\nb\nc\n";
    let left = "a\nc\n";
    let right = "a\nB\nc\n";
    for proposed in ["a\nc\n", "a\nB\nc\n"] {
        assert!(align_certificate(base, left, right, proposed).is_none());
    }
}

/// Regression (found by `align_certificate_is_admitted_whenever_derived`): a
/// joint unit the line kernel merges down to nothing must state `Some("")`,
/// not "dropped", or the kernel refuses the certificate it was built from.
#[test]
fn joint_unit_merged_to_nothing_is_emitted_empty() {
    admitted("c\na\nb", "c\na", "b", "");
}

#[test]
fn disjoint_one_sided_edits_are_certified() {
    let base = "a\nb\nc\nd\ne\n";
    let left = "A\nb\nc\nd\ne\n";
    let right = "a\nb\nc\nd\nE\n";
    admitted(base, left, right, "A\nb\nc\nd\nE\n");
    // A one-sided delete next to the other side's insertion.
    let left = "a\nc\nd\ne\n";
    let right = "a\nb\nX\nc\nd\ne\n";
    admitted(base, left, right, "a\nX\nc\nd\ne\n");
}

#[test]
fn identical_appends_are_one_unit() {
    let base = "a\n";
    let side = "a\nb\n";
    assert_eq!(admitted(base, side, side, side), 2);
    // Keeping both copies would invent a duplicate.
    assert!(align_certificate(base, side, side, "a\nb\nb\n").is_none());
}

#[test]
fn overlapping_edits_use_the_line_kernel_per_unit() {
    // Both sides replace the same two-line region identically.
    let base = "a\nb\nc\nd\n";
    let both = "a\nX\nY\nd\n";
    admitted(base, both, both, both);
}

#[test]
fn files_without_final_newline_and_empty_files() {
    admitted("a", "a\nb", "a", "a\nb");
    admitted("", "x\n", "", "x\n");
    admitted("", "", "", "");
    admitted("a\n", "", "a\n", "");
    // Appending after an unterminated last line rewrites that line on both
    // sides differently: a real overlap the kernel must judge.
    assert!(align_certificate("a", "a\nb", "a\nc", "a\nb\nc").is_none());
}

// ---------------------------------------------------------------------------
// The gate, with a Mergiraf-shaped proposal
// ---------------------------------------------------------------------------

#[test]
fn gate_admits_mergiraf_two_appends_by_certificate() {
    for (path, b, l, r, m) in [
        ("a.py", PY_BASE, PY_LEFT, PY_RIGHT, PY_MERGED),
        ("a.js", JS_BASE, JS_LEFT, JS_RIGHT, JS_MERGED),
    ] {
        let verdict = gate_as_mergiraf(path, b, l, r, m);
        assert!(
            matches!(verdict, Verdict::Admitted(Evidence::Certificate { .. })),
            "{path}: {verdict:?}"
        );
    }
}

#[test]
fn gate_still_refuses_a_lossy_mergiraf_proposal() {
    let verdict = gate_as_mergiraf("a.py", PY_BASE, PY_LEFT, PY_RIGHT, PY_LEFT);
    assert!(
        matches!(verdict, Verdict::Downgraded { .. }),
        "lossy proposal not downgraded: {verdict:?}"
    );
}

// ---------------------------------------------------------------------------
// Through the real binary (skipped without mergiraf on PATH)
// ---------------------------------------------------------------------------

fn through_mergiraf(path: &str, base: &str, left: &str, right: &str) -> Option<crate::GatedMerge> {
    if !mergiraf_available() {
        eprintln!("skipping: mergiraf not on PATH");
        return None;
    }
    let input = MergeInput {
        base,
        left,
        right,
        path,
    };
    Some(admitted_merge(&input).expect("mergiraf merge"))
}

#[test]
fn mergiraf_python_two_appends_are_kernel_admitted() {
    let Some(g) = through_mergiraf("pkg/a.py", PY_BASE, PY_LEFT, PY_RIGHT) else {
        return;
    };
    assert_eq!(g.proposer, "mergiraf");
    assert!(
        matches!(g.verdict, Verdict::Admitted(Evidence::Certificate { .. })),
        "{:?}\n{}",
        g.verdict,
        g.output.merged
    );
    assert!(g.output.merged.contains("def b(self)") && g.output.merged.contains("def c(self)"));
}

#[test]
fn mergiraf_javascript_two_appends_are_kernel_admitted() {
    let Some(g) = through_mergiraf("src/a.js", JS_BASE, JS_LEFT, JS_RIGHT) else {
        return;
    };
    assert_eq!(g.proposer, "mergiraf");
    assert!(
        matches!(g.verdict, Verdict::Admitted(Evidence::Certificate { .. })),
        "{:?}\n{}",
        g.verdict,
        g.output.merged
    );
    assert!(g.output.merged.contains("b()") && g.output.merged.contains("c()"));
}

#[test]
fn mergiraf_clean_output_carries_a_certificate_the_kernel_admits() {
    if !mergiraf_available() {
        eprintln!("skipping: mergiraf not on PATH");
        return;
    }
    let input = MergeInput {
        base: PY_BASE,
        left: PY_LEFT,
        right: PY_RIGHT,
        path: "a.py",
    };
    let out = MergirafDriver::new().merge(&input).expect("mergiraf merge");
    assert!(out.is_clean(), "{}", out.merged);
    let cert = out.certificate.as_ref().expect("certificate");
    assert_eq!(
        verify_certificate(PY_BASE, PY_LEFT, PY_RIGHT, &out.merged, cert),
        Ok(())
    );
}

// ---------------------------------------------------------------------------
// Properties
// ---------------------------------------------------------------------------

/// Small documents over a tiny alphabet, so sides collide often; lines may or
/// may not end the file with a newline.
fn small_doc() -> impl Strategy<Value = String> {
    (
        prop::collection::vec(prop::sample::select(vec!["a", "b", "c", "d"]), 0..6),
        any::<bool>(),
    )
        .prop_map(|(ls, nl)| {
            let mut s = ls.join("\n");
            if nl && !s.is_empty() {
                s.push('\n');
            }
            s
        })
}

/// Like [`small_doc`], but every line ends with `\n`.
fn terminated_doc() -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(vec!["a\n", "b\n", "c\n", "d\n"]), 0..6)
        .prop_map(|ls| ls.concat())
}

/// `doc` with up to two random line edits (insert, delete or replace), so the
/// two sides of a merge usually share most of the base.
fn edited(doc: String) -> impl Strategy<Value = String> {
    let edit = (
        0usize..3,
        0usize..8,
        prop::sample::select(vec!["x\n", "y\n", "a\n"]),
    );
    prop::collection::vec(edit, 0..3).prop_map(move |edits| {
        let mut ls: Vec<&str> = doc.split_inclusive('\n').collect();
        for (kind, at, line) in edits {
            let at = at.min(ls.len());
            match kind {
                0 => ls.insert(at, line),
                1 if at < ls.len() => {
                    ls.remove(at);
                }
                _ if at < ls.len() => ls[at] = line,
                _ => ls.push(line),
            }
        }
        ls.concat()
    })
}

proptest! {
    /// Soundness of the proposer: whatever it certifies, the kernel admits.
    /// (The kernel would refuse a bad certificate anyway; this guards against
    /// the proposer costing clean merges.)
    #[test]
    fn align_certificate_is_admitted_whenever_derived(
        base in small_doc(),
        left in small_doc(),
        right in small_doc(),
        proposed in small_doc(),
    ) {
        if let Some(cert) = align_certificate(&base, &left, &right, &proposed) {
            prop_assert_eq!(
                verify_certificate(&base, &left, &right, &proposed, &cert),
                Ok(())
            );
        }
    }

    /// Completeness against the line merge for newline-terminated files (what
    /// source files and Mergiraf output are): a clean `merge3` result is always
    /// explained by the aligned cut. An unterminated last line can differ from
    /// the same line terminated, so there the gate's line-witness step admits
    /// it instead.
    #[test]
    fn align_certificate_explains_every_clean_line_merge(
        (base, left, right) in terminated_doc().prop_flat_map(|b| {
            (Just(b.clone()), edited(b.clone()), edited(b))
        }),
    ) {
        let m = merge3(
            &Doc::from_str(&base),
            &Doc::from_str(&left),
            &Doc::from_str(&right),
        );
        if m.is_clean() {
            let merged = m.merged.to_string();
            let cert = align_certificate(&base, &left, &right, &merged);
            prop_assert!(cert.is_some(), "no certificate for clean merge3 {:?}", merged);
            prop_assert_eq!(
                verify_certificate(&base, &left, &right, &merged, &cert.unwrap_or_default()),
                Ok(())
            );
        }
    }

    /// Two appends at the end of a shared file are admitted in either order.
    #[test]
    fn align_certificate_admits_two_appends(
        base in small_doc(),
        x in "[e-h]{1,3}\n",
        y in "[i-l]{1,3}\n",
    ) {
        let base = if base.is_empty() || base.ends_with('\n') { base } else { format!("{base}\n") };
        let (left, right) = (format!("{base}{x}"), format!("{base}{y}"));
        for proposed in [format!("{base}{x}{y}"), format!("{base}{y}{x}")] {
            let cert = align_certificate(&base, &left, &right, &proposed);
            prop_assert!(cert.is_some(), "no certificate for {:?}", proposed);
        }
        // Dropping either append is never certified.
        prop_assert!(align_certificate(&base, &left, &right, &left).is_none());
        prop_assert!(align_certificate(&base, &left, &right, &right).is_none());
    }
}
