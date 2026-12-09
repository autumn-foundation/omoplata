//! The **persistent landing queue** (ADR-0020, ADR-0008 Option C).
//!
//! `omo land` applies a queue's policy and lands synchronously. This module
//! adds standing queue membership: a submission is *enqueued* into a named
//! queue, sits there (visible to the `queued()` revset) until the single
//! landing runner reaches it, and is then either landed or refused. The record
//! lives at `.omoplata/landing-queue.json`, written crash-atomically and only
//! under the repository lock, like every other piece of mutable state.
//!
//! The model is small on purpose and machine-checked in
//! `verus/omoplata_landing_queue_model.rs`:
//!
//! * **Q1 (sequence order)** — every entry gets a fresh [`EntrySeq`] from a
//!   counter that only grows, so pending entries are strictly ordered by seq
//!   and every seq handed out is below [`LandingQueue::next_seq`].
//! * **Q2 (no duplicate membership)** — a submission is pending in a queue at
//!   most once; a second enqueue is refused.
//! * **Q3 (FIFO)** — [`LandingQueue::head`] is the pending entry with the
//!   smallest seq among those the filter selects.
//! * **Q4 (processed once)** — [`LandingQueue::complete`] moves an entry out of
//!   `pending` exactly once; a completed seq can never be pending again,
//!   because new seqs are always larger than every seq already handed out.
//! * **Q5 (the runner drains)** — completing the head strictly shrinks the
//!   pending set the runner is draining, so a drain terminates.
//! * **D1-D6 (batched draining, ADR-0025)** — [`LandingQueue::batch`] is the
//!   head plus the same-queue entries right behind it, a prefix of the
//!   filtered landing order; any non-empty prefix of a batch is a batch, so
//!   the runner may trim or bisect one, and an entry is refused only by an
//!   attempt that held it alone.
//!
//! The runner itself (gate, reconcile, land) is the CLI's `land_core`; this
//! module owns only membership and outcomes, the same driver-proposes /
//! kernel-admits split as [`QueueGates`](crate::QueueGates).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use omoplata_identity::{CommitId, Submission, SubmissionId};
use omoplata_store::{atomic_write, Repository};
use serde::{Deserialize, Serialize};

use crate::error::WorkError;
use crate::landed_ref::find_landing;

/// How many processed entries the queue file keeps as history. Older
/// outcomes are dropped; the op log keeps the landings themselves.
pub const HISTORY_LIMIT: usize = 200;

/// The position of an entry in the landing queue: a monotonic sequence
/// number, unique across the life of the repository's queue file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct EntrySeq(pub u64);

impl std::fmt::Display for EntrySeq {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// One submission waiting in one queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingEntry {
    /// Its position: the runner lands entries in increasing `seq` order.
    pub seq: EntrySeq,
    /// The submission to land.
    pub submission: SubmissionId,
    /// The named queue (ADR-0009) it lands into.
    pub queue: String,
}

/// What the runner did with an entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum EntryOutcome {
    /// The queue's policy admitted it and it landed.
    Landed {
        /// The landing's summary line.
        message: String,
        /// Conflict values the queue's reconciled head carries after it.
        carried: usize,
        /// How many entries landed together in the one landing that took
        /// this entry (ADR-0025); 1 when it landed alone. Files written
        /// before batching have no field and read as 1.
        #[serde(default = "one", skip_serializing_if = "is_one")]
        batch: usize,
    },
    /// The queue's policy (or the landing itself) refused it. Nothing landed.
    Refused {
        /// Why, as the landing reported it.
        reason: String,
    },
}

#[allow(clippy::missing_const_for_fn)] // serde's `default` needs a plain fn.
fn one() -> usize {
    1
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde passes a reference.
fn is_one(n: &usize) -> bool {
    *n == 1
}

impl EntryOutcome {
    /// Whether the entry landed.
    #[must_use]
    pub const fn is_landed(&self) -> bool {
        matches!(self, Self::Landed { .. })
    }
}

/// An entry the runner has finished with, and what happened to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessedEntry {
    /// The entry as it was queued.
    #[serde(flatten)]
    pub entry: PendingEntry,
    /// The runner's verdict.
    #[serde(flatten)]
    pub outcome: EntryOutcome,
}

/// The repository's persistent landing queue (ADR-0020).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandingQueue {
    /// The seq the next enqueue receives. Only ever grows (Q1, Q4).
    next_seq: u64,
    /// Waiting entries, strictly increasing by seq (Q1).
    pending: Vec<PendingEntry>,
    /// The most recent [`HISTORY_LIMIT`] outcomes, oldest first.
    #[serde(default)]
    processed: Vec<ProcessedEntry>,
}

impl LandingQueue {
    /// An empty queue.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The canonical path: `.omoplata/landing-queue.json`.
    #[must_use]
    pub fn path_in(repo: &Repository) -> PathBuf {
        repo.control_dir().join("landing-queue.json")
    }

    /// The seq the next enqueue will receive.
    #[must_use]
    pub const fn next_seq(&self) -> EntrySeq {
        EntrySeq(self.next_seq)
    }

    /// Every waiting entry, in landing order.
    #[must_use]
    pub fn pending(&self) -> &[PendingEntry] {
        &self.pending
    }

    /// Waiting entries in `queue` (every queue when `None`), in landing order.
    pub fn pending_in<'a>(
        &'a self,
        queue: Option<&'a str>,
    ) -> impl Iterator<Item = &'a PendingEntry> + 'a {
        self.pending
            .iter()
            .filter(move |e| queue.is_none_or(|q| e.queue == q))
    }

    /// Recent outcomes, oldest first.
    #[must_use]
    pub fn processed(&self) -> &[ProcessedEntry] {
        &self.processed
    }

    /// Add `submission` to the back of `queue`, returning its seq.
    ///
    /// # Errors
    ///
    /// [`WorkError::AlreadyQueued`] if the submission is already waiting in
    /// that queue (Q2). It may wait in several *different* queues at once.
    pub fn enqueue(
        &mut self,
        submission: SubmissionId,
        queue: impl Into<String>,
    ) -> Result<EntrySeq, WorkError> {
        let queue = queue.into();
        if let Some(existing) = self
            .pending
            .iter()
            .find(|e| e.submission == submission && e.queue == queue)
        {
            return Err(WorkError::AlreadyQueued {
                submission: submission.to_string(),
                queue,
                seq: existing.seq.0,
            });
        }
        let seq = EntrySeq(self.next_seq);
        self.next_seq = self.next_seq.saturating_add(1);
        self.pending.push(PendingEntry {
            seq,
            submission,
            queue,
        });
        Ok(seq)
    }

    /// Withdraw `submission` from `queue` before the runner reaches it.
    ///
    /// # Errors
    ///
    /// [`WorkError::NotQueued`] if it is not waiting there.
    pub fn dequeue(
        &mut self,
        submission: &SubmissionId,
        queue: &str,
    ) -> Result<PendingEntry, WorkError> {
        let idx = self
            .pending
            .iter()
            .position(|e| &e.submission == submission && e.queue == queue)
            .ok_or_else(|| WorkError::NotQueued {
                submission: submission.to_string(),
                queue: queue.to_owned(),
            })?;
        Ok(self.pending.remove(idx))
    }

    /// The entry the runner lands next: the oldest pending entry in `queue`
    /// (in any queue when `None`) — Q3.
    #[must_use]
    pub fn head(&self, queue: Option<&str>) -> Option<&PendingEntry> {
        self.pending
            .iter()
            .find(|e| queue.is_none_or(|q| e.queue == q))
    }

    /// The entries the runner may land **together** next (ADR-0025): the
    /// head, then the entries right behind it in the filtered landing order,
    /// for as long as they target the head's queue, at most `max` in all
    /// (`max` 0 counts as 1). Empty exactly when [`head`](Self::head) is
    /// `None`.
    ///
    /// The result is always a prefix of [`pending_in`](Self::pending_in)
    /// (D2), so no entry lands ahead of an older entry the runner is
    /// draining, and it never mixes queues (D3). Every non-empty prefix of
    /// it has the same properties, which is what lets the runner trim or
    /// bisect a batch without breaking FIFO (D5).
    #[must_use]
    pub fn batch<'a>(&'a self, queue: Option<&'a str>, max: usize) -> Vec<&'a PendingEntry> {
        let mut order = self.pending_in(queue);
        let Some(head) = order.next() else {
            return Vec::new();
        };
        let max = max.max(1);
        let mut out = vec![head];
        for e in order {
            if out.len() >= max || e.queue != head.queue {
                break;
            }
            out.push(e);
        }
        out
    }

    /// Record the runner's verdict for the entry with `seq`, moving it from
    /// `pending` to the history (Q4). Returns `false`, changing nothing, if no
    /// such entry is pending — it was withdrawn while the runner worked on it,
    /// or another call already completed it.
    pub fn complete(&mut self, seq: EntrySeq, outcome: EntryOutcome) -> bool {
        let Some(idx) = self.pending.iter().position(|e| e.seq == seq) else {
            return false;
        };
        let entry = self.pending.remove(idx);
        self.processed.push(ProcessedEntry { entry, outcome });
        if self.processed.len() > HISTORY_LIMIT {
            let excess = self.processed.len() - HISTORY_LIMIT;
            self.processed.drain(..excess);
        }
        true
    }

    /// Whether the in-memory record satisfies Q1 and Q2. A loaded file that
    /// does not is refused rather than trusted.
    #[must_use]
    pub fn is_well_formed(&self) -> bool {
        let ordered = self.pending.windows(2).all(|w| w[0].seq < w[1].seq);
        let bounded = self.pending.iter().all(|e| e.seq.0 < self.next_seq);
        let unique = self.pending.iter().enumerate().all(|(i, a)| {
            self.pending[i + 1..]
                .iter()
                .all(|b| a.submission != b.submission || a.queue != b.queue)
        });
        ordered && bounded && unique
    }

    /// Persist crash-atomically (ADR-0008).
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

    /// Load from `path`. A missing file is an empty queue.
    ///
    /// # Errors
    ///
    /// [`WorkError::Io`] on a filesystem failure other than "not found", and
    /// [`WorkError::Decode`] for invalid JSON or a record that breaks Q1/Q2.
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
        let queue: Self =
            serde_json::from_slice(&bytes).map_err(|e| WorkError::Decode(e.to_string()))?;
        if !queue.is_well_formed() {
            return Err(WorkError::Decode(format!(
                "{}: pending entries are out of order or duplicated",
                path.display()
            )));
        }
        Ok(queue)
    }

    /// Locked, crash-atomic read-modify-write of the repository's landing
    /// queue, mirroring [`OpLog::mutate_locked`](crate::OpLog::mutate_locked).
    /// Nothing is saved if `f` fails.
    ///
    /// # Errors
    ///
    /// [`WorkError::Store`] if the lock cannot be taken, any error `f`
    /// returns, or the errors of [`load`](Self::load)/[`save`](Self::save).
    pub fn mutate_locked<F, T>(repo: &Repository, f: F) -> Result<T, WorkError>
    where
        F: FnOnce(&mut Self) -> Result<T, WorkError>,
    {
        let _guard = repo.lock()?;
        let path = Self::path_in(repo);
        let mut queue = Self::load(&path)?;
        let out = f(&mut queue)?;
        queue.save(&path)?;
        Ok(out)
    }
}

/// Whether `submission` has already landed in `queue` at its current content.
///
/// True when every change has a tip and the queue's landing ref for it
/// ([`find_landing`]: the ADR-0022 ref, or for trunk a pre-ADR-0022 ref that
/// really is trunk's) points at that tip. `is_registered` names the registered
/// queues. The runner uses this to recover after a crash between landing an
/// entry and recording its outcome, so the entry is not landed twice.
#[must_use]
pub fn is_landed_at_tip(
    refs: &BTreeMap<String, CommitId>,
    submission: &Submission,
    queue: &str,
    is_registered: impl Fn(&str) -> bool,
) -> bool {
    !submission.changes.is_empty()
        && submission.changes.iter().all(|change| {
            match (
                refs.get(change.as_str()),
                find_landing(refs, queue, change, &is_registered),
            ) {
                (Some(tip), Some((_, landed))) => tip == landed,
                _ => false,
            }
        })
}

/// The `queued(<queue>)` revset (ADR-0020).
///
/// The current tips of every change of every submission waiting in `queue`.
/// `submissions` maps a pending
/// entry's id to its submission; entries it lacks contribute nothing.
#[must_use]
pub fn queued_tips(
    queue: &LandingQueue,
    name: &str,
    refs: &BTreeMap<String, CommitId>,
    submissions: &BTreeMap<SubmissionId, Submission>,
) -> BTreeSet<CommitId> {
    queue
        .pending_in(Some(name))
        .filter_map(|entry| submissions.get(&entry.submission))
        .flat_map(|sub| sub.changes.iter())
        .filter_map(|change| refs.get(change.as_str()).cloned())
        .collect()
}

#[cfg(test)]
#[path = "landing_tests.rs"]
mod tests;
