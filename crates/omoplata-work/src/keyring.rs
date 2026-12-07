//! The reviewer keyring: which public keys a landing authority trusts for
//! which reviewer names (ADR-0018).
//!
//! The keyring is the **trust root** for attested approvals. It lives in the
//! authority's own `.omoplata/reviewers.json`, is changed only by
//! `omo reviewer add/remove` run against that repository, and is never sent by
//! `omo push` or `omo fetch`, so a client can't vouch for its own keys.
//!
//! [`AttestedReviewers`] is the only way a queue gate learns that a reviewer
//! is attested. It can only be built by [`AttestedReviewers::verify`], which
//! checks every signature against this keyring and the submission's current
//! tips, or as [`AttestedReviewers::none`]; there is no constructor that
//! takes a caller's word for it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use omoplata_identity::{ApprovalStatement, ChangeId, CommitId, PublicKey, Submission};
use omoplata_store::{atomic_write, Repository};
use serde::{Deserialize, Serialize};

use crate::WorkError;

/// Public keys trusted per reviewer name, persisted at
/// [`ReviewerKeyring::path_in`].
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewerKeyring {
    reviewers: BTreeMap<String, BTreeSet<PublicKey>>,
}

impl ReviewerKeyring {
    /// An empty keyring: trusts nobody.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The canonical keyring path: `.omoplata/reviewers.json`.
    #[must_use]
    pub fn path_in(repo: &Repository) -> PathBuf {
        repo.control_dir().join("reviewers.json")
    }

    /// Trust `key` for `reviewer`. Returns `true` if it was not trusted yet.
    ///
    /// # Errors
    ///
    /// [`WorkError::KeyTrustedForOther`] if the key already belongs to another
    /// reviewer: one key speaks for one person, or a single signer could count
    /// as two approvals.
    pub fn add(&mut self, reviewer: &str, key: PublicKey) -> Result<bool, WorkError> {
        if let Some(owner) = self.owner_of(key) {
            if owner != reviewer {
                return Err(WorkError::KeyTrustedForOther {
                    key: key.to_string(),
                    reviewer: owner.to_owned(),
                });
            }
        }
        Ok(self
            .reviewers
            .entry(reviewer.to_owned())
            .or_default()
            .insert(key))
    }

    /// Stop trusting `key` for `reviewer`, or every key of `reviewer` when
    /// `key` is `None`. Returns how many keys were removed.
    pub fn remove(&mut self, reviewer: &str, key: Option<PublicKey>) -> usize {
        let removed = match (self.reviewers.get_mut(reviewer), key) {
            (None, _) => 0,
            (Some(keys), Some(k)) => usize::from(keys.remove(&k)),
            (Some(keys), None) => {
                let n = keys.len();
                keys.clear();
                n
            }
        };
        self.reviewers.retain(|_, keys| !keys.is_empty());
        removed
    }

    /// Whether `key` is trusted to speak for `reviewer`.
    #[must_use]
    pub fn trusts(&self, reviewer: &str, key: PublicKey) -> bool {
        self.reviewers
            .get(reviewer)
            .is_some_and(|keys| keys.contains(&key))
    }

    /// The reviewer `key` is trusted for, if any.
    #[must_use]
    pub fn owner_of(&self, key: PublicKey) -> Option<&str> {
        self.reviewers
            .iter()
            .find(|(_, keys)| keys.contains(&key))
            .map(|(name, _)| name.as_str())
    }

    /// Every reviewer with their trusted keys, by name.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &BTreeSet<PublicKey>)> {
        self.reviewers.iter().map(|(n, k)| (n.as_str(), k))
    }

    /// Whether the keyring trusts nobody.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.reviewers.is_empty()
    }

    /// Persist the keyring to `path` as pretty JSON, crash-atomically.
    ///
    /// # Errors
    ///
    /// [`WorkError::Decode`] if serialization fails, [`WorkError::Store`] on
    /// filesystem failure.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), WorkError> {
        let json = serde_json::to_vec_pretty(self).map_err(|e| WorkError::Decode(e.to_string()))?;
        atomic_write(path.as_ref(), &json)?;
        Ok(())
    }

    /// Load a keyring from `path`. A missing file is an empty keyring.
    ///
    /// # Errors
    ///
    /// [`WorkError::Io`] on a filesystem failure other than "not found", or
    /// [`WorkError::Decode`] for invalid JSON or a malformed key.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, WorkError> {
        let path = path.as_ref();
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::new()),
            Err(source) => {
                return Err(WorkError::Io {
                    path: path.to_path_buf(),
                    source,
                })
            }
        };
        serde_json::from_slice(&bytes).map_err(|e| WorkError::Decode(e.to_string()))
    }

    /// Load the keyring of `repo`.
    ///
    /// # Errors
    ///
    /// As [`load`](Self::load).
    pub fn load_in(repo: &Repository) -> Result<Self, WorkError> {
        Self::load(Self::path_in(repo))
    }

    /// Locked, crash-atomic read-modify-write on the repository's keyring.
    ///
    /// # Errors
    ///
    /// [`WorkError::Store`] if the lock cannot be acquired, any error `f`
    /// returns, or [`WorkError::Io`]/[`WorkError::Decode`] from load/save.
    pub fn mutate_locked<F, T>(repo: &Repository, f: F) -> Result<T, WorkError>
    where
        F: FnOnce(&mut Self) -> Result<T, WorkError>,
    {
        let _guard = repo.lock()?;
        let path = Self::path_in(repo);
        let mut keyring = Self::load(&path)?;
        let out = f(&mut keyring)?;
        keyring.save(&path)?;
        Ok(out)
    }
}

/// The reviewers of one submission whose approval is **attested**: each has
/// an attestation that names them, is signed by a key the keyring trusts for
/// them, and verifies over the submission as it stands now (its id, author
/// and current change tips).
///
/// The set is a fact the authority derived, never input it was handed: the
/// only constructors are [`verify`](Self::verify) and [`none`](Self::none).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AttestedReviewers(BTreeSet<String>);

impl AttestedReviewers {
    /// No attested reviewers. A queue that requires attestation refuses
    /// against this.
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }

    /// Check every attestation on `submission` against `keyring`, with the
    /// submission's changes at `tips`.
    ///
    /// A reviewer counts only if they are on record as approving, and at
    /// least one of their attestations is signed by a key the keyring trusts
    /// for *that* name and verifies over the current statement. Forged,
    /// stale, relabelled and untrusted attestations are ignored, never fatal:
    /// they simply don't count.
    #[must_use]
    pub fn verify(
        submission: &Submission,
        tips: &[(ChangeId, CommitId)],
        keyring: &ReviewerKeyring,
    ) -> Self {
        let approvers = submission.reviewers();
        let mut out = BTreeSet::new();
        for att in submission.attestations() {
            if out.contains(&att.reviewer)
                || !approvers.contains(&att.reviewer.as_str())
                || !keyring.trusts(&att.reviewer, att.key)
            {
                continue;
            }
            let statement = ApprovalStatement::new(submission, tips, &att.reviewer);
            if att.verifies(&statement) {
                out.insert(att.reviewer.clone());
            }
        }
        Self(out)
    }

    /// Whether `reviewer`'s approval is attested.
    #[must_use]
    pub fn contains(&self, reviewer: &str) -> bool {
        self.0.contains(reviewer)
    }

    /// How many reviewers are attested.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether no reviewer is attested.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omoplata_identity::{SigningKey, SubmissionId};

    fn key(n: u8) -> SigningKey {
        SigningKey::from_seed([n; 32])
    }

    fn sub() -> Submission {
        Submission::new(
            SubmissionId::new("sub-1"),
            "t",
            vec![ChangeId::new("c1")],
            "author",
        )
    }

    fn tips() -> Vec<(ChangeId, CommitId)> {
        vec![(ChangeId::new("c1"), CommitId::new("sha256:aaa"))]
    }

    fn signed(sub: &mut Submission, reviewer: &str, k: &SigningKey) {
        sub.approve(reviewer);
        let st = ApprovalStatement::new(sub, &tips(), reviewer);
        sub.attest(k.attest(&st));
    }

    fn ring(entries: &[(&str, &SigningKey)]) -> ReviewerKeyring {
        let mut r = ReviewerKeyring::new();
        for (name, k) in entries {
            r.add(name, k.public_key()).unwrap();
        }
        r
    }

    #[test]
    fn trusted_signed_approval_is_attested() {
        let mut s = sub();
        signed(&mut s, "alice", &key(1));
        let att = AttestedReviewers::verify(&s, &tips(), &ring(&[("alice", &key(1))]));
        assert!(att.contains("alice"));
        assert_eq!(att.len(), 1);
    }

    #[test]
    fn untrusted_key_does_not_attest() {
        let mut s = sub();
        signed(&mut s, "alice", &key(1));
        assert!(AttestedReviewers::verify(&s, &tips(), &ReviewerKeyring::new()).is_empty());
        // A key trusted for *bob* doesn't vouch for alice.
        let att = AttestedReviewers::verify(&s, &tips(), &ring(&[("bob", &key(1))]));
        assert!(att.is_empty());
    }

    #[test]
    fn stale_attestation_does_not_attest() {
        let mut s = sub();
        signed(&mut s, "alice", &key(1));
        let moved = vec![(ChangeId::new("c1"), CommitId::new("sha256:bbb"))];
        let att = AttestedReviewers::verify(&s, &moved, &ring(&[("alice", &key(1))]));
        assert!(att.is_empty());
    }

    #[test]
    fn one_signer_cannot_attest_as_two_reviewers() {
        // mallory holds key 1, trusted for alice only, and signs as bob too.
        let mut s = sub();
        signed(&mut s, "alice", &key(1));
        signed(&mut s, "bob", &key(1));
        let att = AttestedReviewers::verify(&s, &tips(), &ring(&[("alice", &key(1))]));
        assert!(att.contains("alice"));
        assert!(!att.contains("bob"));
    }

    #[test]
    fn keyring_refuses_one_key_for_two_names() {
        let mut r = ring(&[("alice", &key(1))]);
        assert!(
            !r.add("alice", key(1).public_key()).unwrap(),
            "already trusted"
        );
        assert!(matches!(
            r.add("bob", key(1).public_key()),
            Err(WorkError::KeyTrustedForOther { .. })
        ));
    }

    #[test]
    fn keyring_remove_one_or_all_and_drops_empty_entries() {
        let mut r = ring(&[("alice", &key(1)), ("alice", &key(2)), ("bob", &key(3))]);
        assert_eq!(r.remove("alice", Some(key(1).public_key())), 1);
        assert!(r.trusts("alice", key(2).public_key()));
        assert_eq!(r.remove("alice", None), 1);
        assert!(!r.trusts("alice", key(2).public_key()));
        assert_eq!(r.entries().count(), 1);
        assert_eq!(r.remove("nobody", None), 0);
    }

    #[test]
    fn keyring_persists_and_missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reviewers.json");
        assert!(ReviewerKeyring::load(&path).unwrap().is_empty());
        let r = ring(&[("alice", &key(1))]);
        r.save(&path).unwrap();
        assert_eq!(ReviewerKeyring::load(&path).unwrap(), r);
    }

    #[test]
    fn attestation_without_recorded_approval_does_not_count() {
        // Hand-edited JSON could carry an attestation for someone who is not
        // among the approvers; it must not count.
        let mut s = sub();
        signed(&mut s, "alice", &key(1));
        let json = serde_json::to_string(&s).unwrap().replace(
            r#""reviewer":"alice","certificates""#,
            r#""reviewer":"zed","certificates""#,
        );
        let forged: Submission = serde_json::from_str(&json).unwrap();
        assert_eq!(forged.reviewers(), vec!["zed"]);
        let att = AttestedReviewers::verify(&forged, &tips(), &ring(&[("alice", &key(1))]));
        assert!(att.is_empty());
    }
}
