//! The Merge Queue and submission landing — design doc §5.10.
//!
//! **Landing is the merge queue (v1).** `land` enqueues an approved [`Submission`].
//! The queue gates on approvals-per-policy plus dynamic validation (§3 P9);
//! landing is the `Draft -> Public` phase transition (§3 P5, §5.3).
//!
//! Batching by Tier 0: pairwise-disjoint changes batch, test as one, and land
//! in parallel; overlapping changes serialize with commutation checks.
//!
//! # Named queues (ADR-0009)
//!
//! A repository can carry any number of **named landing queues**, each with its
//! own [`QueuePolicy`]: a P9 validator command, an approval requirement, and a
//! carried-conflict rule. This is the release-line story: what a git shop
//! models as a `release/*` branch plus branch-filtered CI is here a *policy
//! object* attached to the landing gate — validation runs **before** the
//! `Draft -> Public` transition, in-band, not after a merge commit exists.
//! A change is landed *into a queue*; landing the same change into a second
//! queue is the backport story, with change identity preserved (one change
//! object, two landings, no cherry-pick fork).
//!
//! The queue named `trunk` always exists implicitly ([`QueuePolicy::trunk`]):
//! permissive about carried conflict values (the fleet keeps landing; §5.4)
//! and validator-free unless registered explicitly with a stricter policy.
//! Landing into `trunk` writes the legacy `public/<change>` refs; every other
//! queue lands at `public/<queue>/<change>`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use omoplata_algebra::{diff, Doc, Hunk, Patch};
use omoplata_identity::{
    extract_definitions, parses_cleanly, ChangeGraph, ChangeId, CommitId, Definition,
    DefinitionKind, Phase, Submission, SubmissionId,
};
use omoplata_store::{atomic_write, Repository};
use serde::{Deserialize, Serialize};

use crate::error::WorkError;
use crate::keyring::{AttestedReviewers, ReviewerKeyring};
use crate::oplog::{OpKind, OpLog};

/// The support token for a whole non-Rust (or unparseable) file that changed
/// relative to base — it intersects any other change to the same path, so any
/// two edits to such a file conservatively overlap.
pub const WHOLE_FILE_SUPPORT: &str = "\u{0}whole-file";

/// The **support** of an edit at definition granularity (§5.10 Tier-0): the
/// kind-qualified paths of definitions added, removed, or whose own body
/// changed between `base` and `new` (e.g. `fn priority_of`, `impl Q`).
///
/// An `impl`/`mod`/`trait` container is compared by its **shell** — its header
/// (through the opening `{`) plus its footer (the closing `}` onward), ignoring
/// everything between. Its members are separate entries (`fn Q::len`), so two
/// edits adding different methods to the same `impl` have disjoint support and
/// batch, while a change to the container's own signature (generics, bounds,
/// `for` type) is still caught. Every other definition — `fn`, `struct`,
/// `enum`, `const`, … — is compared by its full text.
///
/// Kind-qualifying the key keeps a `struct Q` and an `impl Q` distinct.
///
/// Returns `None` when either side does not parse cleanly; the caller then
/// treats the whole file as opaque ([`WHOLE_FILE_SUPPORT`]).
#[must_use]
pub fn rust_support(base: &str, new: &str) -> Option<BTreeSet<String>> {
    if !parses_cleanly(base).unwrap_or(false) || !parses_cleanly(new).unwrap_or(false) {
        return None;
    }
    let base_eff = effective_texts(base, &extract_definitions(base).ok()?);
    let new_eff = effective_texts(new, &extract_definitions(new).ok()?);

    let mut support = BTreeSet::new();
    for (key, text) in &new_eff {
        // Added (absent in base) or modified (own text changed).
        if base_eff.get(key) != Some(text) {
            support.insert(key.clone());
        }
    }
    for key in base_eff.keys() {
        if !new_eff.contains_key(key) {
            support.insert(key.clone()); // removed
        }
    }
    Some(support)
}

/// Each definition's comparison text, keyed by `"<kind> <path>"`. Containers
/// (`impl`/`mod`/`trait`) reduce to their shell so member churn does not read
/// as a container change; every other definition uses its full text.
fn effective_texts(src: &str, defs: &[Definition]) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for d in defs {
        let text = src.get(d.byte_range.clone()).unwrap_or("");
        let effective = match d.kind {
            DefinitionKind::Impl | DefinitionKind::Module | DefinitionKind::Trait => {
                container_shell(text)
            }
            _ => text.to_owned(),
        };
        map.insert(format!("{} {}", d.kind.label(), d.path), effective);
    }
    map
}

/// A container's shell: its header up to and including the opening `{`, plus
/// its footer from the closing `}` — everything between (its members) elided,
/// so adding or removing members leaves the shell unchanged.
fn container_shell(text: &str) -> String {
    match (text.find('{'), text.rfind('}')) {
        (Some(open), Some(close)) if close >= open => {
            format!("{}{}", &text[..=open], &text[close..])
        }
        _ => text.to_owned(),
    }
}

/// The policy of one named landing queue (ADR-0009).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuePolicy {
    /// The queue's unique name (e.g. `trunk`, `release-1.2`).
    pub name: String,
    /// Optional human description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// P9 dynamic-validation command, run against the materialized content of
    /// a submission before it may land. `{}` is substituted with the
    /// materialized directory; without a placeholder the directory is appended.
    /// `None` = no validation gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validate: Option<String>,
    /// Whether landing requires the submission to be approved. Waivable for
    /// experimental queues. When `false`, the threshold, named reviewers and
    /// author exclusion below are ignored.
    #[serde(default = "default_true")]
    pub require_approval: bool,
    /// How many **distinct** reviewers must approve (ADR-0015). `1` is the
    /// pre-ADR-0015 single-approval rule; `0` is treated as `1`.
    #[serde(default = "default_min_approvals", skip_serializing_if = "is_one")]
    pub min_approvals: u32,
    /// Reviewers who must each be among the approvers (ADR-0015), on top of
    /// the threshold. A named reviewer's approval also counts toward it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_reviewers: Vec<String>,
    /// Whether the submission's own author is barred from approving it toward
    /// this queue (ADR-0015): their approval is recorded but never counts, and
    /// naming them as a required reviewer can never be satisfied.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exclude_author: bool,
    /// Whether only **attested** approvals count (ADR-0018): an approval
    /// counts toward the threshold, and satisfies a named reviewer, only when
    /// the reviewer signed the submission's current content with a key this
    /// repository's [`ReviewerKeyring`] trusts for them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_attested: bool,
    /// Whether a submission whose content still **carries conflict values**
    /// (§5.4 marker blocks) may land in this queue. `trunk` defaults to
    /// permissive — the fleet keeps landing while a conflict awaits its
    /// resolution — while registered queues default to strict, the right
    /// posture for a release line.
    #[serde(default)]
    pub allow_carried: bool,
}

fn default_true() -> bool {
    true
}

const fn default_min_approvals() -> u32 {
    1
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde's skip_serializing_if signature
const fn is_one(n: &u32) -> bool {
    *n == 1
}

/// Why a submission does not satisfy a queue's approval policy (ADR-0015).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalShortfall {
    /// Nobody has approved the submission (pending or rejected).
    NotApproved,
    /// Fewer distinct eligible reviewers approved than the queue requires.
    TooFewApprovals {
        /// Approvals that count toward the threshold.
        counted: usize,
        /// The queue's threshold.
        required: usize,
        /// Whether some recorded approval did not count because it was the
        /// author's own.
        author_excluded: bool,
        /// How many otherwise-eligible approvals did not count because the
        /// queue requires attestation and they are not attested (ADR-0018).
        unattested: usize,
    },
    /// Named reviewers whose approval the queue requires and that is missing
    /// (or, with author exclusion, that is the author's own).
    MissingReviewers(Vec<String>),
    /// Named reviewers who approved but whose approval the queue can't count
    /// because it is not attested (ADR-0018), plus any who did not approve.
    MissingAttestedReviewers(Vec<String>),
}

impl std::fmt::Display for ApprovalShortfall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotApproved => f.write_str("it has no approval"),
            Self::TooFewApprovals {
                counted,
                required,
                author_excluded,
                unattested,
            } => {
                write!(f, "it has {counted} of {required} required approvals")?;
                if *author_excluded {
                    f.write_str(" (the author's own approval does not count)")?;
                }
                if *unattested > 0 {
                    write!(
                        f,
                        " ({unattested} approval{} not attested by a trusted key)",
                        if *unattested == 1 { " is" } else { "s are" }
                    )?;
                }
                Ok(())
            }
            Self::MissingReviewers(names) => {
                write!(f, "it still needs approval from {}", names.join(", "))
            }
            Self::MissingAttestedReviewers(names) => write!(
                f,
                "it still needs attested approval from {}",
                names.join(", ")
            ),
        }
    }
}

impl QueuePolicy {
    /// The implicit `trunk` queue: approval required, no validator,
    /// carried conflict values allowed (§5.4 — landing throughput must not
    /// wait on resolution latency).
    #[must_use]
    pub fn trunk() -> Self {
        Self {
            name: "trunk".to_owned(),
            description: Some("the implicit fleet trunk".to_owned()),
            validate: None,
            require_approval: true,
            min_approvals: 1,
            required_reviewers: Vec::new(),
            exclude_author: false,
            require_attested: false,
            allow_carried: true,
        }
    }

    /// The approval threshold this policy enforces: at least one.
    #[must_use]
    pub fn effective_min_approvals(&self) -> usize {
        usize::try_from(self.min_approvals.max(1)).unwrap_or(usize::MAX)
    }

    /// The approval gate with no attestation evidence: exactly
    /// [`check_approval_with`](Self::check_approval_with) given
    /// [`AttestedReviewers::none`]. Fail-closed: a queue that requires
    /// attestation refuses every submission here.
    ///
    /// # Errors
    ///
    /// As [`check_approval_with`](Self::check_approval_with).
    pub fn check_approval(&self, submission: &Submission) -> Result<(), ApprovalShortfall> {
        self.check_approval_with(submission, &AttestedReviewers::none())
    }

    /// The approval gate every landing path runs (ADR-0015, ADR-0018).
    ///
    /// Passes when the policy waives approval, or when the submission is
    /// approved by at least [`effective_min_approvals`](Self::effective_min_approvals)
    /// distinct **counted** reviewers and every
    /// [`required_reviewers`](Self::required_reviewers) entry is counted. A
    /// reviewer is counted when they approved, are eligible (not the author
    /// under [`exclude_author`](Self::exclude_author)) and, when the queue
    /// sets [`require_attested`](Self::require_attested), are in `attested`.
    /// Without `require_attested`, `attested` is ignored. Machine-checked
    /// twin: `verus/omoplata_approval_model.rs` (A1-A6) and
    /// `verus/omoplata_attestation_model.rs` (A7-A13).
    ///
    /// # Errors
    ///
    /// The first unmet requirement, checked in the order: any approval,
    /// threshold, named reviewers.
    pub fn check_approval_with(
        &self,
        submission: &Submission,
        attested: &AttestedReviewers,
    ) -> Result<(), ApprovalShortfall> {
        if !self.require_approval {
            return Ok(());
        }
        if !submission.is_approved() {
            return Err(ApprovalShortfall::NotApproved);
        }
        let reviewers = submission.reviewers();
        let eligible = |r: &str| !self.exclude_author || r != submission.author;
        let vouched = |r: &str| !self.require_attested || attested.contains(r);
        let eligible_count = reviewers.iter().filter(|r| eligible(r)).count();
        let counted = reviewers
            .iter()
            .filter(|r| eligible(r) && vouched(r))
            .count();
        let required = self.effective_min_approvals();
        if counted < required {
            return Err(ApprovalShortfall::TooFewApprovals {
                counted,
                required,
                author_excluded: eligible_count < reviewers.len(),
                unattested: eligible_count - counted,
            });
        }
        let missing: Vec<String> = self
            .required_reviewers
            .iter()
            .filter(|name| !(reviewers.contains(&name.as_str()) && eligible(name) && vouched(name)))
            .cloned()
            .collect();
        if missing.is_empty() {
            Ok(())
        } else if self.require_attested {
            Err(ApprovalShortfall::MissingAttestedReviewers(missing))
        } else {
            Err(ApprovalShortfall::MissingReviewers(missing))
        }
    }

    /// [`check_approval`](Self::check_approval) as a [`WorkError`]: a plain
    /// [`WorkError::SubmissionNotApproved`] when nobody approved, else
    /// [`WorkError::ApprovalPolicyUnmet`] naming what is missing.
    ///
    /// # Errors
    ///
    /// As above, when the gate does not pass.
    pub fn require_approved(&self, submission: &Submission) -> Result<(), WorkError> {
        self.require_approved_with(submission, &AttestedReviewers::none())
    }

    /// [`check_approval_with`](Self::check_approval_with) as a [`WorkError`].
    ///
    /// # Errors
    ///
    /// As [`require_approved`](Self::require_approved).
    pub fn require_approved_with(
        &self,
        submission: &Submission,
        attested: &AttestedReviewers,
    ) -> Result<(), WorkError> {
        match self.check_approval_with(submission, attested) {
            Ok(()) => Ok(()),
            Err(ApprovalShortfall::NotApproved) => {
                Err(WorkError::SubmissionNotApproved(submission.id.to_string()))
            }
            Err(shortfall) => Err(WorkError::ApprovalPolicyUnmet {
                submission: submission.id.to_string(),
                queue: self.name.clone(),
                shortfall: shortfall.to_string(),
            }),
        }
    }

    /// The attestation evidence this policy's gate needs for `submission`
    /// whose changes have the tips recorded in `change_graph`: verified
    /// against `keyring` when the policy requires attestation, and
    /// [`AttestedReviewers::none`] (never consulted) otherwise.
    #[must_use]
    pub fn attested_reviewers(
        &self,
        submission: &Submission,
        change_graph: &ChangeGraph,
        keyring: &ReviewerKeyring,
    ) -> AttestedReviewers {
        if !self.require_attested || !self.require_approval {
            return AttestedReviewers::none();
        }
        let tips: Vec<(ChangeId, CommitId)> = submission
            .changes
            .iter()
            .filter_map(|c| change_graph.tip(c).map(|t| (c.clone(), t.clone())))
            .collect();
        AttestedReviewers::verify(submission, &tips, keyring)
    }
}

/// The set of registered landing queues, persisted in the shared `.omoplata`.
///
/// Mirrors [`WorkspaceRegistry`](crate::WorkspaceRegistry): pretty JSON at
/// [`QueueRegistry::path_in`], crash-atomic writes, and mutation only under the
/// repository lock via [`mutate_locked`](QueueRegistry::mutate_locked).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueRegistry {
    queues: Vec<QueuePolicy>,
}

impl QueueRegistry {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The canonical registry path: `.omoplata/queues.json`.
    #[must_use]
    pub fn path_in(repo: &Repository) -> PathBuf {
        repo.control_dir().join("queues.json")
    }

    /// Every registered queue, in registration order.
    #[must_use]
    pub fn queues(&self) -> &[QueuePolicy] {
        &self.queues
    }

    /// Borrow a registered queue by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&QueuePolicy> {
        self.queues.iter().find(|q| q.name == name)
    }

    /// Resolve a queue name to its policy: a registered policy wins; the name
    /// `trunk` falls back to the implicit [`QueuePolicy::trunk`] (so `trunk`
    /// can be re-registered with a stricter policy).
    ///
    /// # Errors
    ///
    /// [`WorkError::UnknownQueue`] for an unregistered non-`trunk` name.
    pub fn resolve(&self, name: &str) -> Result<QueuePolicy, WorkError> {
        if let Some(q) = self.get(name) {
            return Ok(q.clone());
        }
        if name == "trunk" {
            return Ok(QueuePolicy::trunk());
        }
        Err(WorkError::UnknownQueue(name.to_owned()))
    }

    /// Register a queue.
    ///
    /// # Errors
    ///
    /// [`WorkError::QueueExists`] if a queue with the same name is registered.
    pub fn add(&mut self, policy: QueuePolicy) -> Result<&QueuePolicy, WorkError> {
        if self.get(&policy.name).is_some() {
            return Err(WorkError::QueueExists(policy.name));
        }
        self.queues.push(policy);
        let idx = self.queues.len() - 1;
        Ok(&self.queues[idx])
    }

    /// Remove a queue by name, returning it.
    ///
    /// # Errors
    ///
    /// [`WorkError::UnknownQueue`] if no queue with `name` is registered.
    pub fn remove(&mut self, name: &str) -> Result<QueuePolicy, WorkError> {
        let idx = self
            .queues
            .iter()
            .position(|q| q.name == name)
            .ok_or_else(|| WorkError::UnknownQueue(name.to_owned()))?;
        Ok(self.queues.remove(idx))
    }

    /// Persist the registry to `path` as pretty JSON, crash-atomically (same
    /// discipline as the workspace registry and the op log, ADR-0008).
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

    /// Load a registry from `path`. A missing file yields an empty registry.
    ///
    /// # Errors
    ///
    /// [`WorkError::Io`] on a filesystem failure other than "not found", or
    /// [`WorkError::Decode`] for invalid registry JSON.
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

    /// Locked, crash-atomic read-modify-write on the repository's queue
    /// registry, mirroring [`OpLog::mutate_locked`].
    ///
    /// # Errors
    ///
    /// [`WorkError::Store`] if the lock cannot be acquired, any error `f`
    /// returns, or [`WorkError::Io`]/[`WorkError::Decode`] from load/save.
    pub fn mutate_locked<F, T>(repo: &Repository, f: F) -> Result<T, WorkError>
    where
        F: FnOnce(&mut QueueRegistry) -> Result<T, WorkError>,
    {
        let _guard = repo.lock()?;
        let path = Self::path_in(repo);
        let mut registry = QueueRegistry::load(&path)?;
        let out = f(&mut registry)?;
        registry.save(&path)?;
        Ok(out)
    }
}

/// The observed facts a queue's gates are evaluated against. The caller (the
/// CLI, later the landing daemon) materializes the submission's content and
/// runs the validator; the queue applies policy to what was observed — the
/// same split as driver-proposes / kernel-admits.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct QueueGates {
    /// How many conflict values (§5.4 marker blocks) the submission's
    /// materialized content carries.
    pub carried_values: usize,
    /// The P9 validator verdict: `Some(true)` passed, `Some(false)` failed,
    /// `None` not run. When the policy configures a validator, only
    /// `Some(true)` lands.
    pub validated: Option<bool>,
    /// The landing authority's trusted reviewer keys (ADR-0018), consulted
    /// only by a queue that requires attested approval. The default (empty)
    /// keyring attests nobody, so forgetting it refuses rather than admits.
    pub keyring: ReviewerKeyring,
}

/// The result of landing a submission through the merge queue (§5.10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandResult {
    /// The landed submission ID.
    pub submission_id: SubmissionId,
    /// The landed change IDs whose phases advanced to [`Public`](Phase::Public).
    pub landed_changes: Vec<omoplata_identity::ChangeId>,
    /// Summary message.
    pub message: String,
}

/// Land an approved submission, advancing its changes to [`Phase::Public`] (§5.10).
///
/// # Errors
///
/// * [`WorkError::SubmissionNotApproved`] if `submission` is not approved.
/// * [`WorkError::UnknownChange`] if any change in `submission` is missing from `change_graph`.
pub fn land_submission(
    submission: &Submission,
    change_graph: &mut ChangeGraph,
    op_log: &mut OpLog,
) -> Result<LandResult, WorkError> {
    if !submission.is_approved() {
        return Err(WorkError::SubmissionNotApproved(submission.id.to_string()));
    }

    let mut landed_changes = Vec::new();

    for change_id in &submission.changes {
        let change = change_graph
            .change(change_id)
            .ok_or_else(|| WorkError::UnknownChange(change_id.to_string()))?;

        if change.phase == Phase::Draft {
            change_graph
                .set_phase(change_id, Phase::Public)
                .map_err(WorkError::Identity)?;
        }
        landed_changes.push(change_id.clone());

        // Append a ref operation representing the public landing of this change tip.
        let ref_name = format!("public/{}", change_id.as_str());
        let old_ref = op_log.refs_now().get(&ref_name).cloned();
        let tip = change_graph.tip(change_id).cloned();

        op_log.append(
            OpKind::SetRef {
                name: ref_name,
                old: old_ref,
                new: tip,
            },
            Some(format!(
                "land change {change_id} via submission {}",
                submission.id
            )),
        );
    }

    Ok(LandResult {
        submission_id: submission.id.clone(),
        landed_changes,
        message: format!("Submission {} landed successfully", submission.id),
    })
}

/// Land a submission **into a named queue**, applying the queue's policy
/// (ADR-0009): approval requirement, carried-conflict rule, and the P9
/// validation verdict. Refused landings mutate nothing.
///
/// Landing into `trunk` writes the legacy `public/<change>` refs; any other
/// queue lands at `public/<queue>/<change>` — which is what lets the *same*
/// change land in several queues (trunk + a release line) without forking its
/// identity.
///
/// # Errors
///
/// * [`WorkError::SubmissionNotApproved`] — policy requires approval and the
///   submission has none.
/// * [`WorkError::ApprovalPolicyUnmet`] — approved, but short of the queue's
///   threshold or named reviewers (ADR-0015).
/// * [`WorkError::QueueCarriedRefused`] — content carries conflict values and
///   the policy is strict.
/// * [`WorkError::QueueValidationFailed`] — a validator is configured and the
///   observed verdict is not a pass.
/// * [`WorkError::UnknownChange`] — a change is missing from `change_graph`.
pub fn land_submission_in_queue(
    submission: &Submission,
    policy: &QueuePolicy,
    gates: &QueueGates,
    change_graph: &mut ChangeGraph,
    op_log: &mut OpLog,
) -> Result<LandResult, WorkError> {
    let attested = policy.attested_reviewers(submission, change_graph, &gates.keyring);
    policy.require_approved_with(submission, &attested)?;
    if gates.carried_values > 0 && !policy.allow_carried {
        return Err(WorkError::QueueCarriedRefused {
            queue: policy.name.clone(),
            count: gates.carried_values,
        });
    }
    if policy.validate.is_some() && gates.validated != Some(true) {
        return Err(WorkError::QueueValidationFailed {
            queue: policy.name.clone(),
            reason: match gates.validated {
                Some(false) => "validator exited non-zero".to_owned(),
                _ => "validator was not run".to_owned(),
            },
        });
    }

    let mut landed_changes = Vec::new();
    for change_id in &submission.changes {
        let change = change_graph
            .change(change_id)
            .ok_or_else(|| WorkError::UnknownChange(change_id.to_string()))?;

        if change.phase == Phase::Draft {
            change_graph
                .set_phase(change_id, Phase::Public)
                .map_err(WorkError::Identity)?;
        }
        landed_changes.push(change_id.clone());

        let ref_name = queue_ref(&policy.name, change_id);
        let old_ref = op_log.refs_now().get(&ref_name).cloned();
        let tip = change_graph.tip(change_id).cloned();
        // The submission id lets the git bridge title the commit (ADR-0012).
        let note = if policy.name == "trunk" {
            format!("land change {change_id} via submission {}", submission.id)
        } else {
            format!(
                "land change {change_id} via submission {} (queue {})",
                submission.id, policy.name
            )
        };
        op_log.append(
            OpKind::SetRef {
                name: ref_name,
                old: old_ref,
                new: tip,
            },
            Some(note),
        );
    }

    let carried_note = if gates.carried_values > 0 {
        format!(", carrying {} conflict value(s)", gates.carried_values)
    } else {
        String::new()
    };
    Ok(LandResult {
        submission_id: submission.id.clone(),
        landed_changes,
        message: format!(
            "Submission {} landed in queue {}{carried_note}",
            submission.id, policy.name
        ),
    })
}

/// The public ref a queue landing writes for a change: `public/<change>` for
/// `trunk` (legacy shape), `public/<queue>/<change>` for every other queue.
#[must_use]
pub fn queue_ref(queue: &str, change: &ChangeId) -> String {
    if queue == "trunk" {
        format!("public/{}", change.as_str())
    } else {
        format!("public/{queue}/{}", change.as_str())
    }
}

/// The observed facts for a **batch** landing (§5.10 Tier-0 batching):
/// per-submission support manifests and line edits, plus the batch-wide gate
/// observations.
#[derive(Debug, Clone, Default)]
pub struct BatchGates {
    /// Per submission: its **support** as `path -> {definition qualified paths}`
    /// (Rust files, via [`rust_support`]) or `path -> {WHOLE_FILE_SUPPORT}`
    /// (non-Rust or unparseable). Pairwise-disjointness is judged by
    /// intersecting these — the Tier-0 support check at *definition*
    /// granularity, so two edits to disjoint definitions of one file batch.
    pub manifests: Vec<(SubmissionId, BTreeMap<String, BTreeSet<String>>)>,
    /// Per submission: its **line edit** against the same landed base, per
    /// changed path ([`line_edit`]). Two submissions whose supports share a
    /// definition on a path still batch when their line edits there are
    /// separated by an unchanged line (ADR-0016). A path with no line edit recorded is judged by definition
    /// support alone, so missing line information can only refuse.
    pub line_edits: Vec<(SubmissionId, BTreeMap<String, Patch>)>,
    /// Conflict values carried across the whole batch's content.
    pub carried_values: usize,
    /// The P9 validator verdict for the batch validated **as one**.
    pub validated: Option<bool>,
    /// The landing authority's trusted reviewer keys (ADR-0018); see
    /// [`QueueGates::keyring`].
    pub keyring: ReviewerKeyring,
}

/// The line edit `base -> new` as a [`Patch`]: the input to the line-disjoint
/// batch rule ([`BatchGates::line_edits`]).
#[must_use]
pub fn line_edit(base: &str, new: &str) -> Patch {
    diff(&Doc::from_str(base), &Doc::from_str(new))
}

/// Whether two hunks against one base are **separated**: at least one
/// unchanged base line lies strictly between them. Separation implies the
/// algebra's commutation test (`commute` is `Independent`, I10) and is also
/// what the line merge (`merge3`) needs to merge the pair cleanly — adjacent
/// edits, or an insertion touching an edit, are a diff3 conflict, so Tier-0
/// must not admit them either.
fn hunks_separated(h: &Hunk, k: &Hunk) -> bool {
    h.base_start + h.remove.len() < k.base_start || k.base_start + k.remove.len() < h.base_start
}

/// Where two line edits are not separated: the 1-based base line of the first
/// non-separated hunk pair, or `None` when every hunk of one is separated from
/// every hunk of the other.
fn line_overlap(a: &Patch, b: &Patch) -> Option<usize> {
    a.hunks().iter().find_map(|h| {
        b.hunks()
            .iter()
            .find(|k| !hunks_separated(h, k))
            .map(|k| h.base_start.min(k.base_start) + 1)
    })
}

/// The colliding definitions of one submission pair (ADR-0016): on every path
/// both changed, the definitions both supports name — unless both line edits
/// for that path are recorded and separated, in which case the shared
/// definition was changed on disjoint lines and the pair does not collide
/// there. Labels are `path` (whole file) or `path (def)`, with the first
/// overlapping base line appended when line edits were compared.
fn pair_collisions(
    man_a: &BTreeMap<String, BTreeSet<String>>,
    lines_a: Option<&BTreeMap<String, Patch>>,
    man_b: &BTreeMap<String, BTreeSet<String>>,
    lines_b: Option<&BTreeMap<String, Patch>>,
) -> Vec<String> {
    let mut colliding = Vec::new();
    for (path, support_a) in man_a {
        let Some(support_b) = man_b.get(path) else {
            continue;
        };
        let shared: Vec<&String> = support_a.intersection(support_b).collect();
        if shared.is_empty() {
            continue;
        }
        let edits = lines_a
            .and_then(|l| l.get(path))
            .zip(lines_b.and_then(|l| l.get(path)));
        let at_line = match edits {
            Some((pa, pb)) => match line_overlap(pa, pb) {
                None => continue, // same definition, disjoint lines: batches
                Some(line) => Some(line),
            },
            None => None,
        };
        for def in shared {
            let mut label = if def == WHOLE_FILE_SUPPORT {
                path.clone()
            } else {
                format!("{path} ({def})")
            };
            if let Some(line) = at_line {
                label.push_str(&format!(" at base line {line}"));
            }
            colliding.push(label);
        }
    }
    colliding.sort();
    colliding
}

/// Land several submissions through a queue **as one batch** (§5.10):
/// pairwise-disjoint submissions validate as one and land together; an
/// overlapping pair refuses the whole batch with the colliding definitions
/// named.
///
/// Disjointness is the Tier-0 support check, sharpened to lines (ADR-0016):
/// two submissions overlap iff some file appears in both supports touching a
/// **common definition** (or a whole non-Rust file both changed) **and** their
/// line edits to that file are not separated by at least one unchanged line
/// (the condition under which they commute and the line merge is clean). Two agents adding different methods
/// to the same `impl`, editing unrelated functions of one file, or editing
/// *different lines of the same function*, batch. Disjoint support is exactly
/// what licenses order-independence (I3′, I10), which is why the landing order
/// within the batch carries no meaning (Verus L1-L6 in
/// `verus/omoplata_batch_model.rs`).
///
/// All gates are applied before any landing; a refused batch mutates nothing.
///
/// # Errors
///
/// The per-submission and policy errors of [`land_submission_in_queue`], plus
/// [`WorkError::BatchOverlap`] for the first overlapping pair found.
pub fn land_batch_in_queue(
    submissions: &[&Submission],
    policy: &QueuePolicy,
    gates: &BatchGates,
    change_graph: &mut ChangeGraph,
    op_log: &mut OpLog,
) -> Result<Vec<LandResult>, WorkError> {
    // Approval gate for every submission first (cheapest, clearest error).
    for sub in submissions {
        let attested = policy.attested_reviewers(sub, change_graph, &gates.keyring);
        policy.require_approved_with(sub, &attested)?;
    }

    // Tier-0 pairwise disjointness, sharpened to lines (ADR-0016).
    let lines: BTreeMap<&SubmissionId, &BTreeMap<String, Patch>> =
        gates.line_edits.iter().map(|(id, l)| (id, l)).collect();
    for (i, (id_a, man_a)) in gates.manifests.iter().enumerate() {
        for (id_b, man_b) in gates.manifests.iter().skip(i + 1) {
            let colliding = pair_collisions(
                man_a,
                lines.get(id_a).copied(),
                man_b,
                lines.get(id_b).copied(),
            );
            if !colliding.is_empty() {
                return Err(WorkError::BatchOverlap {
                    a: id_a.to_string(),
                    b: id_b.to_string(),
                    paths: colliding,
                });
            }
        }
    }

    let single_gates = QueueGates {
        carried_values: gates.carried_values,
        validated: gates.validated,
        keyring: gates.keyring.clone(),
    };
    // Check the remaining gates against the first submission WITHOUT landing,
    // so a carried/validation refusal cannot leave a half-landed batch.
    if gates.carried_values > 0 && !policy.allow_carried {
        return Err(WorkError::QueueCarriedRefused {
            queue: policy.name.clone(),
            count: gates.carried_values,
        });
    }
    if policy.validate.is_some() && gates.validated != Some(true) {
        return Err(WorkError::QueueValidationFailed {
            queue: policy.name.clone(),
            reason: match gates.validated {
                Some(false) => "validator exited non-zero".to_owned(),
                _ => "validator was not run".to_owned(),
            },
        });
    }

    let mut results = Vec::with_capacity(submissions.len());
    for sub in submissions {
        results.push(land_submission_in_queue(
            sub,
            policy,
            &single_gates,
            change_graph,
            op_log,
        )?);
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use omoplata_identity::{Change, ChangeId, CommitId, SubmissionId};

    use super::*;

    #[test]
    fn land_unapproved_submission_fails() {
        let sub = Submission::new(
            SubmissionId::new("sub-1"),
            "Feature",
            vec![ChangeId::new("c1")],
            "agent-1",
        );
        let mut cg = ChangeGraph::new();
        cg.add_change(Change::new(
            ChangeId::new("c1"),
            vec![CommitId::new("commit-1")],
            Phase::Draft,
        ));
        let mut log = OpLog::new();

        let err = land_submission(&sub, &mut cg, &mut log).unwrap_err();
        assert!(matches!(err, WorkError::SubmissionNotApproved(_)));
    }

    fn approved_sub(id: &str, change: &str) -> Submission {
        let mut sub = Submission::new(
            SubmissionId::new(id),
            "Feature",
            vec![ChangeId::new(change)],
            "agent-1",
        );
        sub.approve("reviewer-1");
        sub
    }

    fn graph_with(change: &str) -> ChangeGraph {
        let mut cg = ChangeGraph::new();
        cg.add_change(Change::new(
            ChangeId::new(change),
            vec![CommitId::new("commit-1")],
            Phase::Draft,
        ));
        cg
    }

    #[test]
    fn registry_resolves_implicit_trunk_and_rejects_unknown() {
        let reg = QueueRegistry::new();
        let trunk = reg.resolve("trunk").unwrap();
        assert!(trunk.allow_carried && trunk.require_approval);
        assert!(matches!(
            reg.resolve("release-1.2").unwrap_err(),
            WorkError::UnknownQueue(_)
        ));
    }

    #[test]
    fn registry_rejects_duplicate_names() {
        let mut reg = QueueRegistry::new();
        reg.add(QueuePolicy::trunk()).unwrap();
        assert!(matches!(
            reg.add(QueuePolicy::trunk()).unwrap_err(),
            WorkError::QueueExists(_)
        ));
    }

    #[test]
    fn strict_queue_refuses_carried_values_permissive_lands_them() {
        let strict = QueuePolicy {
            name: "release-1.2".to_owned(),
            description: None,
            validate: None,
            require_approval: true,
            min_approvals: 1,
            required_reviewers: Vec::new(),
            exclude_author: false,
            require_attested: false,
            allow_carried: false,
        };
        let gates = QueueGates {
            carried_values: 2,
            validated: None,
            keyring: ReviewerKeyring::new(),
        };
        let sub = approved_sub("sub-1", "c1");

        let mut cg = graph_with("c1");
        let mut log = OpLog::new();
        assert!(matches!(
            land_submission_in_queue(&sub, &strict, &gates, &mut cg, &mut log).unwrap_err(),
            WorkError::QueueCarriedRefused { count: 2, .. }
        ));
        // Refusal mutates nothing.
        assert_eq!(cg.change(&ChangeId::new("c1")).unwrap().phase, Phase::Draft);

        let mut cg = graph_with("c1");
        let res = land_submission_in_queue(&sub, &QueuePolicy::trunk(), &gates, &mut cg, &mut log)
            .unwrap();
        assert!(res.message.contains("carrying 2 conflict value(s)"));
        assert_eq!(
            cg.change(&ChangeId::new("c1")).unwrap().phase,
            Phase::Public
        );
    }

    #[test]
    fn validation_gate_demands_a_pass() {
        let queue = QueuePolicy {
            name: "release-1.2".to_owned(),
            description: None,
            validate: Some("cargo test".to_owned()),
            require_approval: true,
            min_approvals: 1,
            required_reviewers: Vec::new(),
            exclude_author: false,
            require_attested: false,
            allow_carried: false,
        };
        let sub = approved_sub("sub-1", "c1");
        let mut log = OpLog::new();

        for (verdict, ok) in [(None, false), (Some(false), false), (Some(true), true)] {
            let mut cg = graph_with("c1");
            let gates = QueueGates {
                carried_values: 0,
                validated: verdict,
                keyring: ReviewerKeyring::new(),
            };
            let res = land_submission_in_queue(&sub, &queue, &gates, &mut cg, &mut log);
            assert_eq!(res.is_ok(), ok, "verdict {verdict:?}");
        }
    }

    #[test]
    fn queue_landing_writes_per_queue_refs_trunk_keeps_legacy_shape() {
        let c1 = ChangeId::new("c1");
        assert_eq!(queue_ref("trunk", &c1), "public/c1");
        assert_eq!(queue_ref("release-1.2", &c1), "public/release-1.2/c1");

        let queue = QueuePolicy {
            name: "release-1.2".to_owned(),
            description: None,
            validate: None,
            require_approval: true,
            min_approvals: 1,
            required_reviewers: Vec::new(),
            exclude_author: false,
            require_attested: false,
            allow_carried: false,
        };
        let sub = approved_sub("sub-1", "c1");
        let mut cg = graph_with("c1");
        let mut log = OpLog::new();
        land_submission_in_queue(&sub, &queue, &QueueGates::default(), &mut cg, &mut log).unwrap();
        assert!(log.refs_now().contains_key("public/release-1.2/c1"));
    }

    #[test]
    fn approval_waiver_lands_pending_submission() {
        let queue = QueuePolicy {
            name: "sandbox".to_owned(),
            description: None,
            validate: None,
            require_approval: false,
            min_approvals: 1,
            required_reviewers: Vec::new(),
            exclude_author: false,
            require_attested: false,
            allow_carried: true,
        };
        let sub = Submission::new(
            SubmissionId::new("sub-1"),
            "Experiment",
            vec![ChangeId::new("c1")],
            "agent-1",
        );
        let mut cg = graph_with("c1");
        let mut log = OpLog::new();
        assert!(
            land_submission_in_queue(&sub, &queue, &QueueGates::default(), &mut cg, &mut log)
                .is_ok()
        );
    }

    fn support(entries: &[&str]) -> BTreeSet<String> {
        entries.iter().map(|s| (*s).to_owned()).collect()
    }

    fn manifest(
        id: &str,
        entries: &[(&str, &[&str])],
    ) -> (SubmissionId, BTreeMap<String, BTreeSet<String>>) {
        (
            SubmissionId::new(id),
            entries
                .iter()
                .map(|(p, defs)| ((*p).to_owned(), support(defs)))
                .collect(),
        )
    }

    #[test]
    fn definition_disjoint_batch_lands_shared_definition_refuses_whole_batch() {
        let sub_a = approved_sub("sub-a", "ca");
        let sub_b = approved_sub("sub-b", "cb");
        let mut cg = graph_with("ca");
        cg.add_change(Change::new(
            ChangeId::new("cb"),
            vec![CommitId::new("commit-b")],
            Phase::Draft,
        ));
        let mut log = OpLog::new();

        // Same FILE, disjoint DEFINITIONS: batches (the Tier-0 refinement).
        let gates = BatchGates {
            manifests: vec![
                manifest("sub-a", &[("src/lib.rs", &["fn TaskQueue::peek"])]),
                manifest("sub-b", &[("src/lib.rs", &["fn retry_delay_ms"])]),
            ],
            line_edits: Vec::new(),
            carried_values: 0,
            validated: None,
            keyring: ReviewerKeyring::new(),
        };
        let results = land_batch_in_queue(
            &[&sub_a, &sub_b],
            &QueuePolicy::trunk(),
            &gates,
            &mut cg,
            &mut log,
        )
        .unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(
            cg.change(&ChangeId::new("ca")).unwrap().phase,
            Phase::Public
        );
        assert_eq!(
            cg.change(&ChangeId::new("cb")).unwrap().phase,
            Phase::Public
        );

        // Same file, SAME definition: the whole batch refuses, nothing lands,
        // and the error names the definition.
        let mut cg = graph_with("ca");
        cg.add_change(Change::draft(ChangeId::new("cb")));
        let overlapping = BatchGates {
            manifests: vec![
                manifest("sub-a", &[("src/lib.rs", &["fn priority_of"])]),
                manifest("sub-b", &[("src/lib.rs", &["fn priority_of"])]),
            ],
            line_edits: Vec::new(),
            carried_values: 0,
            validated: None,
            keyring: ReviewerKeyring::new(),
        };
        let err = land_batch_in_queue(
            &[&sub_a, &sub_b],
            &QueuePolicy::trunk(),
            &overlapping,
            &mut cg,
            &mut log,
        )
        .unwrap_err();
        assert!(
            matches!(err, WorkError::BatchOverlap { ref paths, .. } if paths == &vec!["src/lib.rs (fn priority_of)".to_owned()])
        );
        assert_eq!(cg.change(&ChangeId::new("ca")).unwrap().phase, Phase::Draft);
    }

    #[test]
    fn batch_gates_apply_before_any_landing() {
        // A failing validator refuses the batch with every change still Draft.
        let sub_a = approved_sub("sub-a", "ca");
        let mut cg = graph_with("ca");
        let mut log = OpLog::new();
        let queue = QueuePolicy {
            name: "release-1.2".to_owned(),
            description: None,
            validate: Some("suite".to_owned()),
            require_approval: true,
            min_approvals: 1,
            required_reviewers: Vec::new(),
            exclude_author: false,
            require_attested: false,
            allow_carried: false,
        };
        let gates = BatchGates {
            manifests: vec![manifest("sub-a", &[("src/a.rs", &["foo"])])],
            line_edits: Vec::new(),
            carried_values: 0,
            validated: Some(false),
            keyring: ReviewerKeyring::new(),
        };
        let err = land_batch_in_queue(&[&sub_a], &queue, &gates, &mut cg, &mut log).unwrap_err();
        assert!(matches!(err, WorkError::QueueValidationFailed { .. }));
        assert_eq!(cg.change(&ChangeId::new("ca")).unwrap().phase, Phase::Draft);
    }

    const SUPPORT_BASE: &str = "\
pub fn priority_of(u: u32) -> u32 {
    u
}

pub struct Q {
    n: usize,
}

impl Q {
    pub fn len(&self) -> usize {
        self.n
    }
}
";

    #[test]
    fn support_two_agents_add_different_impl_methods_are_disjoint() {
        let a = SUPPORT_BASE.replace(
            "    pub fn len(&self) -> usize {\n        self.n\n    }",
            "    pub fn len(&self) -> usize {\n        self.n\n    }\n\n    pub fn peek(&self) -> usize {\n        self.n\n    }",
        );
        let b = SUPPORT_BASE.replace(
            "    pub fn len(&self) -> usize {\n        self.n\n    }",
            "    pub fn is_empty(&self) -> bool {\n        self.n == 0\n    }\n\n    pub fn len(&self) -> usize {\n        self.n\n    }",
        );
        let sa = rust_support(SUPPORT_BASE, &a).unwrap();
        let sb = rust_support(SUPPORT_BASE, &b).unwrap();
        // Each touches only its own new member; the impl shell is unchanged.
        assert_eq!(sa, support(&["fn Q::peek"]));
        assert_eq!(sb, support(&["fn Q::is_empty"]));
        assert!(sa.is_disjoint(&sb));
    }

    #[test]
    fn support_edit_vs_untouched_is_disjoint_same_edit_intersects() {
        let edit = SUPPORT_BASE.replace("    u\n", "    u + 1\n");
        let add =
            SUPPORT_BASE.replace("impl Q {", "pub fn helper() -> u32 {\n    0\n}\n\nimpl Q {");
        // A edits priority_of; B leaves it untouched (adds a free fn).
        let sa = rust_support(SUPPORT_BASE, &edit).unwrap();
        let sb = rust_support(SUPPORT_BASE, &add).unwrap();
        assert_eq!(sa, support(&["fn priority_of"]));
        assert_eq!(sb, support(&["fn helper"]));
        assert!(sa.is_disjoint(&sb));
        // Two agents editing the same fn intersect on it.
        let edit2 = SUPPORT_BASE.replace("    u\n", "    u * 2\n");
        let sa2 = rust_support(SUPPORT_BASE, &edit).unwrap();
        let sb2 = rust_support(SUPPORT_BASE, &edit2).unwrap();
        assert!(!sa2.is_disjoint(&sb2));
    }

    #[test]
    fn support_is_none_on_unparseable_input() {
        assert!(rust_support(SUPPORT_BASE, "fn broken( {").is_none());
    }

    #[test]
    fn land_approved_submission_advances_phase_to_public() {
        let mut sub = Submission::new(
            SubmissionId::new("sub-1"),
            "Feature",
            vec![ChangeId::new("c1")],
            "agent-1",
        );
        sub.approve("reviewer-1");

        let mut cg = ChangeGraph::new();
        cg.add_change(Change::new(
            ChangeId::new("c1"),
            vec![CommitId::new("commit-1")],
            Phase::Draft,
        ));
        let mut log = OpLog::new();

        let res = land_submission(&sub, &mut cg, &mut log).unwrap();
        assert_eq!(res.submission_id, SubmissionId::new("sub-1"));
        assert_eq!(
            cg.change(&ChangeId::new("c1")).unwrap().phase,
            Phase::Public
        );
    }

    fn policy(min: u32, required: &[&str], exclude_author: bool) -> QueuePolicy {
        QueuePolicy {
            name: "release".to_owned(),
            description: None,
            validate: None,
            require_approval: true,
            min_approvals: min,
            required_reviewers: required.iter().map(|r| (*r).to_owned()).collect(),
            exclude_author,
            require_attested: false,
            allow_carried: false,
        }
    }

    fn sub_by(reviewers: &[&str]) -> Submission {
        let mut sub = Submission::new(
            SubmissionId::new("sub-q"),
            "Feature",
            vec![ChangeId::new("c1")],
            "agent-1",
        );
        for r in reviewers {
            sub.approve(*r);
        }
        sub
    }

    #[test]
    fn threshold_two_refuses_one_and_admits_two_distinct() {
        let p = policy(2, &[], false);
        assert_eq!(
            p.check_approval(&sub_by(&["alice"])),
            Err(ApprovalShortfall::TooFewApprovals {
                counted: 1,
                required: 2,
                author_excluded: false,
                unattested: 0,
            })
        );
        assert_eq!(p.check_approval(&sub_by(&["alice", "bob"])), Ok(()));
    }

    #[test]
    fn deserialized_duplicate_co_reviewer_does_not_reach_threshold() {
        let mut sub = sub_by(&[]);
        sub.approval = omoplata_identity::Approval::Approved {
            reviewer: "alice".to_owned(),
            co_reviewers: vec!["alice".to_owned()],
            certificates: Vec::new(),
            attestations: Vec::new(),
        };
        assert!(matches!(
            policy(2, &[], false).check_approval(&sub),
            Err(ApprovalShortfall::TooFewApprovals { counted: 1, .. })
        ));
    }

    #[test]
    fn duplicate_approver_does_not_reach_threshold() {
        let p = policy(2, &[], false);
        assert!(p.check_approval(&sub_by(&["alice", "alice"])).is_err());
    }

    #[test]
    fn pending_submission_is_not_approved_under_any_policy() {
        assert_eq!(
            policy(1, &[], false).check_approval(&sub_by(&[])),
            Err(ApprovalShortfall::NotApproved)
        );
        let err = policy(3, &["alice"], true)
            .require_approved(&sub_by(&[]))
            .unwrap_err();
        assert!(matches!(err, WorkError::SubmissionNotApproved(_)));
    }

    #[test]
    fn named_reviewer_is_required_on_top_of_threshold() {
        let p = policy(1, &["lead"], false);
        assert_eq!(
            p.check_approval(&sub_by(&["alice", "bob"])),
            Err(ApprovalShortfall::MissingReviewers(vec!["lead".to_owned()]))
        );
        assert_eq!(p.check_approval(&sub_by(&["bob", "lead"])), Ok(()));
    }

    #[test]
    fn named_reviewer_counts_toward_threshold() {
        let p = policy(2, &["lead"], false);
        assert_eq!(p.check_approval(&sub_by(&["lead", "bob"])), Ok(()));
    }

    #[test]
    fn excluded_author_approval_does_not_count() {
        let p = policy(1, &[], true);
        assert_eq!(
            p.check_approval(&sub_by(&["agent-1"])),
            Err(ApprovalShortfall::TooFewApprovals {
                counted: 0,
                required: 1,
                author_excluded: true,
                unattested: 0,
            })
        );
        assert_eq!(p.check_approval(&sub_by(&["agent-1", "bob"])), Ok(()));
    }

    #[test]
    fn excluded_author_cannot_satisfy_named_reviewer() {
        let p = policy(1, &["agent-1"], true);
        assert_eq!(
            p.check_approval(&sub_by(&["agent-1", "bob"])),
            Err(ApprovalShortfall::MissingReviewers(vec![
                "agent-1".to_owned()
            ]))
        );
    }

    #[test]
    fn waived_approval_ignores_threshold() {
        let mut p = policy(5, &["lead"], true);
        p.require_approval = false;
        assert_eq!(p.check_approval(&sub_by(&[])), Ok(()));
    }

    #[test]
    fn zero_threshold_means_one() {
        let p = policy(0, &[], false);
        assert_eq!(p.effective_min_approvals(), 1);
        assert_eq!(
            p.check_approval(&sub_by(&[])),
            Err(ApprovalShortfall::NotApproved)
        );
        assert_eq!(p.check_approval(&sub_by(&["x"])), Ok(()));
    }

    #[test]
    fn legacy_policy_json_loads_with_single_approval_defaults() {
        let legacy = r#"{"name":"release-1.2","require_approval":true,"allow_carried":false}"#;
        let p: QueuePolicy = serde_json::from_str(legacy).unwrap();
        assert_eq!(p.min_approvals, 1);
        assert!(p.required_reviewers.is_empty());
        assert!(!p.exclude_author);
        let json = serde_json::to_string(&p).unwrap();
        assert!(!json.contains("min_approvals"), "{json}");
    }

    #[test]
    fn shortfall_messages_name_what_is_missing() {
        let p = policy(2, &["lead"], true);
        let err = p.require_approved(&sub_by(&["agent-1"])).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("not approved enough for queue release"),
            "{msg}"
        );
        assert!(msg.contains("0 of 2 required approvals"), "{msg}");
        assert!(
            msg.contains("author's own approval does not count"),
            "{msg}"
        );
        let err = p.require_approved(&sub_by(&["a", "b"])).unwrap_err();
        assert!(err.to_string().contains("needs approval from lead"));
    }

    #[test]
    fn batch_refuses_when_one_submission_is_short_of_threshold() {
        let p = policy(2, &[], false);
        let ok = sub_by(&["alice", "bob"]);
        let short = sub_by(&["alice"]);
        let mut cg = graph_with("c1");
        let mut log = OpLog::new();
        let err = land_batch_in_queue(
            &[&ok, &short],
            &p,
            &BatchGates::default(),
            &mut cg,
            &mut log,
        )
        .unwrap_err();
        assert!(
            matches!(err, WorkError::ApprovalPolicyUnmet { .. }),
            "{err}"
        );
        assert!(log.refs_now().is_empty());
    }

    // --- Attested approvals (ADR-0018) -------------------------------------

    fn signer(n: u8) -> omoplata_identity::SigningKey {
        omoplata_identity::SigningKey::from_seed([n; 32])
    }

    fn attested_policy(min: u32, required: &[&str], exclude_author: bool) -> QueuePolicy {
        let mut p = policy(min, required, exclude_author);
        p.require_attested = true;
        p
    }

    /// Approve as `reviewer` and sign the statement over `graph_with("c1")`'s
    /// tip with seed `n`.
    fn sign(sub: &mut Submission, reviewer: &str, n: u8) {
        sub.approve(reviewer);
        let tips = vec![(ChangeId::new("c1"), CommitId::new("commit-1"))];
        let st = omoplata_identity::ApprovalStatement::new(sub, &tips, reviewer);
        sub.attest(signer(n).attest(&st));
    }

    fn keyring_of(entries: &[(&str, u8)]) -> ReviewerKeyring {
        let mut k = ReviewerKeyring::new();
        for (name, n) in entries {
            k.add(name, signer(*n).public_key()).unwrap();
        }
        k
    }

    #[test]
    fn attested_queue_refuses_unsigned_approvals() {
        let p = attested_policy(1, &[], false);
        let sub = sub_by(&["alice"]);
        let cg = graph_with("c1");
        let att = p.attested_reviewers(&sub, &cg, &keyring_of(&[("alice", 1)]));
        assert_eq!(
            p.check_approval_with(&sub, &att),
            Err(ApprovalShortfall::TooFewApprovals {
                counted: 0,
                required: 1,
                author_excluded: false,
                unattested: 1,
            })
        );
        let msg = p.require_approved_with(&sub, &att).unwrap_err().to_string();
        assert!(
            msg.contains("1 approval is not attested by a trusted key"),
            "{msg}"
        );
    }

    #[test]
    fn attested_queue_admits_trusted_signature_over_current_tip() {
        let p = attested_policy(1, &[], false);
        let mut sub = sub_by(&[]);
        sign(&mut sub, "alice", 1);
        let cg = graph_with("c1");
        let att = p.attested_reviewers(&sub, &cg, &keyring_of(&[("alice", 1)]));
        assert_eq!(p.check_approval_with(&sub, &att), Ok(()));
        // The same submission without the keyring (or with the plain gate)
        // refuses: evidence is never assumed.
        assert!(p.check_approval(&sub).is_err());
        let none = p.attested_reviewers(&sub, &cg, &ReviewerKeyring::new());
        assert!(p.check_approval_with(&sub, &none).is_err());
    }

    #[test]
    fn attested_queue_refuses_after_the_change_moves() {
        let p = attested_policy(1, &[], false);
        let mut sub = sub_by(&[]);
        sign(&mut sub, "alice", 1);
        let mut cg = ChangeGraph::new();
        cg.add_change(Change::new(
            ChangeId::new("c1"),
            vec![CommitId::new("commit-2")],
            Phase::Draft,
        ));
        let att = p.attested_reviewers(&sub, &cg, &keyring_of(&[("alice", 1)]));
        assert!(att.is_empty());
        assert!(p.check_approval_with(&sub, &att).is_err());
    }

    #[test]
    fn attested_threshold_counts_only_attested_people() {
        let p = attested_policy(2, &[], false);
        let mut sub = sub_by(&[]);
        sign(&mut sub, "alice", 1);
        sub.approve("bob"); // unsigned
        let ring = keyring_of(&[("alice", 1), ("bob", 2)]);
        let att = p.attested_reviewers(&sub, &graph_with("c1"), &ring);
        assert!(matches!(
            p.check_approval_with(&sub, &att),
            Err(ApprovalShortfall::TooFewApprovals {
                counted: 1,
                unattested: 1,
                ..
            })
        ));
        sign(&mut sub, "bob", 2);
        let att = p.attested_reviewers(&sub, &graph_with("c1"), &ring);
        assert_eq!(p.check_approval_with(&sub, &att), Ok(()));
    }

    #[test]
    fn attested_named_reviewer_needs_a_signature() {
        let p = attested_policy(1, &["lead"], false);
        let mut sub = sub_by(&["lead"]);
        sign(&mut sub, "alice", 1);
        let ring = keyring_of(&[("alice", 1), ("lead", 2)]);
        let att = p.attested_reviewers(&sub, &graph_with("c1"), &ring);
        assert_eq!(
            p.check_approval_with(&sub, &att),
            Err(ApprovalShortfall::MissingAttestedReviewers(vec![
                "lead".to_owned()
            ]))
        );
        let msg = p.require_approved_with(&sub, &att).unwrap_err().to_string();
        assert!(msg.contains("needs attested approval from lead"), "{msg}");
        sign(&mut sub, "lead", 2);
        let att = p.attested_reviewers(&sub, &graph_with("c1"), &ring);
        assert_eq!(p.check_approval_with(&sub, &att), Ok(()));
    }

    #[test]
    fn attested_author_still_excluded() {
        let p = attested_policy(1, &[], true);
        let mut sub = sub_by(&[]);
        sign(&mut sub, "agent-1", 1);
        let att = p.attested_reviewers(&sub, &graph_with("c1"), &keyring_of(&[("agent-1", 1)]));
        assert!(att.contains("agent-1"));
        assert!(matches!(
            p.check_approval_with(&sub, &att),
            Err(ApprovalShortfall::TooFewApprovals {
                author_excluded: true,
                unattested: 0,
                ..
            })
        ));
    }

    #[test]
    fn unattested_queue_ignores_attestations() {
        let p = policy(1, &[], false);
        let sub = sub_by(&["alice"]);
        assert_eq!(p.check_approval(&sub), Ok(()));
        let att = p.attested_reviewers(&sub, &graph_with("c1"), &keyring_of(&[("alice", 1)]));
        assert!(att.is_empty(), "never computed for an unattested queue");
        assert_eq!(p.check_approval_with(&sub, &att), Ok(()));
    }

    #[test]
    fn legacy_policy_json_is_not_attested() {
        let legacy = r#"{"name":"release-1.2","require_approval":true,"allow_carried":false}"#;
        let p: QueuePolicy = serde_json::from_str(legacy).unwrap();
        assert!(!p.require_attested);
        let mut p2 = p.clone();
        p2.require_attested = true;
        let json = serde_json::to_string(&p2).unwrap();
        assert!(json.contains(r#""require_attested":true"#), "{json}");
        assert!(!serde_json::to_string(&p).unwrap().contains("attested"));
    }

    #[test]
    fn land_in_attested_queue_uses_the_gate_keyring() {
        let p = attested_policy(1, &[], false);
        let mut sub = sub_by(&[]);
        sign(&mut sub, "alice", 1);

        let mut cg = graph_with("c1");
        let mut log = OpLog::new();
        let err = land_submission_in_queue(&sub, &p, &QueueGates::default(), &mut cg, &mut log)
            .unwrap_err();
        assert!(
            matches!(err, WorkError::ApprovalPolicyUnmet { .. }),
            "{err}"
        );
        assert!(log.refs_now().is_empty());

        let gates = QueueGates {
            keyring: keyring_of(&[("alice", 1)]),
            ..QueueGates::default()
        };
        land_submission_in_queue(&sub, &p, &gates, &mut cg, &mut log).unwrap();
        assert!(!log.refs_now().is_empty());
    }

    #[test]
    fn batch_in_attested_queue_refuses_one_unsigned_submission() {
        let p = attested_policy(1, &[], false);
        let mut signed = sub_by(&[]);
        sign(&mut signed, "alice", 1);
        let unsigned = sub_by(&["alice"]);
        let mut cg = graph_with("c1");
        let mut log = OpLog::new();
        let gates = BatchGates {
            keyring: keyring_of(&[("alice", 1)]),
            ..BatchGates::default()
        };
        let err =
            land_batch_in_queue(&[&signed, &unsigned], &p, &gates, &mut cg, &mut log).unwrap_err();
        assert!(
            matches!(err, WorkError::ApprovalPolicyUnmet { .. }),
            "{err}"
        );
        assert!(log.refs_now().is_empty());
    }

    mod gate_props {
        use proptest::prelude::*;

        use super::*;

        /// Reviewer names drawn from a small pool so duplicates and the
        /// author ("agent-1") show up often.
        fn names() -> impl Strategy<Value = Vec<&'static str>> {
            prop::collection::vec(
                prop::sample::select(vec!["agent-1", "alice", "bob", "carol", "lead"]),
                0..8,
            )
        }

        proptest! {
            /// A3: one more approval never refuses what the gate admitted.
            #[test]
            fn another_approval_is_monotone(
                rs in names(), extra in names(), min in 0u32..5,
                req in prop::collection::vec(prop::sample::select(vec!["alice", "lead", "agent-1"]), 0..3),
                excl in any::<bool>(),
            ) {
                let p = policy(min, &req, excl);
                let before = sub_by(&rs);
                let mut after = before.clone();
                for r in &extra {
                    after.approve(*r);
                }
                if p.check_approval(&before).is_ok() {
                    prop_assert_eq!(p.check_approval(&after), Ok(()));
                }
            }

            /// A1/A2: the verdict depends on the *set* of approvers only, and
            /// a pass means enough distinct eligible people approved.
            #[test]
            fn verdict_counts_distinct_eligible_people(
                rs in names(), min in 0u32..5, excl in any::<bool>(),
            ) {
                let p = policy(min, &[], excl);
                let mut doubled = rs.clone();
                doubled.extend(rs.iter().copied());
                prop_assert_eq!(
                    p.check_approval(&sub_by(&rs)).is_ok(),
                    p.check_approval(&sub_by(&doubled)).is_ok()
                );
                let distinct: BTreeSet<&str> = rs
                    .iter()
                    .copied()
                    .filter(|r| !excl || *r != "agent-1")
                    .collect();
                let expect = distinct.len() >= p.effective_min_approvals();
                prop_assert_eq!(p.check_approval(&sub_by(&rs)).is_ok(), expect);
            }

            /// A8: with any evidence, the attested gate is at least as strict
            /// as the plain gate, and equal to it when every approver is
            /// attested.
            #[test]
            fn attested_gate_is_stricter_than_plain(
                rs in names(), signed in names(), min in 0u32..5,
                req in prop::collection::vec(prop::sample::select(vec!["alice", "lead", "agent-1"]), 0..3),
                excl in any::<bool>(),
            ) {
                let plain = policy(min, &req, excl);
                let mut att_p = plain.clone();
                att_p.require_attested = true;
                let mut sub = sub_by(&rs);
                for r in &signed {
                    sign(&mut sub, r, 1 + u8::try_from(r.len()).unwrap());
                }
                let ring = keyring_of(&[("agent-1", 8), ("alice", 6), ("bob", 4), ("carol", 6 + 100), ("lead", 5)]);
                let att = att_p.attested_reviewers(&sub, &graph_with("c1"), &ring);
                if att_p.check_approval_with(&sub, &att).is_ok() {
                    prop_assert_eq!(plain.check_approval(&sub), Ok(()));
                }
            }

            /// A9: attestations by keys the keyring does not trust for that
            /// name never change the verdict.
            #[test]
            fn forged_attestations_change_nothing(
                rs in names(), forged in names(), min in 0u32..5, excl in any::<bool>(),
            ) {
                let p = attested_policy(min, &[], excl);
                let ring = keyring_of(&[("alice", 1), ("bob", 2)]);
                let mut sub = sub_by(&rs);
                let before = p.check_approval_with(
                    &sub, &p.attested_reviewers(&sub, &graph_with("c1"), &ring));
                for r in &forged {
                    if sub.reviewers().contains(r) {
                        // Signed with seed 99, which nobody trusts.
                        let tips = vec![(ChangeId::new("c1"), CommitId::new("commit-1"))];
                        let st = omoplata_identity::ApprovalStatement::new(&sub, &tips, r);
                        sub.attest(signer(99).attest(&st));
                    }
                }
                let after = p.check_approval_with(
                    &sub, &p.attested_reviewers(&sub, &graph_with("c1"), &ring));
                prop_assert_eq!(before, after);
            }
        }
    }

    // --- Line-disjoint batch landing (ADR-0016) ---------------------------

    /// A function long enough to edit on two disjoint lines.
    const SHARED_FN: &str = "\
pub fn priority_of(u: u32) -> u32 {
    let base = u;
    let scaled = base * 2;
    let shifted = scaled + 1;
    shifted
}
";

    /// Gates for two submissions that each edited `src/lib.rs` from
    /// `SHARED_FN` to `a` / `b`, with support and line edits computed exactly
    /// as the CLI observer computes them.
    fn line_gates(a: &str, b: &str, with_lines: (bool, bool)) -> BatchGates {
        let mut manifests = Vec::new();
        let mut line_edits = Vec::new();
        for ((id, new), keep) in [("sub-a", a), ("sub-b", b)]
            .into_iter()
            .zip([with_lines.0, with_lines.1])
        {
            let support = rust_support(SHARED_FN, new).expect("parses");
            manifests.push((
                SubmissionId::new(id),
                std::iter::once(("src/lib.rs".to_owned(), support)).collect(),
            ));
            if keep {
                line_edits.push((
                    SubmissionId::new(id),
                    std::iter::once(("src/lib.rs".to_owned(), line_edit(SHARED_FN, new))).collect(),
                ));
            }
        }
        BatchGates {
            manifests,
            line_edits,
            carried_values: 0,
            validated: None,
            keyring: ReviewerKeyring::new(),
        }
    }

    fn two_drafts() -> (Submission, Submission, ChangeGraph) {
        let mut cg = graph_with("ca");
        cg.add_change(Change::draft(ChangeId::new("cb")));
        (approved_sub("sub-a", "ca"), approved_sub("sub-b", "cb"), cg)
    }

    fn land_pair(gates: &BatchGates) -> (Result<Vec<LandResult>, WorkError>, ChangeGraph) {
        let (a, b, mut cg) = two_drafts();
        let mut log = OpLog::new();
        let out = land_batch_in_queue(&[&a, &b], &QueuePolicy::trunk(), gates, &mut cg, &mut log);
        (out, cg)
    }

    #[test]
    fn same_definition_on_disjoint_lines_batches() {
        let a = SHARED_FN.replace("base * 2", "base * 3");
        let b = SHARED_FN.replace("    shifted\n", "    shifted.max(1)\n");
        let gates = line_gates(&a, &b, (true, true));
        // Both touch `fn priority_of`: the old rule would refuse.
        assert_eq!(gates.manifests[0].1, gates.manifests[1].1);
        let (out, cg) = land_pair(&gates);
        assert_eq!(out.unwrap().len(), 2);
        for c in ["ca", "cb"] {
            assert_eq!(cg.change(&ChangeId::new(c)).unwrap().phase, Phase::Public);
        }
    }

    #[test]
    fn same_definition_on_overlapping_lines_refuses_naming_the_line() {
        let a = SHARED_FN.replace("base * 2", "base * 3");
        let b = SHARED_FN.replace("base * 2", "base * 4");
        let (out, cg) = land_pair(&line_gates(&a, &b, (true, true)));
        let err = out.unwrap_err();
        assert!(
            matches!(err, WorkError::BatchOverlap { ref paths, .. }
                if paths == &vec!["src/lib.rs (fn priority_of) at base line 3".to_owned()]),
            "{err}"
        );
        assert_eq!(cg.change(&ChangeId::new("ca")).unwrap().phase, Phase::Draft);
        assert_eq!(cg.change(&ChangeId::new("cb")).unwrap().phase, Phase::Draft);
    }

    #[test]
    fn adjacent_line_edits_to_one_definition_refuse() {
        // Lines 3 and 4 touch with no unchanged line between: the line merge
        // (diff3) would conflict, so Tier-0 must not batch them.
        let a = SHARED_FN.replace("base * 2", "base * 3");
        let b = SHARED_FN.replace("scaled + 1", "scaled + 2");
        let err = land_pair(&line_gates(&a, &b, (true, true))).0.unwrap_err();
        assert!(
            matches!(err, WorkError::BatchOverlap { ref paths, .. }
                if paths == &vec!["src/lib.rs (fn priority_of) at base line 3".to_owned()]),
            "{err}"
        );
    }

    #[test]
    fn two_insertions_at_the_same_point_refuse() {
        // Same anchor, ambiguous order: not commuting even though no base
        // line is removed by either.
        let a = SHARED_FN.replace("    shifted\n", "    let _a = 1;\n    shifted\n");
        let b = SHARED_FN.replace("    shifted\n", "    let _b = 2;\n    shifted\n");
        let err = land_pair(&line_gates(&a, &b, (true, true))).0.unwrap_err();
        assert!(matches!(err, WorkError::BatchOverlap { .. }), "{err}");
    }

    #[test]
    fn missing_line_edit_falls_back_to_definition_rule() {
        // L5: without line information on either side the shared definition
        // refuses, exactly as before ADR-0016.
        let a = SHARED_FN.replace("base * 2", "base * 3");
        let b = SHARED_FN.replace("    shifted\n", "    shifted.max(1)\n");
        for keep in [(true, false), (false, true), (false, false)] {
            let err = land_pair(&line_gates(&a, &b, keep)).0.unwrap_err();
            assert!(
                matches!(err, WorkError::BatchOverlap { ref paths, .. }
                    if paths == &vec!["src/lib.rs (fn priority_of)".to_owned()]),
                "{keep:?}: {err}"
            );
        }
    }

    #[test]
    fn whole_file_non_rust_edits_on_disjoint_lines_batch() {
        let base = "one\ntwo\nthree\nfour\n";
        let a = "ONE\ntwo\nthree\nfour\n";
        let b = "one\ntwo\nthree\nFOUR\n";
        let whole: BTreeSet<String> = std::iter::once(WHOLE_FILE_SUPPORT.to_owned()).collect();
        let mk = |id: &str, new: &str| {
            (
                (
                    SubmissionId::new(id),
                    std::iter::once(("NOTES.md".to_owned(), whole.clone())).collect(),
                ),
                (
                    SubmissionId::new(id),
                    std::iter::once(("NOTES.md".to_owned(), line_edit(base, new))).collect(),
                ),
            )
        };
        let (ma, la) = mk("sub-a", a);
        let (mb, lb) = mk("sub-b", b);
        let gates = BatchGates {
            manifests: vec![ma.clone(), mb.clone()],
            line_edits: vec![la, lb],
            carried_values: 0,
            validated: None,
            keyring: ReviewerKeyring::new(),
        };
        assert!(land_pair(&gates).0.is_ok());

        // Same line: the whole file collides and is named by path alone.
        let (mc, lc) = mk("sub-b", "one\ntwo\nthree\nfour!\n");
        let gates = BatchGates {
            manifests: vec![ma, mc],
            line_edits: vec![mk("sub-a", a).1, lc],
            carried_values: 0,
            validated: None,
            keyring: ReviewerKeyring::new(),
        };
        // a edits line 1 and c edits line 4: still disjoint.
        assert!(land_pair(&gates).0.is_ok());
        let (md, ld) = mk("sub-b", "One\ntwo\nthree\nfour\n");
        let gates = BatchGates {
            manifests: vec![mk("sub-a", a).0, md],
            line_edits: vec![mk("sub-a", a).1, ld],
            carried_values: 0,
            validated: None,
            keyring: ReviewerKeyring::new(),
        };
        let err = land_pair(&gates).0.unwrap_err();
        assert!(
            matches!(err, WorkError::BatchOverlap { ref paths, .. }
                if paths == &vec!["NOTES.md at base line 1".to_owned()]),
            "{err}"
        );
    }

    mod line_disjoint_props {
        use omoplata_algebra::{apply, commute, merge3, Commutation};
        use proptest::prelude::*;

        use super::super::*;

        /// Replace `base[at..at + len]` by `with` (clamped to the base).
        fn edit(base: &[String], at: usize, len: usize, with: &[String]) -> String {
            let at = at.min(base.len());
            let end = (at + len).min(base.len());
            let mut out: Vec<String> = base[..at].to_vec();
            out.extend_from_slice(with);
            out.extend_from_slice(&base[end..]);
            out.iter().map(|l| format!("{l}\n")).collect()
        }

        fn lines() -> impl Strategy<Value = Vec<String>> {
            prop::collection::vec("[a-d]", 0..3)
        }

        proptest! {
            /// The sharpened rule is symmetric (B1), and whenever it admits a
            /// pair that shares a definition, both application orders agree and
            /// the three-way merge is clean (L3 + I10/I5).
            #[test]
            fn admitted_pairs_merge_cleanly_in_either_order(
                n in 1usize..8,
                (at_a, len_a, with_a) in (0usize..8, 0usize..3, lines()),
                (at_b, len_b, with_b) in (0usize..8, 0usize..3, lines()),
            ) {
                let base_lines: Vec<String> = (0..n).map(|i| format!("line{i}")).collect();
                let base: String = base_lines.iter().map(|l| format!("{l}\n")).collect();
                let a = edit(&base_lines, at_a, len_a, &with_a);
                let b = edit(&base_lines, at_b, len_b, &with_b);
                let whole: BTreeSet<String> =
                    std::iter::once(WHOLE_FILE_SUPPORT.to_owned()).collect();
                let man: BTreeMap<String, BTreeSet<String>> =
                    std::iter::once(("f".to_owned(), whole)).collect();
                let la: BTreeMap<String, Patch> =
                    std::iter::once(("f".to_owned(), line_edit(&base, &a))).collect();
                let lb: BTreeMap<String, Patch> =
                    std::iter::once(("f".to_owned(), line_edit(&base, &b))).collect();

                let ab = pair_collisions(&man, Some(&la), &man, Some(&lb));
                let ba = pair_collisions(&man, Some(&lb), &man, Some(&la));
                prop_assert_eq!(ab.is_empty(), ba.is_empty());

                if ab.is_empty() {
                    let (pa, pb) = (&la["f"], &lb["f"]);
                    let Commutation::Independent { p_rebased, q_rebased } = commute(pa, pb) else {
                        return Err(TestCaseError::fail("admitted but not independent"));
                    };
                    let d = Doc::from_str(&base);
                    let one = apply(&q_rebased, &apply(pa, &d).unwrap()).unwrap();
                    let two = apply(&p_rebased, &apply(pb, &d).unwrap()).unwrap();
                    prop_assert_eq!(&one, &two);
                    let m = merge3(&d, &Doc::from_str(&a), &Doc::from_str(&b));
                    prop_assert!(m.is_clean());
                    prop_assert_eq!(&m.merged, &one);
                }
            }
        }
    }
}
