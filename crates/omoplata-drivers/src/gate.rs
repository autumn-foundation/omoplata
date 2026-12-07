//! The **admission gate** — every driver merge that can reach a document or a
//! trunk passes through here (design doc §3 **P1**, §6 **I8**).
//!
//! Drivers are untrusted proposers. [`admitted_merge`] runs the driver chosen
//! for the path, then lets the trusted kernel decide what to do with a clean
//! (or carried-only) proposal:
//!
//! 1. the driver's [`MergeCertificate`](omoplata_algebra::MergeCertificate) is checked by
//!    [`verify_certificate`] — conservation of every input byte, an admissible
//!    outcome per unit, order, and an exact result (this is how
//!    definition-granular Rust merges are admitted);
//! 2. failing that, the proposal is admitted if it equals the kernel's own
//!    whole-file line merge, witnessed by [`kernel::certify`];
//! 3. failing that, the proposal is **replaced** by the kernel's own clean line
//!    merge when it has one (itself certificate-checked), or
//! 4. **downgraded** to the kernel's conflict values.
//!
//! So the gate has exactly two kinds of output, as I8 requires: a merge the
//! kernel checked, or conflict values. A buggy driver can cost a clean merge,
//! never produce a wrong one.

use omoplata_algebra::{
    kernel, line_certificate, merge3, verify_certificate, Admission, CommutationWitness, Conflict,
    Doc, CONFLICT_END, CONFLICT_SEP, CONFLICT_START,
};

use crate::{select_driver, DriverError, DriverOutput, MergeInput};

/// The evidence a merge was admitted on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Evidence {
    /// The driver's [`MergeCertificate`](omoplata_algebra::MergeCertificate)
    /// verified; `units` is its top-level unit count.
    Certificate {
        /// Number of top-level units in the certificate.
        units: usize,
    },
    /// The proposal equals the kernel's whole-file line merge, which carries
    /// this commutation witness.
    Witness(CommutationWitness),
}

/// What the gate decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The driver itself reported fresh conflicts; nothing to admit.
    DriverConflict,
    /// The driver's proposal was admitted.
    Admitted(Evidence),
    /// The driver's proposal was refused (`reason`), and the kernel's own
    /// certificate-checked line merge took its place.
    Replaced {
        /// Why the driver's proposal was refused.
        reason: String,
    },
    /// The driver's proposal was refused (`reason`), and the kernel's own merge
    /// conflicts: the output is the kernel's conflict values.
    Downgraded {
        /// Why the driver's proposal was refused.
        reason: String,
    },
}

/// A merge after the admission gate: the output to use and how it was decided.
#[derive(Debug, Clone)]
pub struct GatedMerge {
    /// The merge to use. `driver` names the proposer whose text this is
    /// (`"kernel"` when the kernel's own merge replaced or downgraded it).
    pub output: DriverOutput,
    /// The driver that made the original proposal.
    pub proposer: &'static str,
    /// The gate's decision.
    pub verdict: Verdict,
}

impl GatedMerge {
    /// Whether the output is a checked merge (possibly carrying conflict values
    /// from its inputs) rather than fresh conflicts.
    #[must_use]
    pub const fn is_admitted(&self) -> bool {
        matches!(
            self.verdict,
            Verdict::Admitted(_) | Verdict::Replaced { .. }
        )
    }
}

/// Merge `input` with the driver for its path, then gate the result through
/// the kernel. See the [module docs](self).
///
/// # Errors
///
/// Propagates a [`DriverError`] from the driver (the built-in drivers do not
/// error in normal operation).
pub fn admitted_merge(input: &MergeInput) -> Result<GatedMerge, DriverError> {
    let out = select_driver(input.path).merge(input)?;
    Ok(gate(input, out))
}

/// Gate an already-computed driver output. Public so a caller holding a
/// proposal from elsewhere (or a test with a deliberately wrong one) can run
/// the same checks.
#[must_use]
pub fn gate(input: &MergeInput, out: DriverOutput) -> GatedMerge {
    let proposer = out.driver;
    if !out.is_mergeable() {
        return GatedMerge {
            output: out,
            proposer,
            verdict: Verdict::DriverConflict,
        };
    }

    // 1. The driver's own certificate.
    let refusal = match &out.certificate {
        Some(cert) => {
            match verify_certificate(input.base, input.left, input.right, &out.merged, cert) {
                Ok(()) => {
                    let units = cert.units.len();
                    return GatedMerge {
                        output: out,
                        proposer,
                        verdict: Verdict::Admitted(Evidence::Certificate { units }),
                    };
                }
                Err(e) => format!("certificate refused: {e}"),
            }
        }
        None => "no certificate".to_owned(),
    };

    // 2. The kernel's whole-file line witness.
    let (b, l, r) = (
        Doc::from_str(input.base),
        Doc::from_str(input.left),
        Doc::from_str(input.right),
    );
    let refusal = match kernel::certify(&b, &l, &r, &Doc::from_str(&out.merged)) {
        Admission::Merged { witness, .. } => {
            // The witness, not the driver's certificate, admits this output. A
            // certificate that reached here was refused by step 1, so it must
            // not travel with an admitted merge as if it vouched for it.
            let mut out = out;
            out.certificate = None;
            return GatedMerge {
                output: out,
                proposer,
                verdict: Verdict::Admitted(Evidence::Witness(witness)),
            };
        }
        Admission::Conflict(_) => format!("{refusal}; not the kernel's witnessed line merge"),
    };

    // 3. The kernel's own clean line merge, certificate-checked.
    if let Some(cert) = line_certificate(input.base, input.left, input.right) {
        let merged = omoplata_algebra::certificate::merged_text(&cert);
        if verify_certificate(input.base, input.left, input.right, &merged, &cert).is_ok() {
            return GatedMerge {
                output: DriverOutput {
                    merged,
                    conflicts: Vec::new(),
                    carried: out.carried,
                    driver: "kernel",
                    certificate: Some(cert),
                },
                proposer,
                verdict: Verdict::Replaced { reason: refusal },
            };
        }
    }

    // 4. Downgrade to the kernel's conflict values.
    let m = merge3(&b, &l, &r);
    let (merged, conflicts) = if m.conflicts.is_empty() {
        // Unreachable while `line_certificate` certifies every clean `merge3`
        // (property-tested); kept total so the gate never emits an unmarked
        // conflict. The whole file becomes one conflict value.
        let merged = format!(
            "{CONFLICT_START}\n{}\n{CONFLICT_SEP}\n{}\n{CONFLICT_END}",
            input.left, input.right
        );
        let conflict = Conflict {
            base: b.lines().to_vec(),
            left: l.lines().to_vec(),
            right: r.lines().to_vec(),
        };
        (merged, vec![conflict])
    } else {
        (m.merged.to_string(), m.conflicts)
    };
    GatedMerge {
        output: DriverOutput {
            merged,
            conflicts,
            carried: out.carried,
            driver: "kernel",
            certificate: None,
        },
        proposer,
        verdict: Verdict::Downgraded { reason: refusal },
    }
}
