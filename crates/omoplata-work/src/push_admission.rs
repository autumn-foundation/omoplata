//! Admitting a **pushed** submission on the landing authority (ADR-0026).
//!
//! `omo push` hands a submission and its change tips to a remote. Since
//! ADR-0010 the remote landed it on the spot; with `omo push --enqueue` (and
//! `POST /enqueue`) it records the push and puts the submission in its
//! persistent landing queue (ADR-0020) for its runner to land later. Once a
//! push is waiting there, the remote owes the pusher one promise: **what the
//! runner lands is what was queued.** [`admit_push`] is the decision that keeps
//! that promise, for queued pushes and synchronous ones alike:
//!
//! * a push may not move the tip of a change that belongs to a submission
//!   waiting in any queue (W1), and may not replace the stored record of a
//!   waiting submission with a different one (W6). Withdraw the entry first
//!   (`omo queue dequeue` on the remote) to change it;
//! * re-pushing a submission that is already waiting in the queue, unchanged,
//!   is a no-op that reports the existing entry (W2), so a client can retry a
//!   push whose reply it lost;
//! * otherwise the push is admitted: the caller stores the record, moves only
//!   the pushed changes' refs (W3) and enqueues (W4, W5), all under one hold
//!   of the repository lock.
//!
//! The decision is machine-checked in `verus/omoplata_push_queue_model.rs`
//! (W1-W6); the caller-side transaction lives in the CLI.

use std::collections::BTreeMap;

use omoplata_identity::{ChangeId, CommitId, Submission, SubmissionId};

use crate::error::WorkError;
use crate::landing::{EntrySeq, LandingQueue};

/// What the authority should do with an admissible push.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushAdmission {
    /// Store the submission, move its change refs, and (for an enqueueing
    /// push) add it to the back of the queue.
    Admit,
    /// The same submission, at the same tips, is already waiting in this
    /// queue as this entry: change nothing and report it.
    AlreadyQueued(EntrySeq),
}

/// Decide whether `submission`, pushed at `tips` for `queue`, may be admitted
/// against the authority's current `refs` and landing queue `lq`.
///
/// `stored` returns the authority's stored record of a submission, if any; it
/// is consulted only for submissions waiting in `lq`. `tips` must already have
/// passed `require_own_refs` (each names one of the submission's changes,
/// once).
///
/// # Errors
///
/// * [`WorkError::QueuedSubmissionChanged`] — the submission is waiting in
///   some queue under a different stored record.
/// * [`WorkError::QueuedTipFrozen`] — a tip would move a change of a waiting
///   submission.
pub fn admit_push<F>(
    lq: &LandingQueue,
    refs: &BTreeMap<String, CommitId>,
    stored: F,
    submission: &Submission,
    queue: &str,
    tips: &[(ChangeId, CommitId)],
) -> Result<PushAdmission, WorkError>
where
    F: Fn(&SubmissionId) -> Option<Submission>,
{
    for entry in lq.pending() {
        let Some(record) = stored(&entry.submission) else {
            continue;
        };
        if record.id == submission.id && &record != submission {
            return Err(WorkError::QueuedSubmissionChanged {
                submission: submission.id.to_string(),
                queue: entry.queue.clone(),
                seq: entry.seq.0,
            });
        }
        for (change, tip) in tips {
            if record.changes.contains(change) && refs.get(change.as_str()) != Some(tip) {
                return Err(WorkError::QueuedTipFrozen {
                    change: change.to_string(),
                    submission: record.id.to_string(),
                    queue: entry.queue.clone(),
                    seq: entry.seq.0,
                });
            }
        }
    }
    Ok(lq
        .pending_in(Some(queue))
        .find(|e| e.submission == submission.id)
        .map_or(PushAdmission::Admit, |e| {
            PushAdmission::AlreadyQueued(e.seq)
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sub(id: &str, changes: &[&str]) -> Submission {
        let mut s = Submission::new(
            SubmissionId::new(id),
            format!("title {id}"),
            changes.iter().map(|c| ChangeId::new(*c)).collect(),
            "agent",
        );
        s.approve("rev");
        s
    }

    fn tips(pairs: &[(&str, &str)]) -> Vec<(ChangeId, CommitId)> {
        pairs
            .iter()
            .map(|(c, t)| (ChangeId::new(*c), CommitId::new(*t)))
            .collect()
    }

    fn refs(pairs: &[(&str, &str)]) -> BTreeMap<String, CommitId> {
        pairs
            .iter()
            .map(|(c, t)| ((*c).to_owned(), CommitId::new(*t)))
            .collect()
    }

    fn store(subs: &[Submission]) -> impl Fn(&SubmissionId) -> Option<Submission> + '_ {
        move |id| subs.iter().find(|s| &s.id == id).cloned()
    }

    #[test]
    fn fresh_push_into_an_empty_queue_is_admitted() {
        let lq = LandingQueue::new();
        let s = sub("s1", &["c1"]);
        let got = admit_push(
            &lq,
            &refs(&[]),
            store(&[]),
            &s,
            "trunk",
            &tips(&[("c1", "t1")]),
        );
        assert_eq!(got.ok(), Some(PushAdmission::Admit));
    }

    #[test]
    fn identical_repush_reports_the_existing_entry() {
        let mut lq = LandingQueue::new();
        let seq = lq.enqueue(SubmissionId::new("s1"), "trunk").ok();
        let s = sub("s1", &["c1"]);
        let stored = [s.clone()];
        let got = admit_push(
            &lq,
            &refs(&[("c1", "t1")]),
            store(&stored),
            &s,
            "trunk",
            &tips(&[("c1", "t1")]),
        );
        assert_eq!(got.ok(), seq.map(PushAdmission::AlreadyQueued));
    }

    #[test]
    fn repush_at_a_new_tip_while_waiting_is_refused() {
        let mut lq = LandingQueue::new();
        lq.enqueue(SubmissionId::new("s1"), "trunk").ok();
        let s = sub("s1", &["c1"]);
        let stored = [s.clone()];
        let err = admit_push(
            &lq,
            &refs(&[("c1", "t1")]),
            store(&stored),
            &s,
            "trunk",
            &tips(&[("c1", "t2")]),
        )
        .err();
        assert!(matches!(
            err,
            Some(WorkError::QueuedTipFrozen { ref change, ref submission, seq: 0, .. })
                if change == "c1" && submission == "s1"
        ));
    }

    #[test]
    fn another_submission_cannot_move_a_waiting_change() {
        // s2 shares c1 with the waiting s1 and tries to move it.
        let mut lq = LandingQueue::new();
        lq.enqueue(SubmissionId::new("s1"), "release").ok();
        let stored = [sub("s1", &["c1"])];
        let s2 = sub("s2", &["c1", "c2"]);
        let err = admit_push(
            &lq,
            &refs(&[("c1", "t1")]),
            store(&stored),
            &s2,
            "trunk",
            &tips(&[("c1", "t9"), ("c2", "u1")]),
        )
        .err();
        assert!(matches!(
            err,
            Some(WorkError::QueuedTipFrozen { ref submission, ref queue, .. })
                if submission == "s1" && queue == "release"
        ));
    }

    #[test]
    fn sharing_a_waiting_change_at_its_current_tip_is_fine() {
        let mut lq = LandingQueue::new();
        lq.enqueue(SubmissionId::new("s1"), "trunk").ok();
        let stored = [sub("s1", &["c1"])];
        let s2 = sub("s2", &["c1", "c2"]);
        let got = admit_push(
            &lq,
            &refs(&[("c1", "t1")]),
            store(&stored),
            &s2,
            "trunk",
            &tips(&[("c1", "t1"), ("c2", "u1")]),
        );
        assert_eq!(got.ok(), Some(PushAdmission::Admit));
    }

    #[test]
    fn changed_record_of_a_waiting_submission_is_refused() {
        let mut lq = LandingQueue::new();
        lq.enqueue(SubmissionId::new("s1"), "trunk").ok();
        let stored = [sub("s1", &["c1"])];
        let mut edited = sub("s1", &["c1"]);
        edited.title = "a different title".to_owned();
        let err = admit_push(
            &lq,
            &refs(&[("c1", "t1")]),
            store(&stored),
            &edited,
            "trunk",
            &tips(&[("c1", "t1")]),
        )
        .err();
        assert!(matches!(
            err,
            Some(WorkError::QueuedSubmissionChanged { ref submission, .. }) if submission == "s1"
        ));
    }

    #[test]
    fn waiting_in_another_queue_still_admits_this_one() {
        // Q2 allows one submission in several queues; the same record at the
        // same tips may join a second queue.
        let mut lq = LandingQueue::new();
        lq.enqueue(SubmissionId::new("s1"), "trunk").ok();
        let s = sub("s1", &["c1"]);
        let stored = [s.clone()];
        let got = admit_push(
            &lq,
            &refs(&[("c1", "t1")]),
            store(&stored),
            &s,
            "release",
            &tips(&[("c1", "t1")]),
        );
        assert_eq!(got.ok(), Some(PushAdmission::Admit));
    }

    #[test]
    fn a_waiting_entry_without_a_record_freezes_nothing() {
        let mut lq = LandingQueue::new();
        lq.enqueue(SubmissionId::new("ghost"), "trunk").ok();
        let s = sub("s1", &["c1"]);
        let got = admit_push(
            &lq,
            &refs(&[("c1", "t1")]),
            store(&[]),
            &s,
            "trunk",
            &tips(&[("c1", "t2")]),
        );
        assert_eq!(got.ok(), Some(PushAdmission::Admit));
    }
}
