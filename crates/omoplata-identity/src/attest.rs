//! Attested approvals (ADR-0018): ed25519 signatures that bind a reviewer's
//! approval to the exact content they reviewed.
//!
//! An [`Approval`](crate::Approval) records reviewer *names*, and a name is
//! whatever the client typed after `--by`. That is fine inside one trusted
//! repository, but a remote landing authority (ADR-0010, ADR-0017) cannot tell
//! a real approval from a forged one. An [`ApprovalAttestation`] closes that
//! gap: the reviewer signs an [`ApprovalStatement`] (submission, author, every
//! change with its tip commit, reviewer name) with a [`SigningKey`] only they
//! hold, and the authority checks the signature against the public keys *it*
//! trusts for that name.
//!
//! The statement names content-addressed tip commits, so an attestation is
//! valid only for the content that was reviewed: amending or rebasing a change
//! after approval makes its attestation stale, and a stale attestation simply
//! does not verify. Nothing here decides whether a queue *requires*
//! attestation; that is the queue policy's job (`omoplata-work`).

use std::fmt;
use std::str::FromStr;

use ed25519_dalek::{Signature, Signer};
use serde::{Deserialize, Serialize};

use crate::{ChangeId, CommitId, Submission};

/// The domain separator signed into every statement, so an approval signature
/// can never be replayed as a signature over anything else.
pub const APPROVAL_DOMAIN: &str = "omoplata-approval-v1";

/// The text prefix of a public key (`ed25519:<64 hex digits>`).
pub const PUBLIC_KEY_PREFIX: &str = "ed25519:";

/// The text prefix of a secret key file (`omoplata-ed25519-secret:<64 hex>`).
pub const SECRET_KEY_PREFIX: &str = "omoplata-ed25519-secret:";

/// Errors parsing keys and signatures.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KeyError {
    /// The text does not start with the expected prefix.
    #[error("expected a key starting with `{0}`")]
    Prefix(&'static str),
    /// The hex body is malformed or has the wrong length.
    #[error("malformed hex: expected {0} hex digits")]
    Hex(usize),
    /// The bytes are not a valid ed25519 public key.
    #[error("not a valid ed25519 public key")]
    InvalidPublicKey,
    /// The operating system's random source failed.
    #[error("could not read OS randomness: {0}")]
    Random(String),
}

fn to_hex(bytes: &[u8]) -> String {
    use fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

fn from_hex<const N: usize>(text: &str) -> Result<[u8; N], KeyError> {
    let text = text.trim();
    if text.len() != N * 2 || !text.is_ascii() {
        return Err(KeyError::Hex(N * 2));
    }
    let mut out = [0u8; N];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte =
            u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).map_err(|_| KeyError::Hex(N * 2))?;
    }
    Ok(out)
}

/// An ed25519 public key a reviewer is known by, written `ed25519:<hex>`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PublicKey([u8; 32]);

impl PublicKey {
    fn verifying_key(self) -> Option<ed25519_dalek::VerifyingKey> {
        ed25519_dalek::VerifyingKey::from_bytes(&self.0).ok()
    }

    /// Whether `signature` is this key's signature over `message`.
    ///
    /// Uses strict verification, so a signature is never accepted under a
    /// weak (small-order) key or with a malleated encoding.
    #[must_use]
    pub fn verifies(self, message: &[u8], signature: &SignatureHex) -> bool {
        let Some(key) = self.verifying_key() else {
            return false;
        };
        let sig = Signature::from_bytes(&signature.0);
        key.verify_strict(message, &sig).is_ok()
    }
}

impl fmt::Display for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{PUBLIC_KEY_PREFIX}{}", to_hex(&self.0))
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl FromStr for PublicKey {
    type Err = KeyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let body = s
            .trim()
            .strip_prefix(PUBLIC_KEY_PREFIX)
            .ok_or(KeyError::Prefix(PUBLIC_KEY_PREFIX))?;
        let bytes = from_hex::<32>(body)?;
        let key = Self(bytes);
        let vk = key.verifying_key().ok_or(KeyError::InvalidPublicKey)?;
        if vk.is_weak() {
            return Err(KeyError::InvalidPublicKey);
        }
        Ok(key)
    }
}

impl Serialize for PublicKey {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for PublicKey {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// A 64-byte ed25519 signature, serialized as 128 hex digits.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct SignatureHex([u8; 64]);

impl fmt::Display for SignatureHex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&to_hex(&self.0))
    }
}

impl fmt::Debug for SignatureHex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl FromStr for SignatureHex {
    type Err = KeyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        from_hex::<64>(s).map(Self)
    }
}

impl Serialize for SignatureHex {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for SignatureHex {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// A reviewer's secret signing key. Never serialized; written to a key file
/// with [`to_file_text`](Self::to_file_text) and read back with
/// [`from_file_text`](Self::from_file_text).
pub struct SigningKey(ed25519_dalek::SigningKey);

impl SigningKey {
    /// Generate a fresh key from the operating system's random source.
    ///
    /// # Errors
    ///
    /// [`KeyError::Random`] when the OS random source is unavailable.
    pub fn generate() -> Result<Self, KeyError> {
        let mut seed = [0u8; 32];
        getrandom::getrandom(&mut seed).map_err(|e| KeyError::Random(e.to_string()))?;
        let key = ed25519_dalek::SigningKey::from_bytes(&seed);
        seed.fill(0);
        Ok(Self(key))
    }

    /// A key from a fixed 32-byte seed (tests and deterministic fixtures).
    #[must_use]
    pub fn from_seed(seed: [u8; 32]) -> Self {
        Self(ed25519_dalek::SigningKey::from_bytes(&seed))
    }

    /// The public half, which reviewers register with a landing authority.
    #[must_use]
    pub fn public_key(&self) -> PublicKey {
        PublicKey(self.0.verifying_key().to_bytes())
    }

    /// The key-file text: `omoplata-ed25519-secret:<hex>` and a newline.
    #[must_use]
    pub fn to_file_text(&self) -> String {
        format!("{SECRET_KEY_PREFIX}{}\n", to_hex(&self.0.to_bytes()))
    }

    /// Parse key-file text written by [`to_file_text`](Self::to_file_text).
    ///
    /// # Errors
    ///
    /// [`KeyError::Prefix`] or [`KeyError::Hex`] when the text is not a key file.
    pub fn from_file_text(text: &str) -> Result<Self, KeyError> {
        let body = text
            .trim()
            .strip_prefix(SECRET_KEY_PREFIX)
            .ok_or(KeyError::Prefix(SECRET_KEY_PREFIX))?;
        Ok(Self::from_seed(from_hex::<32>(body)?))
    }

    /// Sign `statement` as its reviewer, producing the attestation to attach
    /// to the submission.
    #[must_use]
    pub fn attest(&self, statement: &ApprovalStatement) -> ApprovalAttestation {
        let sig = self.0.sign(&statement.to_bytes());
        ApprovalAttestation {
            reviewer: statement.reviewer.clone(),
            key: self.public_key(),
            signature: SignatureHex(sig.to_bytes()),
        }
    }
}

impl fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SigningKey({})", self.public_key())
    }
}

/// What a reviewer signs: this submission, by this author, with exactly these
/// change tips, approved by this reviewer.
///
/// Every field that a forger could profit from changing is signed: the
/// submission id (no replay onto another submission), the author (so author
/// exclusion can't be dodged by renaming the author), each change with its
/// content-addressed tip (so the approval covers exactly the reviewed
/// content), and the reviewer's own name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ApprovalStatement {
    domain: &'static str,
    /// The submission approved.
    pub submission: String,
    /// The submission's recorded author.
    pub author: String,
    /// Each change in submission order with its tip commit (`None` when the
    /// change has no recorded tip).
    pub changes: Vec<(ChangeId, Option<CommitId>)>,
    /// The reviewer approving.
    pub reviewer: String,
}

impl ApprovalStatement {
    /// The statement `reviewer` signs for `submission`, whose changes have the
    /// given `tips`. Changes missing from `tips` are signed with no tip.
    #[must_use]
    pub fn new(submission: &Submission, tips: &[(ChangeId, CommitId)], reviewer: &str) -> Self {
        let changes = submission
            .changes
            .iter()
            .map(|c| {
                let tip = tips.iter().find(|(id, _)| id == c).map(|(_, t)| t.clone());
                (c.clone(), tip)
            })
            .collect();
        Self {
            domain: APPROVAL_DOMAIN,
            submission: submission.id.to_string(),
            author: submission.author.clone(),
            changes,
            reviewer: reviewer.to_owned(),
        }
    }

    /// The canonical bytes signed: compact JSON of the statement, whose field
    /// order is fixed by this struct and whose strings are escaped, so two
    /// different statements never encode to the same bytes.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        // Serializing plain strings and tuples cannot fail.
        serde_json::to_vec(self).unwrap_or_default()
    }
}

/// One reviewer's signature over an [`ApprovalStatement`], stored on the
/// submission next to the approval it attests.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ApprovalAttestation {
    /// The reviewer who signed.
    pub reviewer: String,
    /// The key that signed. It proves nothing on its own: an authority counts
    /// the attestation only if it trusts this key *for this reviewer*.
    pub key: PublicKey,
    /// The signature over the statement's canonical bytes.
    pub signature: SignatureHex,
}

impl ApprovalAttestation {
    /// Whether this attestation is a valid signature, by its key, over
    /// `statement`, and names the same reviewer.
    #[must_use]
    pub fn verifies(&self, statement: &ApprovalStatement) -> bool {
        self.reviewer == statement.reviewer
            && self.key.verifies(&statement.to_bytes(), &self.signature)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SubmissionId;

    fn sub() -> Submission {
        Submission::new(
            SubmissionId::new("sub-1"),
            "t",
            vec![ChangeId::new("c1"), ChangeId::new("c2")],
            "agent-a",
        )
    }

    fn tips() -> Vec<(ChangeId, CommitId)> {
        vec![
            (ChangeId::new("c1"), CommitId::new("sha256:aaa")),
            (ChangeId::new("c2"), CommitId::new("sha256:bbb")),
        ]
    }

    fn key(n: u8) -> SigningKey {
        SigningKey::from_seed([n; 32])
    }

    #[test]
    fn signed_statement_verifies() {
        let st = ApprovalStatement::new(&sub(), &tips(), "alice");
        let att = key(1).attest(&st);
        assert_eq!(att.key, key(1).public_key());
        assert!(att.verifies(&st));
    }

    #[test]
    fn changed_tip_invalidates_the_attestation() {
        let st = ApprovalStatement::new(&sub(), &tips(), "alice");
        let att = key(1).attest(&st);
        let mut moved = tips();
        moved[1].1 = CommitId::new("sha256:ccc");
        assert!(!att.verifies(&ApprovalStatement::new(&sub(), &moved, "alice")));
    }

    #[test]
    fn changed_author_or_submission_invalidates_the_attestation() {
        let st = ApprovalStatement::new(&sub(), &tips(), "alice");
        let att = key(1).attest(&st);
        let mut renamed = sub();
        renamed.author = "someone-else".to_owned();
        assert!(!att.verifies(&ApprovalStatement::new(&renamed, &tips(), "alice")));
        let mut other = sub();
        other.id = SubmissionId::new("sub-2");
        assert!(!att.verifies(&ApprovalStatement::new(&other, &tips(), "alice")));
    }

    #[test]
    fn attestation_cannot_be_relabelled_to_another_reviewer() {
        let st = ApprovalStatement::new(&sub(), &tips(), "alice");
        let mut att = key(1).attest(&st);
        att.reviewer = "bob".to_owned();
        assert!(!att.verifies(&ApprovalStatement::new(&sub(), &tips(), "bob")));
        assert!(!att.verifies(&st));
    }

    #[test]
    fn key_swap_fails() {
        let st = ApprovalStatement::new(&sub(), &tips(), "alice");
        let mut att = key(1).attest(&st);
        att.key = key(2).public_key();
        assert!(!att.verifies(&st));
    }

    #[test]
    fn missing_tip_is_signed_as_none_and_differs_from_present() {
        let st = ApprovalStatement::new(&sub(), &tips()[..1], "alice");
        assert_eq!(st.changes[1], (ChangeId::new("c2"), None));
        let att = key(1).attest(&st);
        assert!(!att.verifies(&ApprovalStatement::new(&sub(), &tips(), "alice")));
    }

    #[test]
    fn statement_bytes_are_domain_separated() {
        let st = ApprovalStatement::new(&sub(), &tips(), "alice");
        let text = String::from_utf8(st.to_bytes()).unwrap();
        assert!(
            text.starts_with(r#"{"domain":"omoplata-approval-v1""#),
            "{text}"
        );
    }

    #[test]
    fn keys_round_trip_through_text() {
        let k = key(7);
        let back = SigningKey::from_file_text(&k.to_file_text()).unwrap();
        assert_eq!(back.public_key(), k.public_key());
        let pk: PublicKey = k.public_key().to_string().parse().unwrap();
        assert_eq!(pk, k.public_key());
        assert!(pk.to_string().starts_with("ed25519:"));
        assert_eq!(pk.to_string().len(), "ed25519:".len() + 64);
    }

    #[test]
    fn generated_keys_differ() {
        let a = SigningKey::generate().unwrap();
        let b = SigningKey::generate().unwrap();
        assert_ne!(a.public_key(), b.public_key());
    }

    #[test]
    fn malformed_keys_are_refused() {
        assert_eq!(
            "abcd".parse::<PublicKey>(),
            Err(KeyError::Prefix(PUBLIC_KEY_PREFIX))
        );
        assert_eq!("ed25519:zz".parse::<PublicKey>(), Err(KeyError::Hex(64)));
        // The identity point is a weak (small-order) key.
        let mut weak = String::from("ed25519:01");
        weak.push_str(&"00".repeat(31));
        assert_eq!(weak.parse::<PublicKey>(), Err(KeyError::InvalidPublicKey));
        assert!(SigningKey::from_file_text("ed25519:00").is_err());
        assert!("00".parse::<SignatureHex>().is_err());
    }

    #[test]
    fn attestation_serde_round_trip() {
        let st = ApprovalStatement::new(&sub(), &tips(), "alice");
        let att = key(3).attest(&st);
        let json = serde_json::to_string(&att).unwrap();
        let back: ApprovalAttestation = serde_json::from_str(&json).unwrap();
        assert_eq!(back, att);
        assert!(back.verifies(&st));
    }

    #[test]
    fn debug_of_signing_key_shows_only_the_public_half() {
        let k = key(9);
        let dbg = format!("{k:?}");
        assert!(dbg.contains(&k.public_key().to_string()));
        assert!(!dbg.contains(k.to_file_text().trim()));
    }
}
