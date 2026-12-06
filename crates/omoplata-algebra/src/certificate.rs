//! **Merge certificates** — kernel admission for proposals the line kernel
//! cannot witness on its own (design doc §4 Tier-2 admission, §6 **I8** and
//! **I11**).
//!
//! # Why this exists
//!
//! [`kernel::certify`](crate::kernel::certify) admits a proposal only when it
//! equals the kernel's own *whole-file* line merge. That is sound but too
//! narrow for the structural driver: two agents appending different functions
//! at the end of one file is the case definition-granular merging exists for,
//! yet both appends anchor at the same line, so the whole-file line kernel
//! calls it an overlap. Gating the landing path on the line kernel alone would
//! refuse exactly the merges omoplata is built to make.
//!
//! # What a certificate is
//!
//! A [`MergeCertificate`] is the proposer's claim, in a form the kernel can
//! check **without parsing anything**: each of the three inputs is cut into
//! labelled [`Unit`]s (for the Rust driver, a top-level item together with the
//! trivia that precedes it; for the line driver, a [`merge3`](crate::merge3)
//! region), and each unit states its merged text. The kernel never trusts the
//! cut. It re-establishes, from the raw texts:
//!
//! 1. **Conservation (I11).** For each side, the units present on that side,
//!    taken in that side's order, concatenate to *exactly* that side's text.
//!    Nothing of any input is unaccounted for — no dropped doc comment,
//!    attribute, or trailing comment.
//! 2. **Per-unit admissibility (I8).** Every unit's merged text is one of the
//!    admissible outcomes ([`unit_admissible`]): both sides agree; one side is
//!    unchanged so the other side's version wins (including a one-sided add or
//!    delete); or all three are present and the line kernel
//!    [`admit`]s the unit with a commutation witness.
//!    Anything else is refused.
//! 3. **Order.** The emitted units appear in every side's own order. A move
//!    made on one side is never silently undone, and an added unit sits where
//!    its author put it, next to the trivia written for that spot.
//! 4. **Result.** The units' merged texts, in certificate order, concatenate
//!    to exactly the proposed document.
//!
//! A *container* unit (an `impl`/`mod`/`trait` merged member by member) carries
//! a nested certificate between a prefix and suffix that all three sides share
//! byte for byte; the same four checks apply recursively.
//!
//! A bad cut can therefore only produce a refused certificate, never an
//! admitted wrong merge: every byte of every input is placed, and every placed
//! difference is merged by a rule the kernel checks itself.

use crate::doc::Doc;
use crate::kernel::{admit, Admission};
use crate::merge::merge3_regions;

/// Which input a [`Segment`] belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// The common ancestor.
    Base,
    /// The left side.
    Left,
    /// The right side.
    Right,
}

impl Side {
    /// All three sides, in a fixed order.
    pub const ALL: [Self; 3] = [Self::Base, Self::Left, Self::Right];
}

/// One unit's text on one side, with the unit's position in that side's own
/// order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    /// Index of this unit among the units present on this side (0-based).
    pub pos: usize,
    /// The unit's exact text on this side.
    pub text: String,
}

impl Segment {
    /// A segment at `pos` with `text`.
    #[must_use]
    pub fn new(pos: usize, text: impl Into<String>) -> Self {
        Self {
            pos,
            text: text.into(),
        }
    }
}

/// How a unit's merged text is formed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnitBody {
    /// The merged text directly; `None` means the unit is absent from the
    /// result (deleted).
    Flat {
        /// The unit's merged text, or `None` when it is dropped.
        merged: Option<String>,
    },
    /// A container merged member by member: `prefix`, then the nested
    /// certificate's merged text, then `suffix`. `prefix` and `suffix` must be
    /// a byte-identical frame on all three sides.
    Container {
        /// The frame before the members (e.g. leading trivia plus `impl X {`).
        prefix: String,
        /// The member-level certificate.
        inner: Box<MergeCertificate>,
        /// The frame after the members (e.g. the closing `}`).
        suffix: String,
    },
}

/// One labelled unit of a three-way merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    /// The unit on the base side, if present there.
    pub base: Option<Segment>,
    /// The unit on the left side, if present there.
    pub left: Option<Segment>,
    /// The unit on the right side, if present there.
    pub right: Option<Segment>,
    /// The unit's merged text.
    pub body: UnitBody,
}

impl Unit {
    const fn side(&self, side: Side) -> Option<&Segment> {
        match side {
            Side::Base => self.base.as_ref(),
            Side::Left => self.left.as_ref(),
            Side::Right => self.right.as_ref(),
        }
    }

    /// Whether this unit appears in the merged result.
    const fn emitted(&self) -> bool {
        match &self.body {
            UnitBody::Flat { merged } => merged.is_some(),
            UnitBody::Container { .. } => true,
        }
    }
}

/// A proposer's checkable claim about a three-way merge: the units, in merged
/// order. See the [module docs](self) for what the kernel checks.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MergeCertificate {
    /// The units, in the order their merged texts appear in the result.
    pub units: Vec<Unit>,
}

/// Why the kernel refused a [`MergeCertificate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CertificateError {
    /// A side's units do not reassemble that side's text exactly (I11), or
    /// their positions are not a permutation of `0..n`.
    Conservation(Side),
    /// Unit `index`'s merged text is not an admissible outcome (I8).
    Unit(usize),
    /// Emitted units break the base order or a side's order.
    Order(Side),
    /// A container unit's frame differs between sides, or a side's text is not
    /// `prefix + members + suffix`.
    Frame(usize),
    /// The merged units do not concatenate to the proposed document.
    Result,
}

impl std::fmt::Display for CertificateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conservation(s) => write!(f, "{s:?} side is not fully accounted for"),
            Self::Unit(i) => write!(f, "unit {i} is not an admissible merge"),
            Self::Order(s) => write!(f, "units are out of {s:?} order"),
            Self::Frame(i) => write!(f, "container unit {i} has an inconsistent frame"),
            Self::Result => f.write_str("units do not reassemble the proposed result"),
        }
    }
}

impl std::error::Error for CertificateError {}

/// Whether `merged` is an admissible outcome for a unit whose sides are
/// `base`, `left`, `right` (`None` = absent on that side).
///
/// The admissible outcomes, checked in this order:
///
/// * both sides agree (`left == right`, including both absent): the result is
///   that common version;
/// * one side is unchanged from the base: the result is the other side's
///   version (a one-sided edit, add, or delete);
/// * all three are present and the line kernel [`admit`]s them: the result is
///   the kernel's own witnessed merge.
///
/// Everything else — notably a delete on one side against an edit on the
/// other — is refused.
///
/// PROOF OBLIGATION (I8/I11, Verus model `omoplata_certificate_model.rs`,
/// C1-C3): a one-sided change is never lost (`merged == changed side`), and an
/// admitted result is never something neither side wrote except via a
/// line-kernel commutation witness.
#[must_use]
pub fn unit_admissible(
    base: Option<&str>,
    left: Option<&str>,
    right: Option<&str>,
    merged: Option<&str>,
) -> bool {
    if left == right {
        return merged == left;
    }
    if left == base {
        return merged == right;
    }
    if right == base {
        return merged == left;
    }
    let (Some(b), Some(l), Some(r), Some(m)) = (base, left, right, merged) else {
        return false;
    };
    match admit(&Doc::from_str(b), &Doc::from_str(l), &Doc::from_str(r)) {
        Admission::Merged { result, .. } => result.to_string() == m,
        Admission::Conflict(_) => false,
    }
}

/// Reassemble `side` from the certificate: the units present on that side,
/// ordered by their position, concatenated. `None` when the positions are not
/// exactly `0..n`.
#[must_use]
pub fn reassemble(cert: &MergeCertificate, side: Side) -> Option<String> {
    let mut segs: Vec<&Segment> = cert.units.iter().filter_map(|u| u.side(side)).collect();
    segs.sort_by_key(|s| s.pos);
    if segs.iter().enumerate().any(|(i, s)| s.pos != i) {
        return None;
    }
    Some(segs.iter().map(|s| s.text.as_str()).collect())
}

/// The merged text the certificate claims: every emitted unit's merged text,
/// in certificate order.
#[must_use]
pub fn merged_text(cert: &MergeCertificate) -> String {
    let mut out = String::new();
    for unit in &cert.units {
        match &unit.body {
            UnitBody::Flat { merged } => {
                if let Some(m) = merged {
                    out.push_str(m);
                }
            }
            UnitBody::Container {
                prefix,
                inner,
                suffix,
            } => {
                out.push_str(prefix);
                out.push_str(&merged_text(inner));
                out.push_str(suffix);
            }
        }
    }
    out
}

/// Check a [`MergeCertificate`] against the raw inputs and the proposed result.
///
/// `Ok(())` means `proposed` is admitted: every byte of each input is
/// accounted for, every unit merged admissibly, order is respected, and the
/// merged units are exactly `proposed`. See the [module docs](self).
///
/// # Errors
///
/// The first [`CertificateError`] found. The kernel never repairs a
/// certificate; any failure is a refusal.
pub fn verify_certificate(
    base: &str,
    left: &str,
    right: &str,
    proposed: &str,
    cert: &MergeCertificate,
) -> Result<(), CertificateError> {
    check_level(cert, [base, left, right])?;
    if merged_text(cert) != proposed {
        return Err(CertificateError::Result);
    }
    Ok(())
}

/// Conservation, per-unit admissibility, frames and order for one level.
fn check_level(cert: &MergeCertificate, texts: [&str; 3]) -> Result<(), CertificateError> {
    for (side, text) in Side::ALL.into_iter().zip(texts) {
        if reassemble(cert, side).as_deref() != Some(text) {
            return Err(CertificateError::Conservation(side));
        }
    }

    for (i, unit) in cert.units.iter().enumerate() {
        match &unit.body {
            UnitBody::Flat { merged } => {
                let t = |s: Side| unit.side(s).map(|seg| seg.text.as_str());
                if !unit_admissible(
                    t(Side::Base),
                    t(Side::Left),
                    t(Side::Right),
                    merged.as_deref(),
                ) {
                    return Err(CertificateError::Unit(i));
                }
            }
            UnitBody::Container {
                prefix,
                inner,
                suffix,
            } => {
                let (Some(b), Some(l), Some(r)) = (&unit.base, &unit.left, &unit.right) else {
                    return Err(CertificateError::Frame(i));
                };
                let strip = |s: &'_ str| -> Option<String> {
                    s.strip_prefix(prefix.as_str())?
                        .strip_suffix(suffix.as_str())
                        .map(str::to_owned)
                };
                let (Some(bi), Some(li), Some(ri)) =
                    (strip(&b.text), strip(&l.text), strip(&r.text))
                else {
                    return Err(CertificateError::Frame(i));
                };
                check_level(inner, [&bi, &li, &ri])?;
            }
        }
    }

    check_order(cert)
}

/// Emitted units appear in each side's own order: for every side, the emitted
/// units present on it have strictly increasing positions there.
fn check_order(cert: &MergeCertificate) -> Result<(), CertificateError> {
    for side in Side::ALL {
        let mut last: Option<usize> = None;
        for seg in cert
            .units
            .iter()
            .filter(|u| u.emitted())
            .filter_map(|u| u.side(side))
        {
            if last.is_some_and(|p| seg.pos <= p) {
                return Err(CertificateError::Order(side));
            }
            last = Some(seg.pos);
        }
    }
    Ok(())
}

/// The certificate for a plain line merge: one unit per [`merge3`](crate::merge3)
/// region, or `None` when the line merge has a conflict.
///
/// Each region's lines are rendered back to text (each line followed by `\n`
/// except a document's final line), so the units reassemble each input
/// byte-for-byte. A clean line merge always yields a certificate that
/// [`verify_certificate`] admits against [`merge3`](crate::merge3)'s output;
/// this is guarded by the `line_certificate_admits_clean_merge3` property test.
#[must_use]
pub fn line_certificate(base: &str, left: &str, right: &str) -> Option<MergeCertificate> {
    let regions = merge3_regions(
        &Doc::from_str(base),
        &Doc::from_str(left),
        &Doc::from_str(right),
    );
    let totals = [
        Doc::from_str(base).len(),
        Doc::from_str(left).len(),
        Doc::from_str(right).len(),
    ];
    let mut cursors = [0usize; 3];
    let mut units = Vec::with_capacity(regions.len());
    for (pos, region) in regions.iter().enumerate() {
        let spans = [&region.base, &region.left, &region.right];
        let mut texts: [String; 3] = Default::default();
        for k in 0..3 {
            for line in spans[k] {
                texts[k].push_str(line);
                cursors[k] += 1;
                if cursors[k] < totals[k] {
                    texts[k].push('\n');
                }
            }
        }
        // A region `merge3` would conflict on has no certificate.
        if region.left != region.base && region.right != region.base && region.left != region.right
        {
            return None;
        }
        // Choose the merged bytes with the same rule the kernel checks, so the
        // certificate is self-consistent even where line separators differ
        // between sides (a line that is last in one document and not another).
        let [b, l, r] = texts;
        let merged = if l == r || r == b {
            l.clone()
        } else if l == b {
            r.clone()
        } else {
            return None;
        };
        units.push(Unit {
            base: Some(Segment::new(pos, b)),
            left: Some(Segment::new(pos, l)),
            right: Some(Segment::new(pos, r)),
            body: UnitBody::Flat {
                merged: Some(merged),
            },
        });
    }
    Some(MergeCertificate { units })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn flat(
        base: Option<(usize, &str)>,
        left: Option<(usize, &str)>,
        right: Option<(usize, &str)>,
        merged: Option<&str>,
    ) -> Unit {
        let seg = |s: Option<(usize, &str)>| s.map(|(p, t)| Segment::new(p, t));
        Unit {
            base: seg(base),
            left: seg(left),
            right: seg(right),
            body: UnitBody::Flat {
                merged: merged.map(str::to_owned),
            },
        }
    }

    /// Both sides append a different fn after `a`: the case the whole-file line
    /// kernel refuses but definition-granular merging exists for.
    fn two_appends() -> (String, String, String, MergeCertificate) {
        let a = "fn a() {}";
        let b = "\n\nfn b() {}";
        let c = "\n\nfn c() {}";
        let t = "\n";
        // Surviving units in base order (the item, then the trailing gap),
        // with the two adds placed before the trailing gap.
        let cert = MergeCertificate {
            units: vec![
                flat(Some((0, a)), Some((0, a)), Some((0, a)), Some(a)),
                flat(None, Some((1, b)), None, Some(b)),
                flat(None, None, Some((1, c)), Some(c)),
                flat(Some((1, t)), Some((2, t)), Some((2, t)), Some(t)),
            ],
        };
        (
            format!("{a}{t}"),
            format!("{a}{b}{t}"),
            format!("{a}{c}{t}"),
            cert,
        )
    }

    #[test]
    fn admits_two_appends_the_line_kernel_refuses() {
        let (base, left, right, cert) = two_appends();
        let proposed = "fn a() {}\n\nfn b() {}\n\nfn c() {}\n";
        assert!(matches!(
            admit(
                &Doc::from_str(&base),
                &Doc::from_str(&left),
                &Doc::from_str(&right)
            ),
            Admission::Conflict(_)
        ));
        assert_eq!(
            verify_certificate(&base, &left, &right, proposed, &cert),
            Ok(())
        );
    }

    #[test]
    fn refuses_a_dropped_one_sided_trivia_edit() {
        // Left edits the doc comment that precedes `a`; a proposer that keeps
        // the base trivia (the pre-fix driver's behavior) is refused (I11).
        let base = "/// doc\nfn a() {}\n";
        let left = "/// doc CHANGED\nfn a() {}\n";
        let right = base;
        let cert = MergeCertificate {
            units: vec![
                flat(
                    Some((0, "/// doc\n")),
                    Some((0, "/// doc CHANGED\n")),
                    Some((0, "/// doc\n")),
                    Some("/// doc\n"),
                ),
                flat(
                    Some((1, "fn a() {}\n")),
                    Some((1, "fn a() {}\n")),
                    Some((1, "fn a() {}\n")),
                    Some("fn a() {}\n"),
                ),
            ],
        };
        assert_eq!(
            verify_certificate(base, left, right, base, &cert),
            Err(CertificateError::Unit(0))
        );
    }

    #[test]
    fn refuses_a_cut_that_omits_input_bytes() {
        // A certificate that simply leaves the left-only trailing comment out
        // of every unit fails conservation, whatever it claims to merge.
        let base = "fn a() {}\n";
        let left = "fn a() {}\n// note\n";
        let cert = MergeCertificate {
            units: vec![flat(
                Some((0, base)),
                Some((0, base)),
                Some((0, base)),
                Some(base),
            )],
        };
        assert_eq!(
            verify_certificate(base, left, base, base, &cert),
            Err(CertificateError::Conservation(Side::Left))
        );
    }

    #[test]
    fn refuses_delete_against_edit() {
        assert!(!unit_admissible(
            Some("fn a() {}"),
            None,
            Some("fn a() { 1 }"),
            None
        ));
        assert!(!unit_admissible(
            Some("fn a() {}"),
            None,
            Some("fn a() { 1 }"),
            Some("fn a() { 1 }")
        ));
    }

    #[test]
    fn admits_identical_edits_once() {
        assert!(unit_admissible(Some("x"), Some("y"), Some("y"), Some("y")));
        assert!(unit_admissible(None, Some("y"), Some("y"), Some("y")));
        assert!(!unit_admissible(None, Some("y"), Some("z"), Some("y")));
    }

    #[test]
    fn refuses_a_silently_undone_move() {
        // Left swaps `a` and `b`; a proposer that keeps base order is refused.
        let base = "a\nb\n";
        let left = "b\na\n";
        let cert = MergeCertificate {
            units: vec![
                flat(
                    Some((0, "a\n")),
                    Some((1, "a\n")),
                    Some((0, "a\n")),
                    Some("a\n"),
                ),
                flat(
                    Some((1, "b\n")),
                    Some((0, "b\n")),
                    Some((1, "b\n")),
                    Some("b\n"),
                ),
            ],
        };
        assert_eq!(
            verify_certificate(base, left, base, base, &cert),
            Err(CertificateError::Order(Side::Left))
        );
    }

    #[test]
    fn refuses_a_wrong_result() {
        let (base, left, right, cert) = two_appends();
        assert_eq!(
            verify_certificate(&base, &left, &right, "fn a() {}\n", &cert),
            Err(CertificateError::Result)
        );
    }

    #[test]
    fn container_frame_must_match_on_all_sides() {
        let inner = MergeCertificate {
            units: vec![flat(
                Some((0, "x")),
                Some((0, "y")),
                Some((0, "x")),
                Some("y"),
            )],
        };
        let unit = |l: &str| Unit {
            base: Some(Segment::new(0, "impl A {x}")),
            left: Some(Segment::new(0, l)),
            right: Some(Segment::new(0, "impl A {x}")),
            body: UnitBody::Container {
                prefix: "impl A {".into(),
                inner: Box::new(inner.clone()),
                suffix: "}".into(),
            },
        };
        let good = MergeCertificate {
            units: vec![unit("impl A {y}")],
        };
        assert_eq!(
            verify_certificate(
                "impl A {x}",
                "impl A {y}",
                "impl A {x}",
                "impl A {y}",
                &good
            ),
            Ok(())
        );
        let bad = MergeCertificate {
            units: vec![unit("impl B {y}")],
        };
        assert_eq!(
            verify_certificate("impl A {x}", "impl B {y}", "impl A {x}", "impl A {y}", &bad),
            Err(CertificateError::Frame(0))
        );
    }

    #[test]
    fn line_certificate_admits_identical_edits() {
        let base = "a\nb\nc";
        let both = "a\nB\nc";
        let cert = line_certificate(base, both, both).expect("clean");
        assert_eq!(verify_certificate(base, both, both, both, &cert), Ok(()));
    }

    #[test]
    fn line_certificate_is_none_on_conflict() {
        assert!(line_certificate("a\nb", "a\nX", "a\nY").is_none());
    }

    fn small_doc() -> impl Strategy<Value = String> {
        prop::collection::vec(prop::sample::select(vec!["a", "b", "c", "d", ""]), 0..7)
            .prop_map(|ls| ls.join("\n"))
    }

    proptest! {
        /// A clean line merge always certifies, and the certificate admits
        /// exactly `merge3`'s output.
        #[test]
        fn line_certificate_admits_clean_merge3(
            base in small_doc(), left in small_doc(), right in small_doc()
        ) {
            let m = crate::merge3(
                &Doc::from_str(&base), &Doc::from_str(&left), &Doc::from_str(&right),
            );
            let cert = line_certificate(&base, &left, &right);
            prop_assert_eq!(m.is_clean(), cert.is_some());
            if let Some(cert) = cert {
                let proposed = m.merged.to_string();
                prop_assert_eq!(
                    verify_certificate(&base, &left, &right, &proposed, &cert),
                    Ok(())
                );
            }
        }

        /// Soundness against tampering: any change to the proposed result is
        /// refused.
        #[test]
        fn tampered_result_is_refused(
            base in small_doc(), left in small_doc(), right in small_doc(), junk in "[xyz]{1,3}"
        ) {
            if let Some(cert) = line_certificate(&base, &left, &right) {
                let proposed = format!("{}{junk}", merged_text(&cert));
                prop_assert!(verify_certificate(&base, &left, &right, &proposed, &cert).is_err());
            }
        }

        /// A one-sided change is never lost: when right equals base, an
        /// admitted result equals left.
        #[test]
        fn one_sided_change_is_kept(base in small_doc(), left in small_doc()) {
            if let Some(cert) = line_certificate(&base, &left, &base) {
                prop_assert_eq!(merged_text(&cert), left);
            }
        }
    }
}
