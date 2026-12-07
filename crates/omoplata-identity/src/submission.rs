//! Submissions and approval certificates — design doc §5.10.
//!
//! A **submission** is the review unit in Omoplata: a typed object referencing
//! an evaluated revset of [`ChangeId`](crate::ChangeId)s (not commit hashes).
//! As changes are rebased or amended, supersession edges update their tip
//! commits without altering the submission's identity.
//!
//! **Approval carry-forward with commutation certificates:** when a reviewed
//! change is rebased, Tier-0 (disjoint support) or Tier-1 (checked commutation)
//! proves whether the rebase intersected the change's support. If support is
//! disjoint or commutation holds, the approval persists with an
//! [`ApprovalCertificate`] attached (§5.10).

use serde::{Deserialize, Serialize};

use crate::{ApprovalAttestation, ChangeId, CommitId};

/// A unique identifier for a review submission (§5.10).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SubmissionId(String);

impl SubmissionId {
    /// Construct a submission id from any string-like value.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Borrow the underlying identifier string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::str::FromStr for SubmissionId {
    type Err = std::convert::Infallible;

    fn from_str(id: &str) -> Result<Self, Self::Err> {
        Ok(Self(id.to_owned()))
    }
}

impl std::fmt::Display for SubmissionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A certificate verifying that a change's approval persists across a rebase
/// (§5.10).
///
/// Attests that `rebased_commit` commutes with or has disjoint support from
/// `original_commit`, preserving review validity without requiring re-review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalCertificate {
    /// The change id whose approval is carried forward.
    pub change_id: ChangeId,
    /// The original commit id that received human or arbiter approval.
    pub original_commit: CommitId,
    /// The rebased commit id.
    pub rebased_commit: CommitId,
    /// The reviewer who granted the original approval.
    pub approved_by: String,
    /// Verification status/witness tag (e.g. `"Tier-0: disjoint support"` or
    /// `"Tier-1: checked commutation"`).
    pub proof_witness: String,
}

/// Review approval status of a submission (§5.10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Approval {
    /// Pending review.
    Pending,
    /// Approved with optional carry-forward certificates across rebases.
    ///
    /// Approvals accumulate (ADR-0015): `reviewer` is the first approver and
    /// `co_reviewers` every later, distinct one, in arrival order. A reviewer is
    /// recorded at most once, so a queue's approval threshold counts people,
    /// not clicks. Repositories written before ADR-0015 have no `co_reviewers`
    /// field and load as single-approval submissions.
    Approved {
        /// The first reviewer to approve.
        reviewer: String,
        /// Later reviewers, distinct from `reviewer` and from each other.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        co_reviewers: Vec<String>,
        /// Carry-forward certificates for rebased changes in the submission.
        certificates: Vec<ApprovalCertificate>,
        /// Signatures binding reviewers' approvals to the reviewed content
        /// (ADR-0018). Omitted when empty, so unsigned submissions serialize
        /// exactly as before. An attestation proves nothing until a landing
        /// authority checks it against the keys it trusts.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attestations: Vec<ApprovalAttestation>,
    },
    /// Rejected during review.
    Rejected {
        /// Reason for rejection.
        reason: String,
    },
}

/// A review submission referencing a revset of change IDs (§5.10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Submission {
    /// Unique submission identifier.
    pub id: SubmissionId,
    /// Title / summary of the submission.
    pub title: String,
    /// Ordered list of draft change IDs contained in this submission.
    pub changes: Vec<ChangeId>,
    /// Author agent or engineer identifier.
    pub author: String,
    /// Current approval status.
    pub approval: Approval,
}

impl Submission {
    /// Create a new pending submission.
    #[must_use]
    pub fn new(
        id: SubmissionId,
        title: impl Into<String>,
        changes: Vec<ChangeId>,
        author: impl Into<String>,
    ) -> Self {
        Self {
            id,
            title: title.into(),
            changes,
            author: author.into(),
            approval: Approval::Pending,
        }
    }

    /// Record `reviewer`'s approval (ADR-0015).
    ///
    /// The first approval moves a pending or rejected submission to
    /// [`Approval::Approved`]. Later approvals by *other* reviewers accumulate
    /// in arrival order; a reviewer who already approved is not recorded again,
    /// so approving twice is the same as approving once. Returns `true` if the
    /// approval was new.
    pub fn approve(&mut self, reviewer: impl Into<String>) -> bool {
        let reviewer = reviewer.into();
        match &mut self.approval {
            Approval::Approved {
                reviewer: first,
                co_reviewers,
                ..
            } => {
                if *first == reviewer || co_reviewers.contains(&reviewer) {
                    false
                } else {
                    co_reviewers.push(reviewer);
                    true
                }
            }
            Approval::Pending | Approval::Rejected { .. } => {
                self.approval = Approval::Approved {
                    reviewer,
                    co_reviewers: Vec::new(),
                    certificates: Vec::new(),
                    attestations: Vec::new(),
                };
                true
            }
        }
    }

    /// Every distinct reviewer who approved, in arrival order. Empty unless
    /// the submission is approved.
    ///
    /// Deduplicates even though [`approve`](Self::approve) never records a
    /// reviewer twice: a submission deserialized from disk or received by a
    /// remote authority (`omo push`) never went through `approve`, so its
    /// `co_reviewers` may repeat a name. Every count is over this list.
    #[must_use]
    pub fn reviewers(&self) -> Vec<&str> {
        match &self.approval {
            Approval::Approved {
                reviewer,
                co_reviewers,
                ..
            } => {
                let mut out: Vec<&str> = Vec::with_capacity(1 + co_reviewers.len());
                for r in std::iter::once(reviewer).chain(co_reviewers) {
                    if !out.contains(&r.as_str()) {
                        out.push(r);
                    }
                }
                out
            }
            Approval::Pending | Approval::Rejected { .. } => Vec::new(),
        }
    }

    /// Attach a reviewer's signed attestation (ADR-0018).
    ///
    /// Only an approved submission holds attestations, and only for a reviewer
    /// who is on record as approving: the attestation strengthens an approval,
    /// it never creates one. An identical attestation is not stored twice.
    /// Returns `true` if it was stored. The signature is *not* checked here;
    /// the landing authority checks it against its own trusted keys.
    pub fn attest(&mut self, attestation: ApprovalAttestation) -> bool {
        if !self.reviewers().contains(&attestation.reviewer.as_str()) {
            return false;
        }
        match &mut self.approval {
            Approval::Approved { attestations, .. } if !attestations.contains(&attestation) => {
                attestations.push(attestation);
                true
            }
            _ => false,
        }
    }

    /// Every attestation recorded on the approval (empty unless approved).
    #[must_use]
    pub fn attestations(&self) -> &[ApprovalAttestation] {
        match &self.approval {
            Approval::Approved { attestations, .. } => attestations,
            Approval::Pending | Approval::Rejected { .. } => &[],
        }
    }

    /// Attach an approval carry-forward certificate across a rebase (§5.10).
    pub fn add_certificate(&mut self, cert: ApprovalCertificate) {
        if let Approval::Approved {
            ref mut certificates,
            ..
        } = self.approval
        {
            certificates.push(cert);
        }
    }

    /// Returns `true` if this submission is approved.
    #[must_use]
    pub fn is_approved(&self) -> bool {
        matches!(self.approval, Approval::Approved { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submission_id_round_trip() {
        let id = SubmissionId::new("sub-123");
        assert_eq!(id.as_str(), "sub-123");
        assert_eq!(id.to_string(), "sub-123");
        assert_eq!("sub-123".parse::<SubmissionId>().unwrap(), id);
    }

    #[test]
    fn submission_approval_flow() {
        let mut sub = Submission::new(
            SubmissionId::new("sub-1"),
            "Auth refactor",
            vec![ChangeId::new("c1"), ChangeId::new("c2")],
            "agent-alpha",
        );
        assert!(!sub.is_approved());
        assert_eq!(sub.approval, Approval::Pending);

        sub.approve("reviewer-beta");
        assert!(sub.is_approved());

        let cert = ApprovalCertificate {
            change_id: ChangeId::new("c1"),
            original_commit: CommitId::new("sha256:aaa"),
            rebased_commit: CommitId::new("sha256:bbb"),
            approved_by: "reviewer-beta".to_string(),
            proof_witness: "Tier-0: disjoint support".to_string(),
        };
        sub.add_certificate(cert.clone());

        if let Approval::Approved { certificates, .. } = &sub.approval {
            assert_eq!(certificates.len(), 1);
            assert_eq!(certificates[0], cert);
        } else {
            panic!("expected Approved status");
        }
    }

    fn sub() -> Submission {
        Submission::new(
            SubmissionId::new("sub-2"),
            "two-reviewer change",
            vec![ChangeId::new("c1")],
            "agent-alpha",
        )
    }

    #[test]
    fn approvals_accumulate_distinct_reviewers_in_order() {
        let mut s = sub();
        assert!(s.reviewers().is_empty());
        assert!(s.approve("alice"));
        assert!(s.approve("bob"));
        assert_eq!(s.reviewers(), vec!["alice", "bob"]);
    }

    #[test]
    fn approving_twice_counts_once() {
        let mut s = sub();
        assert!(s.approve("alice"));
        assert!(!s.approve("alice"));
        assert!(s.approve("bob"));
        assert!(!s.approve("bob"));
        assert!(!s.approve("alice"));
        assert_eq!(s.reviewers(), vec!["alice", "bob"]);
    }

    #[test]
    fn approval_after_rejection_starts_fresh() {
        let mut s = sub();
        s.approval = Approval::Rejected {
            reason: "needs tests".to_owned(),
        };
        assert!(s.reviewers().is_empty());
        assert!(s.approve("carol"));
        assert_eq!(s.reviewers(), vec!["carol"]);
    }

    #[test]
    fn later_approvals_keep_carry_forward_certificates() {
        let mut s = sub();
        s.approve("alice");
        s.add_certificate(ApprovalCertificate {
            change_id: ChangeId::new("c1"),
            original_commit: CommitId::new("sha256:aaa"),
            rebased_commit: CommitId::new("sha256:bbb"),
            approved_by: "alice".to_owned(),
            proof_witness: "identity".to_owned(),
        });
        s.approve("bob");
        let Approval::Approved { certificates, .. } = &s.approval else {
            panic!("expected Approved");
        };
        assert_eq!(certificates.len(), 1);
    }

    #[test]
    fn pre_adr_0015_json_loads_as_single_approval() {
        let legacy = r#"{"id":"sub-9","title":"t","changes":["c1"],"author":"a",
            "approval":{"Approved":{"reviewer":"alice","certificates":[]}}}"#;
        let s: Submission = serde_json::from_str(legacy).unwrap();
        assert_eq!(s.reviewers(), vec!["alice"]);
    }

    #[test]
    fn deserialized_duplicate_reviewers_count_once() {
        let forged = r#"{"id":"sub-9","title":"t","changes":["c1"],"author":"a",
            "approval":{"Approved":{"reviewer":"alice","co_reviewers":["alice","bob","bob"],
            "certificates":[]}}}"#;
        let s: Submission = serde_json::from_str(forged).unwrap();
        assert_eq!(s.reviewers(), vec!["alice", "bob"]);
    }

    fn attestation(reviewer: &str, seed: u8) -> ApprovalAttestation {
        let s = sub();
        let st = crate::ApprovalStatement::new(&s, &[], reviewer);
        crate::SigningKey::from_seed([seed; 32]).attest(&st)
    }

    #[test]
    fn attestations_need_a_recorded_approval() {
        let mut s = sub();
        assert!(
            !s.attest(attestation("alice", 1)),
            "pending: nothing to attest"
        );
        s.approve("alice");
        assert!(!s.attest(attestation("bob", 2)), "bob never approved");
        assert!(s.attest(attestation("alice", 1)));
        assert!(!s.attest(attestation("alice", 1)), "stored once");
        assert!(
            s.attest(attestation("alice", 3)),
            "a second key is a new attestation"
        );
        assert_eq!(s.attestations().len(), 2);
    }

    #[test]
    fn unsigned_approval_serializes_without_attestations_and_round_trips_signed() {
        let mut s = sub();
        s.approve("alice");
        let json = serde_json::to_string(&s).unwrap();
        assert!(!json.contains("attestations"), "{json}");
        s.attest(attestation("alice", 1));
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("attestations"), "{json}");
        let back: Submission = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn rejection_drops_attestations() {
        let mut s = sub();
        s.approve("alice");
        s.attest(attestation("alice", 1));
        s.approval = Approval::Rejected {
            reason: "no".to_owned(),
        };
        assert!(s.attestations().is_empty());
    }

    #[test]
    fn single_approval_serializes_without_co_reviewers() {
        let mut s = sub();
        s.approve("alice");
        let json = serde_json::to_string(&s).unwrap();
        assert!(!json.contains("co_reviewers"), "{json}");
        s.approve("bob");
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains(r#""co_reviewers":["bob"]"#), "{json}");
        let back: Submission = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s);
    }
}
