//! The **bi-temporal operation log** — design doc §5.6, principle **P4**, and
//! invariant **I7**.
//!
//! The repository's mutable state is modelled as a set of **refs**
//! (`name -> `[`CommitId`]). Every mutation is an [`Operation`] carrying a
//! **transaction time**: a monotonic sequence number ([`Operation::seq`])
//! assigned when the operation is appended. The log is strictly append-only —
//! it never mutates or deletes a past entry — which is what makes the two time
//! axes (valid time in the change graph, transaction time here) jointly
//! queryable (Thesis claim 3, §5.6).
//!
//! # Expiry (ADR-0029)
//!
//! The one exception is [`OpLog::expire`], run only by `omo op expire`: it
//! folds the oldest operations into a [`Checkpoint`] that records the refs at
//! the horizon and the authoring base of every change still named by a ref.
//! It never rewrites a kept entry, keeps every `seq`, and only moves the
//! horizon to a point no kept `Undo` reaches across, so every answer the log
//! still gives is the answer it gave before (H1-H3,
//! `verus/omoplata_gc_model.rs`). What it forgets it reports as forgotten:
//! [`OpLog::refs_at`] returns `None` before the horizon, and undo stops there.
//!
//! # Undo is an inverse operation, not erasure (§5.6)
//!
//! > *"Undo is an inverse operation, not history erasure; the log never lies
//! > about what was believed."*
//!
//! [`OpLog::undo`] never shrinks the log. It appends a fresh [`OpKind::Undo`]
//! whose *effect* is the inverse of the most recent operation still in effect.
//! Undoing an [`OpKind::Undo`] is therefore a redo, obtained by the very same
//! mechanism. Which operations are "in effect" at a given transaction time is
//! recomputed by [`OpLog::refs_at`], so
//! `"what did we believe the refs were, as of transaction time t"` is a
//! first-class query rather than reflog archaeology.
//!
//! # Invariant I7
//!
//! > **I7 Op-log invertibility:** every operation has an inverse;
//! > `undo ∘ op ≡ identity` on repository state.
//!
//! Every [`OpKind`] variant records enough before/after data
//! (`old`/`new`, `from`/`to`) to be inverted without consulting any other
//! state, and [`OpLog::undo`] discharges the `undo ∘ op ≡ identity` half by
//! restoring the folded ref state. The obligations are annotated with
//! `// PROOF OBLIGATION (I7): …` at the relevant sites. Verus is not available
//! in this environment, so each obligation is backed by an executable unit test.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use omoplata_identity::{ChangeId, CommitId, Phase};
use omoplata_store::Repository;
use serde::{Deserialize, Serialize};

use crate::change_graph::SavedGraph;
use crate::error::WorkError;
use crate::landed_ref::PUBLIC_PREFIX;
use crate::stack::{StackEntry, StackVerb};

/// The kind of a repository mutation recorded in the [`OpLog`].
///
/// Each variant carries enough before/after data to be **invertible** on its
/// own (invariant I7): a [`SetRef`](OpKind::SetRef) knows both the `old` and
/// `new` target, a [`SetPhase`](OpKind::SetPhase) knows both `from` and `to`,
/// and an [`Undo`](OpKind::Undo) names the exact `target_seq` it inverts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpKind {
    /// Point a ref at a (possibly absent) commit.
    ///
    /// `old` is the target the ref had immediately before this operation
    /// (`None` if the ref did not exist); `new` is the target afterwards
    /// (`None` deletes the ref). Storing both makes the operation invertible.
    SetRef {
        /// The ref name, e.g. `"main"`.
        name: String,
        /// The target before this operation (`None` if the ref was absent).
        old: Option<CommitId>,
        /// The target after this operation (`None` deletes the ref).
        new: Option<CommitId>,
    },
    /// Advance (or record) the phase of a change.
    ///
    /// Both `from` and `to` are stored so the transition can be inverted.
    SetPhase {
        /// The change whose phase changed.
        change: ChangeId,
        /// The phase before this operation.
        from: Phase,
        /// The phase after this operation.
        to: Phase,
    },
    /// Record that a change auto-rebased its tip onto an advancing base
    /// (reduction **R4**, design doc §5.3 stacking + §5.4 rebase-over-conflicts).
    ///
    /// This is the **transaction-time** half of an auto-rebase: it stamps, at a
    /// monotonic `seq`, that the change moved from `old_tip` to `new_tip` by
    /// replaying onto `onto`, carrying `conflicts` conflict values forward (never
    /// blocking — §3 P3). The **valid-time** half is the supersession edge
    /// recorded in the [`ChangeGraph`](omoplata_identity::ChangeGraph); the two
    /// are jointly queryable (§5.6, Thesis claim 3).
    ///
    /// Like every other variant it is invertible on its own: it names both
    /// `old_tip` and `new_tip`, and when folded it points the change's ref
    /// (keyed by [`ChangeId`]) at `new_tip`, so [`OpLog::undo`] restores
    /// `old_tip` simply by deactivating this operation and letting the prior
    /// active operation win.
    Rebase {
        /// The change whose tip advanced.
        change: ChangeId,
        /// The change's tip before this rebase (restored on undo).
        old_tip: CommitId,
        /// The change's tip after this rebase.
        new_tip: CommitId,
        /// The commit this rebase replayed onto (the advanced base).
        onto: CommitId,
        /// How many conflict values the rebase carried forward (0 == clean).
        conflicts: usize,
    },
    /// Snapshot a workspace's working copy into a new commit (§5.1, P4).
    ///
    /// This is the transaction-time record of the everyday-loop `omo commit`
    /// verb: a workspace's working directory was snapshotted into a `tree`
    /// object (whose [`ObjectId`](omoplata_store::ObjectId), rendered as a
    /// [`CommitId`], *is* the new commit), advancing that workspace's
    /// current-change tip from `parent` to `tree`.
    ///
    /// Like every other variant it is invertible on its own (I7): it names both
    /// the `parent` tip (restored on undo) and the new `tree` tip, and when
    /// folded it points the change's ref (keyed by [`ChangeId`]) at `tree`. The
    /// valid-time half — that `tree` supersedes `parent` — is the `parent` field
    /// itself, mirroring how [`Rebase`](OpKind::Rebase) records `old_tip`.
    Commit {
        /// The workspace whose working copy was snapshotted.
        workspace: String,
        /// The change whose tip advances (the workspace's current change).
        change: ChangeId,
        /// The new commit: the snapshot tree's object id, as a [`CommitId`].
        tree: CommitId,
        /// The change's tip before this commit (`None` for the first commit).
        parent: Option<CommitId>,
        /// The commit message, if one was supplied.
        message: Option<String>,
    },
    /// Move a workspace's current-change pointer to another commit (checkout).
    ///
    /// The transaction-time record of `omo switch`: the workspace's
    /// current-change tip moved from `from` to `to`, and its working directory
    /// was re-materialized to `to`'s tree. Both endpoints are stored so the move
    /// is invertible (I7); when folded it points the change's ref at `to`.
    Switch {
        /// The workspace whose current pointer moved.
        workspace: String,
        /// The change whose tip pointer moved.
        change: ChangeId,
        /// The tip before the switch (`None` if the change had no tip).
        from: Option<CommitId>,
        /// The tip after the switch (the checkout target).
        to: CommitId,
        /// Whether the workspace carries on with the change in a directory that
        /// already held `to`, instead of starting it over from a checkout. The
        /// change then keeps the base it diffs from (ADR-0034).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        resumed: bool,
    },
    /// Resolve one carried conflict value (§5.4) into a new commit (issue #33,
    /// ADR-0011).
    ///
    /// The transaction-time record of `omo resolve apply`: the value at
    /// `path` (inside `definition`, when known) in `reconciled/<queue>` was
    /// replaced by the resolver's `choice`, and the resolved tree became the
    /// tip of a fresh resolution `change`, ready to land through the queue.
    ///
    /// Invertible on its own like [`Commit`](OpKind::Commit) (I7): it names the
    /// change's prior tip (`parent`, always `None` for a fresh resolution
    /// change) and the new `tree`; when folded it points the change's ref at
    /// `tree`, and undoing it drops that insert.
    Resolve {
        /// The queue whose reconciled head carried the value.
        queue: String,
        /// Tree-relative path of the file that carried the value.
        path: String,
        /// The definition containing the value, when known.
        definition: Option<String>,
        /// How it was resolved: `take onto`, `take mine`, or `edit`.
        choice: String,
        /// The resolution change whose tip this sets.
        change: ChangeId,
        /// The change's tip before this operation (`None` when fresh).
        parent: Option<CommitId>,
        /// The resolved tree, as a [`CommitId`].
        tree: CommitId,
    },
    /// Rewrite a workspace's stack of changes (§5.9, ADR-0035): start a change on
    /// top of another, or amend, absorb, reorder, split or fold.
    ///
    /// One operation moves every change it touches, so an undo takes the whole
    /// step back. When folded it points the ref of each change in `after` at its
    /// tip and removes the refs of changes that are only in `before`. It names
    /// both states in full, so it is invertible on its own like every other
    /// variant (I7).
    Restack {
        /// The workspace whose stack it is.
        workspace: String,
        /// What was done.
        verb: StackVerb,
        /// The change the workspace was editing before.
        from: ChangeId,
        /// The change the workspace is editing after.
        to: ChangeId,
        /// The stack before, bottom first.
        before: Vec<StackEntry>,
        /// The stack after, bottom first.
        after: Vec<StackEntry>,
    },
    /// Invert the operation at transaction time `target_seq`.
    ///
    /// This is how undo (and, when `target_seq` names another `Undo`, redo) is
    /// recorded: as a new operation, never as a deletion.
    Undo {
        /// The [`Operation::seq`] of the operation this one inverts.
        target_seq: u64,
    },
}

impl OpKind {
    /// A short, human-readable one-line summary for `omo op log`.
    #[must_use]
    pub fn summary(&self) -> String {
        match self {
            OpKind::SetRef { name, old, new } => {
                let render = |c: &Option<CommitId>| {
                    c.as_ref()
                        .map_or_else(|| "∅".to_owned(), ToString::to_string)
                };
                format!("set-ref {name} {} -> {}", render(old), render(new))
            }
            OpKind::SetPhase { change, from, to } => {
                format!("set-phase {change} {from:?} -> {to:?}")
            }
            OpKind::Rebase {
                change,
                old_tip,
                new_tip,
                onto,
                conflicts,
            } => {
                let carried = if *conflicts == 0 {
                    "clean".to_owned()
                } else {
                    format!("{conflicts} conflict(s)")
                };
                format!("rebase {change} {old_tip} -> {new_tip} onto {onto} ({carried})")
            }
            OpKind::Commit {
                workspace,
                change,
                tree,
                parent,
                message,
            } => {
                let from = parent
                    .as_ref()
                    .map_or_else(|| "∅".to_owned(), ToString::to_string);
                let msg = message
                    .as_ref()
                    .map_or_else(String::new, |m| format!(" \"{m}\""));
                format!("commit [{workspace}] {change} {from} -> {tree}{msg}")
            }
            OpKind::Switch {
                workspace,
                change,
                from,
                to,
                ..
            } => {
                let from = from
                    .as_ref()
                    .map_or_else(|| "∅".to_owned(), ToString::to_string);
                format!("switch [{workspace}] {change} {from} -> {to}")
            }
            OpKind::Resolve {
                queue,
                path,
                definition,
                choice,
                change,
                tree,
                ..
            } => {
                let at = definition
                    .as_ref()
                    .map_or_else(|| path.clone(), |d| format!("{path} {d}"));
                format!("resolve [{queue}] {at} ({choice}) {change} -> {tree}")
            }
            OpKind::Restack {
                workspace,
                verb,
                after,
                ..
            } => {
                let names: Vec<&str> = after.iter().map(|e| e.change.as_str()).collect();
                format!("stack [{workspace}] {verb}: [{}]", names.join(", "))
            }
            OpKind::Undo { target_seq } => format!("undo #{target_seq}"),
        }
    }
}

/// A single, immutable entry in the operation log.
///
/// `seq` is the transaction time: it is assigned on append, strictly increases,
/// and equals the entry's index in the log. `time` is an *optional*,
/// caller-supplied wall-clock label — the library never reads the system clock,
/// so logs stay deterministic in tests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operation {
    /// Transaction time: the monotonic sequence number assigned on append.
    pub seq: u64,
    /// What the operation did.
    pub kind: OpKind,
    /// An optional human note describing the operation.
    pub note: Option<String>,
    /// An optional caller-supplied wall-clock label (never read from the system
    /// clock by this library, keeping the log deterministic).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    /// The first operation of the step this one belongs to, if the step took
    /// more than one (ADR-0035). A landing, say, moves the landed refs and the
    /// queue's head; [`OpLog::undo_step`] takes them back together.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<u64>,
}

/// An append-only, bi-temporal operation log (§5.6).
///
/// See the [module documentation](self) for the undo/redo model and the
/// transaction-time query [`refs_at`](OpLog::refs_at).
#[derive(Debug, Default, Clone)]
pub struct OpLog {
    /// What the operations folded away by [`expire`](OpLog::expire) still
    /// answer (ADR-0029). `None` for a log that has never been expired.
    checkpoint: Option<Checkpoint>,
    /// The kept operations, oldest first. Their `seq`s are consecutive and
    /// start at the checkpoint's [`next`](Checkpoint::next) (or 0).
    ops: Vec<Operation>,
}

/// The state that the operations below an op-log **horizon** leave behind
/// once [`OpLog::expire`] folds them away (ADR-0029).
///
/// A checkpoint holds exactly what later operations and queries still need:
/// the refs as of the horizon, and, for every change still named by a ref,
/// the refs as of its first snapshot (its authoring base). Everything else
/// those operations recorded (undoable steps, as-of views of other times) is
/// gone, and queries that would need it say so instead of guessing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    /// The transaction time of the first kept operation: every operation with
    /// a lower `seq` was folded into this checkpoint.
    pub next: u64,
    /// The refs as of transaction time `next - 1`.
    pub refs: BTreeMap<String, CommitId>,
    /// For each change whose first snapshot was folded: that snapshot's
    /// transaction time.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub authored: BTreeMap<String, u64>,
    /// The landed state as of the first snapshot of each change in `authored`
    /// that still had a ref at the horizon: the
    /// `public/…` and `reconciled/…` refs then, which is all a landing reads
    /// from an authoring base. Other refs (change tips) are left out so a
    /// view does not keep every old snapshot alive.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub views: BTreeMap<u64, BTreeMap<String, CommitId>>,
    /// The tree each change in `authored` is known to have started from
    /// ([`ChangeStart::held`]), for those that still had a ref at the horizon
    /// (ADR-0033, ADR-0034). Missing in checkpoints written before it was kept.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub first: BTreeMap<String, CommitId>,
    /// The rest of what is known about those starts (ADR-0034), where there is
    /// anything to say.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub starts: BTreeMap<String, ChangeStart>,
    /// The change graph as of the horizon (ADR-0035): each live change's parent
    /// and current revision. Checkpoints written before it was kept had no stacks
    /// to lose; loading one makes the graph from its refs.
    #[serde(default, skip_serializing_if = "SavedGraph::is_empty")]
    pub graph: SavedGraph,
    /// When each `git/published/…` ref was last set ([`OpLog::set_at`]).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub set_at: BTreeMap<String, u64>,
}

/// The refs that say which content of a git branch omo holds (ADR-0037):
/// `git/published/<branch>`.
pub const PUBLISHED_PREFIX: &str = "git/published/";

/// How a change's current content came to be (ADR-0034): what landing needs to
/// tell a deleted file from one the change never had.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeStart {
    /// Whether a workspace checked the change out anew ([`OpKind::Switch`])
    /// rather than the change beginning with its first snapshot.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restarted: bool,
    /// The tree the working copy is known to have started from. `None` when
    /// the content was last set from outside, by a push say, so nothing is
    /// known about what its author had on disk. A checkpoint keeps it in
    /// [`Checkpoint::first`].
    #[serde(skip)]
    pub held: Option<CommitId>,
    /// Whether `held` is known to be another change's work
    /// ([`crate::copied_from`]). Only a checkpoint sets it, because expiry drops
    /// the revision of the other change that shows it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub copied: bool,
    /// The change's landings made from this same working copy, by landed ref.
    /// One that is missing here landed content of another checkout or a push.
    /// All of them count, because undoing one makes an earlier one live again; a
    /// checkpoint keeps only those live at its horizon, which no undo crosses.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub landings: BTreeMap<String, BTreeSet<CommitId>>,
    /// The change's other landings since it was last started over. It diffs from
    /// them too, but its working copy may never have held all of them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub earlier: BTreeMap<String, BTreeSet<CommitId>>,
}

impl ChangeStart {
    /// The working copy is not, or not known to be, the one that made the
    /// landings so far. The change still diffs from them.
    fn leave_working_copy(&mut self, held: Option<CommitId>) {
        self.held = held;
        self.copied = false;
        for (name, tips) in std::mem::take(&mut self.landings) {
            self.earlier.entry(name).or_default().extend(tips);
        }
    }

    /// Whether `held` is another change's work: that change had the same tree
    /// before `change` started at `seq`.
    pub(crate) fn is_copy(&self, change: &str, seq: u64, graph: &SavedGraph) -> bool {
        let Some(held) = &self.held else {
            return false;
        };
        self.copied
            || graph.changes().any(|(other, node)| {
                let mut before = node.revisions.iter().filter(|r| r.seq < seq);
                other.as_str() != change && before.any(|r| r.tree == *held)
            })
    }

    /// Whether the change diffs from `tip` once that is its landing at
    /// `landed_ref`: it does unless the change was started over since.
    #[must_use]
    pub fn builds_on(&self, landed_ref: &str, tip: &CommitId) -> bool {
        let earlier = self.earlier.get(landed_ref);
        !self.restarted
            || self.has_landed(landed_ref, tip)
            || earlier.is_some_and(|tips| tips.contains(tip))
    }

    /// Whether this working copy landed `tip` at `landed_ref`.
    #[must_use]
    pub fn has_landed(&self, landed_ref: &str, tip: &CommitId) -> bool {
        self.landings
            .get(landed_ref)
            .is_some_and(|tips| tips.contains(tip))
    }
}

/// The first line of an expired log's file: `{"checkpoint": {...}}`.
#[derive(Serialize, Deserialize)]
struct CheckpointLine {
    checkpoint: Checkpoint,
}

/// The refs a change was authored against: what [`OpLog::authored_refs`]
/// returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthoredBase {
    /// The refs as of the change's first snapshot.
    At(BTreeMap<String, CommitId>),
    /// The change has no snapshot in the log: it was set directly by a ref.
    Unrecorded,
    /// The change's first snapshot was folded into a checkpoint that kept no
    /// view of that time.
    Expired,
}

/// What [`OpLog::expire`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExpireStats {
    /// The horizon before the call: the first kept `seq` (0 if never expired).
    pub from: u64,
    /// The horizon after the call.
    pub to: u64,
    /// Operations folded into the checkpoint by this call.
    pub folded: usize,
    /// Changes whose authoring base the checkpoint keeps.
    pub authored: usize,
}

impl OpLog {
    /// Create an empty operation log.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The checkpoint the kept operations start from, if the log was ever
    /// expired (ADR-0029).
    #[must_use]
    pub fn checkpoint(&self) -> Option<&Checkpoint> {
        self.checkpoint.as_ref()
    }

    /// The transaction time of the oldest kept operation: 0 for a log that was
    /// never expired. [`refs_at`](Self::refs_at) answers every time from
    /// `first_seq() - 1` on.
    #[must_use]
    pub fn first_seq(&self) -> u64 {
        self.checkpoint.as_ref().map_or(0, |c| c.next)
    }

    /// Borrow every kept operation, oldest first: every operation ever
    /// appended, unless [`expire`](Self::expire) folded the oldest into a
    /// [`Checkpoint`].
    ///
    /// The slice includes undone operations and the `Undo` entries themselves —
    /// the log never lies about what was believed (§5.6).
    #[must_use]
    pub fn operations(&self) -> &[Operation] {
        &self.ops
    }

    /// The transaction time that the next appended operation will receive.
    #[must_use]
    pub fn next_seq(&self) -> u64 {
        self.ops
            .last()
            .map_or_else(|| self.first_seq(), |op| op.seq.saturating_add(1))
    }

    /// The kept operation at transaction time `seq`, if any.
    #[must_use]
    pub fn get(&self, seq: u64) -> Option<&Operation> {
        let idx = usize::try_from(seq.checked_sub(self.first_seq())?).ok()?;
        self.ops.get(idx).filter(|op| op.seq == seq)
    }

    /// Append a mutation, assigning it the next transaction-time `seq`.
    ///
    /// The log is append-only: this never mutates or deletes a past entry. The
    /// appended operation's `time` is `None`; use [`append_at`](OpLog::append_at)
    /// to attach a deterministic wall-clock label.
    pub fn append(&mut self, kind: OpKind, note: Option<String>) -> &Operation {
        self.append_at(kind, note, None)
    }

    /// Append a mutation with an explicit, caller-supplied wall-clock `time`.
    ///
    /// The library never reads the system clock; the label is stored verbatim so
    /// logs remain deterministic under test.
    pub fn append_at(
        &mut self,
        kind: OpKind,
        note: Option<String>,
        time: Option<String>,
    ) -> &Operation {
        let seq = self.next_seq();
        let idx = self.ops.len();
        self.ops.push(Operation {
            seq,
            kind,
            note,
            time,
            step: None,
        });
        // `idx` is the index just pushed to, so this never panics.
        &self.ops[idx]
    }

    /// Convenience: point `name` at `new` (or delete it when `new` is `None`),
    /// capturing the current target as `old` so the operation is invertible.
    pub fn set_ref(
        &mut self,
        name: impl Into<String>,
        new: Option<CommitId>,
        note: Option<String>,
    ) -> &Operation {
        let name = name.into();
        let old = self.refs_now().get(&name).cloned();
        self.append(OpKind::SetRef { name, old, new }, note)
    }

    /// Undo the most recent operation still in effect, by appending its inverse.
    ///
    /// This never shrinks the log (§5.6): it appends a new [`OpKind::Undo`]
    /// targeting the highest-`seq` operation currently active. Because an
    /// `Undo` entry is itself an operation, undoing one that is active performs
    /// a **redo**.
    ///
    /// # Errors
    ///
    /// [`WorkError::NothingToUndo`] if no operation is currently in effect
    /// (an empty log, or one whose every operation has been undone).
    ///
    /// PROOF OBLIGATION (I7): the appended inverse restores the folded ref state
    /// to what it was before the target operation — `undo ∘ op ≡ identity` — as
    /// exercised by the `undo_restores_prior_ref_state` and `redo_reapplies`
    /// tests.
    pub fn undo(&mut self) -> Result<&Operation, WorkError> {
        let target = self.newest_active().ok_or(WorkError::NothingToUndo)?.seq;
        Ok(self.append(OpKind::Undo { target_seq: target }, None))
    }

    fn newest_active(&self) -> Option<&Operation> {
        let active = self.active(u64::MAX);
        self.ops
            .iter()
            .zip(active)
            .rev()
            .find_map(|(op, active)| active.then_some(op))
    }

    /// Undo the most recent **step** still in effect: the newest active
    /// operation and the others recorded with it ([`Operation::step`]), newest
    /// first. Returns the operations undone. Undoing an undone step redoes it.
    ///
    /// # Errors
    ///
    /// [`WorkError::NothingToUndo`] if no operation is in effect.
    pub fn undo_step(&mut self) -> Result<Vec<u64>, WorkError> {
        let newest = self.newest_active().ok_or(WorkError::NothingToUndo)?;
        let step = newest.step.unwrap_or(newest.seq);
        let targets: Vec<u64> = self
            .ops
            .iter()
            .zip(self.active(u64::MAX))
            .filter(|(op, active)| *active && (op.seq == step || op.step == Some(step)))
            .map(|(op, _)| op.seq)
            .rev()
            .collect();
        for target_seq in &targets {
            let target_seq = *target_seq;
            self.append(OpKind::Undo { target_seq }, None);
        }
        Ok(targets)
    }

    /// Undo every operation after `seq`, newest first, so that the refs and the
    /// change graph are what they were right after it (J8). Returns the
    /// operations undone; those that were undos bring back what they undid.
    ///
    /// # Errors
    ///
    /// [`WorkError::NoSuchOperation`] if `seq` is not in the log or lies before
    /// an expired horizon.
    pub fn undo_to(&mut self, seq: u64) -> Result<Vec<u64>, WorkError> {
        let next = self.next_seq();
        if seq >= next || seq.saturating_add(1) < self.first_seq() {
            return Err(WorkError::NoSuchOperation(seq));
        }
        let targets: Vec<u64> = (seq + 1..next).rev().collect();
        for target_seq in &targets {
            let target_seq = *target_seq;
            self.append(OpKind::Undo { target_seq }, None);
        }
        Ok(targets)
    }

    /// Record that the operations from `first` on were one step, so that
    /// [`undo_step`](Self::undo_step) takes them back together.
    pub fn close_step(&mut self, first: u64) {
        for op in &mut self.ops {
            if op.seq > first && op.step.is_none() {
                op.step = Some(first);
            }
        }
    }

    /// For each kept operation, whether it is in effect considering only
    /// operations with `seq <= limit`; one after `limit` never is.
    ///
    /// An operation is in effect unless an **odd** number of undos that are in
    /// effect target it. Undos only name older operations, so walking from the
    /// newest down has settled every undo of an operation before reaching it.
    #[must_use]
    pub fn active(&self, limit: u64) -> Vec<bool> {
        let first = self.first_seq();
        let mut undone = vec![false; self.ops.len()];
        let mut active = vec![false; self.ops.len()];
        for (i, op) in self.ops.iter().enumerate().rev() {
            if op.seq > limit || undone[i] {
                continue;
            }
            active[i] = true;
            if let OpKind::Undo { target_seq } = op.kind {
                let target = target_seq
                    .checked_sub(first)
                    .and_then(|t| usize::try_from(t).ok());
                if let Some(undone) = target.and_then(|t| undone.get_mut(t)) {
                    *undone = !*undone;
                }
            }
        }
        active
    }

    /// The operations in effect considering only those with `seq <= limit`.
    fn in_effect(&self, limit: u64) -> impl Iterator<Item = &Operation> {
        self.ops
            .iter()
            .zip(self.active(limit))
            .filter_map(|(op, active)| active.then_some(op))
    }

    /// Fold the active [`OpKind::SetRef`] operations with `seq <= limit` into a
    /// ref map. Ties are resolved by transaction order (a later active operation
    /// overrides an earlier one).
    fn fold_refs(&self, limit: u64) -> BTreeMap<String, CommitId> {
        // H1 (`verus/omoplata_gc_model.rs`): starting from the checkpoint and
        // folding only the kept operations gives what the whole log gave.
        let mut refs = self
            .checkpoint
            .as_ref()
            .map(|c| c.refs.clone())
            .unwrap_or_default();
        for op in self.in_effect(limit) {
            match &op.kind {
                OpKind::SetRef { name, new, .. } => match new {
                    Some(commit) => {
                        refs.insert(name.clone(), commit.clone());
                    }
                    None => {
                        refs.remove(name);
                    }
                },
                // A `Rebase` advances the change's ref (keyed by [`ChangeId`]) to
                // the rebased tip. Deactivating it (undo) drops this insert, so the
                // prior active operation restores `old_tip` — invertibility (I7).
                OpKind::Rebase {
                    change, new_tip, ..
                } => {
                    refs.insert(change.to_string(), new_tip.clone());
                }
                // A `Commit` advances the change's ref (keyed by [`ChangeId`]) to
                // the snapshot tree. Deactivating it (undo) drops this insert, so
                // the prior active operation restores `parent` — invertibility
                // (I7).
                OpKind::Commit { change, tree, .. } => {
                    refs.insert(change.to_string(), tree.clone());
                }
                // A `Switch` repoints the change's ref at the checkout target.
                // Deactivating it restores `from` via the prior active op (I7).
                OpKind::Switch { change, to, .. } => {
                    refs.insert(change.to_string(), to.clone());
                }
                // A `Resolve` points the resolution change's ref at the
                // resolved tree; undoing it drops the insert (I7).
                OpKind::Resolve { change, tree, .. } => {
                    refs.insert(change.to_string(), tree.clone());
                }
                // A `Restack` moves every change of the stack at once.
                // Deactivating it restores `before` via the prior ops (I7).
                OpKind::Restack { before, after, .. } => {
                    for entry in before {
                        refs.remove(entry.change.as_str());
                    }
                    for entry in after {
                        refs.insert(entry.change.to_string(), entry.tip.clone());
                    }
                }
                OpKind::SetPhase { .. } | OpKind::Undo { .. } => {}
            }
        }
        refs
    }

    fn fold_graph(&self, limit: u64) -> SavedGraph {
        let mut graph = self
            .checkpoint
            .as_ref()
            .map(|c| c.graph.clone())
            .unwrap_or_default();
        for op in self.in_effect(limit) {
            graph.apply(op);
        }
        graph
    }

    /// The change graph: every change's parent and revisions (§5.3, ADR-0035),
    /// respecting undos.
    #[must_use]
    pub fn graph(&self) -> SavedGraph {
        self.fold_graph(u64::MAX)
    }

    /// The change graph as believed at transaction time `seq`, or `None` when
    /// `seq` lies before an expired horizon, as for [`refs_at`](Self::refs_at).
    #[must_use]
    pub fn graph_at(&self, seq: u64) -> Option<SavedGraph> {
        (seq.saturating_add(1) >= self.first_seq()).then(|| self.fold_graph(seq))
    }

    /// The current ref state: all operations folded, respecting undos.
    #[must_use]
    pub fn refs_now(&self) -> BTreeMap<String, CommitId> {
        self.fold_refs(u64::MAX)
    }

    /// The ref state **as believed at transaction time `seq`** — the
    /// transaction-time query that makes the log bi-temporal (§5.6, Thesis
    /// claim 3).
    ///
    /// Only operations with transaction time `<= seq` are considered, and the
    /// active/undone status of each is recomputed as of that point, so the
    /// result reflects what the repository believed *then*, not now.
    ///
    /// `None` when `seq` lies before an expired horizon (ADR-0029): the log
    /// says it no longer knows rather than answering with a later state.
    #[must_use]
    pub fn refs_at(&self, seq: u64) -> Option<BTreeMap<String, CommitId>> {
        match &self.checkpoint {
            Some(c) if seq.saturating_add(1) < c.next => None,
            _ => Some(self.fold_refs(seq)),
        }
    }

    /// The landed state a change was authored against: the `public/…` and
    /// `reconciled/…` refs as of its start, which is its first snapshot
    /// (`Commit` or `Resolve`) or the last time a workspace checked it out
    /// anew (`Switch`). Landing uses it as the change's three-way base
    /// (ADR-0010, ADR-0023). A checkpoint keeps this for every change that
    /// still had a ref at its horizon.
    #[must_use]
    pub fn authored_refs(&self, change: &str) -> AuthoredBase {
        let Some((seq, _)) = self.start_of(change) else {
            return AuthoredBase::Unrecorded;
        };
        if let Some(c) = self.checkpoint.as_ref().filter(|c| seq < c.next) {
            return c
                .views
                .get(&seq)
                .map_or(AuthoredBase::Expired, |v| AuthoredBase::At(v.clone()));
        }
        self.refs_at(seq).map_or(AuthoredBase::Expired, |refs| {
            AuthoredBase::At(landed_view(refs))
        })
    }

    /// When `change` started and from what, or `None` if it was only ever set
    /// directly by a ref.
    ///
    /// Undone operations count: undoing one moves refs, not the working copy.
    /// But a change's name can be used again once `omo new` or `omo split` is
    /// undone, and then the start is that of the change in effect (J10).
    #[must_use]
    pub fn start_of(&self, change: &str) -> Option<(u64, ChangeStart)> {
        let mut starts = self.checkpointed_starts();
        for (op, active) in self.ops.iter().zip(self.active(u64::MAX)) {
            record_start(&mut starts, op, active);
        }
        starts.remove(change)
    }

    /// When the ref `name` got its current value: the transaction time of the
    /// operation in effect that set it directly. `None` if it has no value, or if
    /// that operation was folded away and is not one a checkpoint notes, which it
    /// does for refs under [`PUBLISHED_PREFIX`].
    #[must_use]
    pub fn set_at(&self, name: &str) -> Option<u64> {
        self.set_at_by(name, u64::MAX)
    }

    fn set_at_by(&self, name: &str, limit: u64) -> Option<u64> {
        let ops = self.ops.iter().zip(self.active(limit)).rev();
        let last = ops
            .filter(|(op, active)| *active && op.seq <= limit)
            .find_map(|(op, _)| match &op.kind {
                OpKind::SetRef { name: n, new, .. } if n == name => Some((op.seq, new.is_some())),
                _ => None,
            });
        match last {
            Some((seq, has_value)) => has_value.then_some(seq),
            None => self.checkpoint.as_ref()?.set_at.get(name).copied(),
        }
    }

    /// The starts of the changes whose first snapshot was folded away.
    fn checkpointed_starts(&self) -> BTreeMap<String, (u64, ChangeStart)> {
        let Some(c) = &self.checkpoint else {
            return BTreeMap::new();
        };
        c.authored
            .iter()
            .map(|(change, seq)| {
                let start = ChangeStart {
                    held: c.first.get(change).cloned(),
                    ..c.starts.get(change).cloned().unwrap_or_default()
                };
                (change.clone(), (*seq, start))
            })
            .collect()
    }

    /// Fold every operation below transaction time `before` into the log's
    /// [`Checkpoint`], keeping the rest (ADR-0029, `omo op expire`).
    ///
    /// The horizon actually used is the highest one at or below `before` that
    /// no kept `Undo` reaches across ([`safe_horizon`], H3), and never above
    /// `floor`, which callers use for readers that still need older
    /// operations (a git bridge, say). Afterwards [`refs_now`](Self::refs_now)
    /// and every [`refs_at`](Self::refs_at) from the horizon on are unchanged
    /// (H1), each change still named by a ref keeps its authoring base, and
    /// [`undo`](Self::undo) stops at the horizon.
    ///
    /// A request at or below the current horizon changes nothing.
    pub fn expire(&mut self, before: u64, floor: u64) -> ExpireStats {
        let from = self.first_seq();
        let requested = before.min(floor).min(self.next_seq());
        let to = safe_horizon(&self.ops, requested.max(from)).max(from);
        if to <= from {
            return ExpireStats {
                from,
                to: from,
                ..ExpireStats::default()
            };
        }
        // `to - 1` is at or after the old horizon's `next - 1`, so it folds.
        let refs = self.fold_refs(to - 1);
        let graph = self.fold_graph(to - 1).trimmed(&refs);
        // Every change whose first snapshot is folded keeps that snapshot's
        // seq, so a later snapshot is never mistaken for its first. Only
        // changes with a ref at the horizon keep the view itself; any other
        // reads as `Expired` if a kept operation brings it back.
        let mut starts = self.checkpointed_starts();
        // No kept undo crosses the horizon, so what is in effect now stays so.
        for (op, active) in self.ops.iter().zip(self.active(to - 1)) {
            if op.seq < to {
                record_start(&mut starts, op, active);
            }
        }
        let authored: BTreeMap<String, u64> = starts
            .iter()
            .map(|(change, (seq, _))| (change.clone(), *seq))
            .collect();
        // Only a change that can still land needs its starting tree, which the
        // checkpoint would otherwise keep alive for nothing.
        let mut first = BTreeMap::new();
        let mut kept_starts = BTreeMap::new();
        let full_graph = self.graph();
        for (change, (seq, mut start)) in starts {
            if !refs.contains_key(&change) {
                continue;
            }
            start.copied = start.is_copy(&change, seq, &full_graph);
            if let Some(held) = start.held.take() {
                first.insert(change.clone(), held);
            }
            for landings in [&mut start.landings, &mut start.earlier] {
                landings.retain(|name, tips| {
                    tips.retain(|tip| refs.get(name) == Some(tip));
                    !tips.is_empty()
                });
            }
            if start != ChangeStart::default() {
                kept_starts.insert(change, start);
            }
        }
        let set_at = refs
            .keys()
            .filter(|name| name.starts_with(PUBLISHED_PREFIX))
            .filter_map(|name| Some((name.clone(), self.set_at_by(name, to - 1)?)))
            .collect();
        let mut views = BTreeMap::new();
        for (change, seq) in &authored {
            if !refs.contains_key(change) || views.contains_key(seq) {
                continue;
            }
            let kept = self.checkpoint.as_ref().and_then(|c| c.views.get(seq));
            if let Some(view) = kept
                .cloned()
                .or_else(|| self.refs_at(*seq).map(landed_view))
            {
                views.insert(*seq, view);
            }
        }
        let folded = self.ops.iter().take_while(|op| op.seq < to).count();
        self.ops.drain(..folded);
        let kept_authored = authored
            .iter()
            .filter(|(_, seq)| views.contains_key(*seq))
            .count();
        self.checkpoint = Some(Checkpoint {
            next: to,
            refs,
            authored,
            views,
            first,
            starts: kept_starts,
            graph,
            set_at,
        });
        ExpireStats {
            from,
            to,
            folded,
            authored: kept_authored,
        }
    }

    /// The canonical op-log path within a repository: `.omoplata/oplog.jsonl`.
    #[must_use]
    pub fn path_in(repo: &Repository) -> PathBuf {
        repo.control_dir().join("oplog.jsonl")
    }

    /// Perform a **locked, crash-atomic read-modify-append** on the repository's
    /// op log (ADR-0008).
    ///
    /// Acquires the repository's exclusive advisory lock ([`Repository::lock`]),
    /// loads the op log from its canonical path, runs `f` to mutate it, saves it
    /// atomically, and releases the lock — all as one critical section. This is
    /// the safe way for a writer to append: because the lock is held across the
    /// whole `load -> mutate -> save`, two concurrent `omo` processes serialize,
    /// so neither loses the other's update (closing the read-modify-write race)
    /// and the mutation always folds its `old` state against the other writer's
    /// committed result. The lock releases even if the process dies mid-section,
    /// so there is no stale lock to clean up.
    ///
    /// What `f` appends is one step: `omo op undo` takes it back together.
    ///
    /// `f` receives the freshly-loaded log and returns whatever value the caller
    /// needs (e.g. the appended operation's `seq`); that value is returned once
    /// the log has been persisted.
    ///
    /// # Errors
    ///
    /// [`WorkError::Store`] if the lock cannot be acquired, and any error `f`
    /// returns, or [`WorkError::Io`] / [`WorkError::Decode`] from the load/save.
    pub fn mutate_locked<F, T>(repo: &Repository, f: F) -> Result<T, WorkError>
    where
        F: FnOnce(&mut OpLog) -> Result<T, WorkError>,
    {
        // Held for the whole load -> mutate -> save critical section; released on
        // drop at the end of this function (and, inherently, on process death).
        let _guard = repo.lock()?;
        let path = Self::path_in(repo);
        let mut log = OpLog::load(&path)?;
        let first = log.next_seq();
        let out = f(&mut log)?;
        log.close_step(first);
        log.save(&path)?;
        Ok(out)
    }

    /// Persist the log to `path` as JSON-lines (one [`Operation`] per line).
    ///
    /// The write is **crash-atomic** (ADR-0008): the serialized log is staged to
    /// a temp file, `fsync`ed, `rename`d over `path`, and the parent directory
    /// `fsync`ed, via [`omoplata_store::atomic_write`]. A reader therefore always
    /// observes either the complete previous log or the complete new log — never
    /// a torn or truncated file — and a crash mid-write cannot corrupt the log.
    /// This does **not** by itself provide mutual exclusion: a writer must hold
    /// [`Repository::lock`] across `load -> mutate -> save` (see
    /// [`mutate_locked`](Self::mutate_locked)) so a concurrent writer's update is
    /// not lost.
    ///
    /// # Errors
    ///
    /// [`WorkError::Store`] on any filesystem failure, or [`WorkError::Decode`]
    /// if an operation cannot be serialized (never expected for the closed set of
    /// [`OpKind`] variants).
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), WorkError> {
        let path = path.as_ref();
        let mut buf = String::new();
        if let Some(checkpoint) = &self.checkpoint {
            let line = serde_json::to_string(&CheckpointLine {
                checkpoint: checkpoint.clone(),
            })
            .map_err(|e| WorkError::Decode(e.to_string()))?;
            buf.push_str(&line);
            buf.push('\n');
        }
        for op in &self.ops {
            let line = serde_json::to_string(op).map_err(|e| WorkError::Decode(e.to_string()))?;
            buf.push_str(&line);
            buf.push('\n');
        }
        omoplata_store::atomic_write(path, buf.as_bytes())?;
        Ok(())
    }

    /// Load a log from `path` (JSON-lines). A missing file yields an empty log,
    /// so callers can create the file lazily.
    ///
    /// Because [`save`](Self::save) publishes the file via an atomic `rename`,
    /// `load` never observes a partially-written log even if a writer is saving
    /// concurrently: it sees either the complete old file or the complete new
    /// one.
    ///
    /// # Errors
    ///
    /// [`WorkError::Io`] on a filesystem failure other than "not found", or
    /// [`WorkError::Decode`] if any line is not a valid [`Operation`].
    pub fn load(path: impl AsRef<Path>) -> Result<Self, WorkError> {
        let path = path.as_ref();
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::new()),
            Err(source) => {
                return Err(WorkError::Io {
                    path: path.to_path_buf(),
                    source,
                })
            }
        };
        let mut ops = Vec::new();
        let mut checkpoint = None;
        for (n, line) in text.lines().filter(|l| !l.trim().is_empty()).enumerate() {
            if n == 0 && line.trim_start().starts_with("{\"checkpoint\"") {
                let head: CheckpointLine =
                    serde_json::from_str(line).map_err(|e| WorkError::Decode(e.to_string()))?;
                let mut head = head.checkpoint;
                if head.graph.is_empty() {
                    let seq = head.next.saturating_sub(1);
                    head.graph = SavedGraph::from_refs(&head.refs, seq);
                }
                checkpoint = Some(head);
                continue;
            }
            let op: Operation =
                serde_json::from_str(line).map_err(|e| WorkError::Decode(e.to_string()))?;
            ops.push(op);
        }
        let log = Self { checkpoint, ops };
        log.check_seqs()?;
        Ok(log)
    }

    /// Kept operations must number consecutively from the horizon, and every
    /// kept `Undo` must name a kept operation below it (H3).
    fn check_seqs(&self) -> Result<(), WorkError> {
        if let Some(checkpoint) = &self.checkpoint {
            checkpoint
                .graph
                .check()
                .map_err(|e| WorkError::Decode(format!("op log checkpoint: {e}")))?;
        }
        let first = self.first_seq();
        for (i, op) in self.ops.iter().enumerate() {
            let want = first.saturating_add(i as u64);
            if op.seq != want {
                return Err(WorkError::Decode(format!(
                    "op log: expected operation #{want}, found #{}",
                    op.seq
                )));
            }
            if let OpKind::Undo { target_seq } = op.kind {
                if target_seq < first || target_seq >= op.seq {
                    return Err(WorkError::Decode(format!(
                        "op log: undo #{} names #{target_seq}, outside the kept log",
                        op.seq
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Update `starts` with what `op` says about the change whose ref it moves.
/// `active` says whether `op` is in effect.
fn record_start(starts: &mut BTreeMap<String, (u64, ChangeStart)>, op: &Operation, active: bool) {
    match &op.kind {
        OpKind::Switch {
            change,
            to,
            resumed: true,
            ..
        } => {
            let (_, start) = starts
                .entry(change.to_string())
                .or_insert_with(|| (op.seq, ChangeStart::default()));
            start.leave_working_copy(Some(to.clone()));
        }
        OpKind::Switch { change, to, .. } => {
            let start = ChangeStart {
                restarted: true,
                held: Some(to.clone()),
                ..ChangeStart::default()
            };
            starts.insert(change.to_string(), (op.seq, start));
        }
        OpKind::Commit { change, tree, .. } | OpKind::Resolve { change, tree, .. } => {
            let (_, start) = starts
                .entry(change.to_string())
                .or_insert_with(|| (op.seq, ChangeStart::default()));
            start.held.get_or_insert_with(|| tree.clone());
        }
        OpKind::SetRef { name, new, .. } => match name.strip_prefix(PUBLIC_PREFIX) {
            Some(landed) => {
                // `<queue>/<change>`, or the old `<change>`.
                let of_queue = landed.split_once('/').map(|(_, change)| change);
                for change in of_queue.into_iter().chain([landed]) {
                    if let (Some((_, start)), Some(tip)) = (starts.get_mut(change), new) {
                        let landings = if start.held.is_some() {
                            &mut start.landings
                        } else {
                            &mut start.earlier
                        };
                        landings
                            .entry(name.clone())
                            .or_default()
                            .insert(tip.clone());
                    }
                }
            }
            None => forget_held(starts, name),
        },
        OpKind::Rebase { change, .. } => forget_held(starts, change.as_str()),
        // Every change of a stack started where the stack did. That is what the
        // bottom one is merged from, whichever change that is by now.
        OpKind::Restack {
            verb,
            before,
            after,
            ..
        } => {
            let origin = before.iter().find_map(|e| starts.get(e.change.as_str()));
            let (seq, start) = origin.map_or_else(
                || (op.seq, ChangeStart::default()),
                |(seq, start)| {
                    let start = ChangeStart {
                        restarted: start.restarted,
                        held: start.held.clone(),
                        copied: start.copied,
                        ..ChangeStart::default()
                    };
                    (*seq, start)
                },
            );
            // A new change may have the name of one whose making was undone.
            if let (true, StackVerb::New { change } | StackVerb::Split { rest: change, .. }) =
                (active, verb)
            {
                starts.remove(change.as_str());
            }
            for entry in after {
                starts
                    .entry(entry.change.to_string())
                    .or_insert_with(|| (seq, start.clone()));
            }
        }
        OpKind::SetPhase { .. } | OpKind::Undo { .. } => {}
    }
}

/// `change` got content that did not come from its working copy.
fn forget_held(starts: &mut BTreeMap<String, (u64, ChangeStart)>, change: &str) {
    if let Some((_, start)) = starts.get_mut(change) {
        start.leave_working_copy(None);
    }
}

/// The part of a ref map an authoring base needs: the landed (`public/…`)
/// and merged-trunk (`reconciled/…`) refs.
fn landed_view(mut refs: BTreeMap<String, CommitId>) -> BTreeMap<String, CommitId> {
    refs.retain(|name, _| name.starts_with(PUBLIC_PREFIX) || name.starts_with("reconciled/"));
    refs
}

/// The highest horizon at or below `requested` that no kept `Undo` crosses:
/// no operation at or after it undoes one before it (H3,
/// `verus/omoplata_gc_model.rs::safe_horizon`). It does not cut a step in two
/// either, or undoing the step would take back only half of it (ADR-0035).
///
/// One pass from the newest operation down: an undo or a step that names an
/// operation below the current horizon lowers the horizon to that operation. Both
/// only name older operations, so every operation at or above the final horizon has
/// been checked against a horizon at least as high.
#[must_use]
pub fn safe_horizon(ops: &[Operation], requested: u64) -> u64 {
    let mut h = requested;
    for op in ops.iter().rev() {
        if op.seq < h {
            break;
        }
        let named = match op.kind {
            OpKind::Undo { target_seq } => target_seq,
            _ => op.seq,
        };
        h = h.min(named).min(op.step.unwrap_or(op.seq));
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(s: &str) -> CommitId {
        CommitId::new(s)
    }

    #[test]
    fn append_assigns_increasing_seqs() {
        let mut log = OpLog::new();
        let a = log
            .append(
                OpKind::SetRef {
                    name: "main".into(),
                    old: None,
                    new: Some(commit("a")),
                },
                None,
            )
            .seq;
        let b = log
            .append(
                OpKind::SetRef {
                    name: "main".into(),
                    old: Some(commit("a")),
                    new: Some(commit("b")),
                },
                None,
            )
            .seq;
        assert_eq!(a, 0);
        assert_eq!(b, 1);
        assert_eq!(log.next_seq(), 2);
    }

    #[test]
    fn setref_then_undo_restores_prior_ref_state_but_log_grows() {
        let mut log = OpLog::new();
        log.set_ref("main", Some(commit("a")), None);
        log.set_ref("main", Some(commit("b")), None);
        assert_eq!(log.refs_now().get("main"), Some(&commit("b")));

        let len_before = log.operations().len();
        log.undo().unwrap();
        // PROOF OBLIGATION (I7): undo restores the prior ref state.
        assert_eq!(log.refs_now().get("main"), Some(&commit("a")));
        // The log never shrinks; it grows by the Undo entry (§5.6).
        assert_eq!(log.operations().len(), len_before + 1);
    }

    #[test]
    fn undo_of_setref_to_new_ref_deletes_it() {
        let mut log = OpLog::new();
        log.set_ref("feature", Some(commit("f")), None);
        assert!(log.refs_now().contains_key("feature"));
        log.undo().unwrap();
        assert!(!log.refs_now().contains_key("feature"));
    }

    #[test]
    fn redo_reapplies() {
        let mut log = OpLog::new();
        log.set_ref("main", Some(commit("a")), None);
        log.undo().unwrap(); // main deleted
        assert!(!log.refs_now().contains_key("main"));
        // Undo the undo == redo.
        log.undo().unwrap();
        assert_eq!(log.refs_now().get("main"), Some(&commit("a")));
    }

    #[test]
    fn undo_redo_undo_toggles() {
        let mut log = OpLog::new();
        log.set_ref("main", Some(commit("a")), None);
        log.undo().unwrap(); // gone
        log.undo().unwrap(); // redo -> back
        log.undo().unwrap(); // undo the redo -> gone again
        assert!(!log.refs_now().contains_key("main"));
    }

    #[test]
    fn refs_at_gives_historical_state_distinct_from_now() {
        let mut log = OpLog::new();
        log.set_ref("main", Some(commit("a")), None); // seq 0
        log.set_ref("main", Some(commit("b")), None); // seq 1
        log.undo().unwrap(); // seq 2: back to a

        // As believed now: a.
        assert_eq!(log.refs_now().get("main"), Some(&commit("a")));
        // As believed at seq 1 (before the undo): b.
        assert_eq!(log.refs_at(1).unwrap().get("main"), Some(&commit("b")));
        // As believed at seq 0: a.
        assert_eq!(log.refs_at(0).unwrap().get("main"), Some(&commit("a")));
        // The two axes genuinely disagree.
        assert_ne!(log.refs_at(1).unwrap(), log.refs_now());
    }

    #[test]
    fn undo_on_empty_log_errors() {
        let mut log = OpLog::new();
        assert!(matches!(log.undo(), Err(WorkError::NothingToUndo)));
    }

    #[test]
    fn undo_all_then_nothing_to_undo() {
        let mut log = OpLog::new();
        log.set_ref("main", Some(commit("a")), None);
        log.undo().unwrap(); // undo the setref
                             // Now active ops: only the Undo (seq 1). Undo it -> redo.
        log.undo().unwrap();
        // Active ops: setref (seq 0). Undo it.
        log.undo().unwrap();
        // Active ops: the last undo. Undo it (redo again).
        log.undo().unwrap();
        // This is fine to keep toggling; there is always the newest undo active.
        assert!(log.undo().is_ok());
    }

    #[test]
    fn save_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oplog.jsonl");
        let mut log = OpLog::new();
        log.append_at(
            OpKind::SetRef {
                name: "main".into(),
                old: None,
                new: Some(commit("a")),
            },
            Some("first".into()),
            Some("2026-07-22T00:00:00Z".into()),
        );
        log.set_ref("feature", Some(commit("f")), None);
        log.append(
            OpKind::SetPhase {
                change: ChangeId::new("c1"),
                from: Phase::Draft,
                to: Phase::Public,
            },
            None,
        );
        log.undo().unwrap();
        log.save(&path).unwrap();

        let loaded = OpLog::load(&path).unwrap();
        assert_eq!(loaded.operations(), log.operations());
        assert_eq!(loaded.refs_now(), log.refs_now());
    }

    #[test]
    fn rebase_op_folds_and_undo_restores_prior_tip() {
        let mut log = OpLog::new();
        // The change's ref starts at the pre-rebase tip (seq 0).
        log.set_ref("c1", Some(commit("t0")), None);
        // Auto-rebase advances it to t1 (seq 1).
        log.append(
            OpKind::Rebase {
                change: ChangeId::new("c1"),
                old_tip: commit("t0"),
                new_tip: commit("t1"),
                onto: commit("onto"),
                conflicts: 2,
            },
            None,
        );
        // Valid "now": the folded ref is the rebased tip.
        assert_eq!(log.refs_now().get("c1"), Some(&commit("t1")));
        // Bi-temporal: as believed at transaction time 0 (before the rebase), the
        // tip was still t0.
        assert_eq!(log.refs_at(0).unwrap().get("c1"), Some(&commit("t0")));
        assert_ne!(log.refs_at(0).unwrap(), log.refs_now());

        // PROOF OBLIGATION (I7): undoing the rebase restores old_tip.
        log.undo().unwrap();
        assert_eq!(log.refs_now().get("c1"), Some(&commit("t0")));
        // The log grew (it never erases): setref, rebase, undo.
        assert_eq!(log.operations().len(), 3);
    }

    #[test]
    fn rebase_op_serde_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oplog.jsonl");
        let mut log = OpLog::new();
        log.set_ref("c1", Some(commit("t0")), None);
        log.append(
            OpKind::Rebase {
                change: ChangeId::new("c1"),
                old_tip: commit("t0"),
                new_tip: commit("t1"),
                onto: commit("onto"),
                conflicts: 1,
            },
            Some("auto-rebase".into()),
        );
        log.save(&path).unwrap();

        let loaded = OpLog::load(&path).unwrap();
        assert_eq!(loaded.operations(), log.operations());
        assert_eq!(loaded.refs_now(), log.refs_now());
        // The persisted variant survives the round trip with all fields intact.
        assert!(matches!(
            loaded.operations()[1].kind,
            OpKind::Rebase { conflicts: 1, .. }
        ));
    }

    #[test]
    fn resolve_op_folds_round_trips_and_undo_drops_the_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oplog.jsonl");
        let mut log = OpLog::new();
        log.set_ref("reconciled/trunk", Some(commit("carrying")), None);
        log.append(
            OpKind::Resolve {
                queue: "trunk".into(),
                path: "lib.rs".into(),
                definition: Some("greeting".into()),
                choice: "take onto".into(),
                change: ChangeId::new("resolve/trunk/1"),
                parent: None,
                tree: commit("resolved"),
            },
            None,
        );
        assert_eq!(
            log.refs_now().get("resolve/trunk/1"),
            Some(&commit("resolved"))
        );
        let summary = log.operations()[1].kind.summary();
        assert!(
            summary.contains("resolve [trunk] lib.rs greeting (take onto)"),
            "{summary}"
        );

        log.save(&path).unwrap();
        let mut loaded = OpLog::load(&path).unwrap();
        assert_eq!(loaded.operations(), log.operations());

        // PROOF OBLIGATION (I7): undoing the resolve removes the change's tip
        // and leaves the carrying reconciled head untouched.
        loaded.undo().unwrap();
        assert_eq!(loaded.refs_now().get("resolve/trunk/1"), None);
        assert_eq!(
            loaded.refs_now().get("reconciled/trunk"),
            Some(&commit("carrying"))
        );
    }

    #[test]
    fn load_missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let log = OpLog::load(dir.path().join("nope.jsonl")).unwrap();
        assert!(log.operations().is_empty());
    }

    #[test]
    fn mutate_locked_appends_and_persists_under_lock() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();

        // Two sequential locked mutations both land and are folded correctly.
        let seq0 = OpLog::mutate_locked(&repo, |log| {
            Ok(log.set_ref("main", Some(commit("a")), None).seq)
        })
        .unwrap();
        let seq1 = OpLog::mutate_locked(&repo, |log| {
            Ok(log.set_ref("main", Some(commit("b")), None).seq)
        })
        .unwrap();
        assert_eq!(seq0, 0);
        assert_eq!(seq1, 1);

        let log = OpLog::load(OpLog::path_in(&repo)).unwrap();
        assert_eq!(log.operations().len(), 2);
        assert_eq!(log.refs_now().get("main"), Some(&commit("b")));
        // The second mutation captured the first's target as its `old` (I7): the
        // lock made the read-modify-write see the committed state.
        assert!(matches!(
            log.operations()[1].kind,
            OpKind::SetRef { old: Some(_), .. }
        ));
    }

    #[test]
    fn mutate_locked_propagates_closure_error() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let err = OpLog::mutate_locked(&repo, |_log| -> Result<(), WorkError> {
            Err(WorkError::NothingToUndo)
        });
        assert!(matches!(err, Err(WorkError::NothingToUndo)));
        // A failed closure must not leave a partial op log; load stays empty.
        let log = OpLog::load(OpLog::path_in(&repo)).unwrap();
        assert!(log.operations().is_empty());
    }

    // ----- ADR-0029: expiry -------------------------------------------------

    fn snapshot(log: &mut OpLog, change: &str, tree: &str) {
        let parent = log.refs_now().get(change).cloned();
        log.append(
            OpKind::Commit {
                workspace: "w".into(),
                change: ChangeId::new(change),
                tree: commit(tree),
                parent,
                message: None,
            },
            None,
        );
    }

    #[test]
    fn expire_keeps_refs_now_and_every_later_view() {
        let mut log = OpLog::new();
        log.set_ref("main", Some(commit("a")), None);
        log.set_ref("main", Some(commit("b")), None);
        log.set_ref("dev", Some(commit("x")), None);
        log.set_ref("main", Some(commit("c")), None);
        let before = log.clone();

        let stats = log.expire(2, u64::MAX);
        assert_eq!((stats.from, stats.to, stats.folded), (0, 2, 2));
        assert_eq!(log.first_seq(), 2);
        assert_eq!(log.operations().len(), 2);
        assert_eq!(log.refs_now(), before.refs_now());
        for seq in 1..4 {
            assert_eq!(log.refs_at(seq), before.refs_at(seq), "as of #{seq}");
        }
        // Before the horizon the log says it no longer knows.
        assert_eq!(log.refs_at(0), None);
        // New operations continue the numbering.
        assert_eq!(log.next_seq(), 4);
        assert_eq!(log.set_ref("dev", None, None).seq, 4);
    }

    #[test]
    fn expire_never_folds_an_operation_a_kept_undo_names() {
        let mut log = OpLog::new();
        log.set_ref("main", Some(commit("a")), None); // #0
        log.set_ref("main", Some(commit("b")), None); // #1
        log.set_ref("dev", Some(commit("x")), None); // #2
        log.append(OpKind::Undo { target_seq: 1 }, None); // #3 undoes #1
        log.set_ref("dev", Some(commit("y")), None); // #4
        let before = log.clone();
        // Asking for #3 would fold #1 away from under the undo at #3.
        let stats = log.expire(3, u64::MAX);
        assert_eq!(stats.to, 1);
        assert_eq!(log.refs_now(), before.refs_now());
        assert_eq!(log.refs_now().get("main"), Some(&commit("a")));
        // The undo is still a redo-able operation.
        log.append(OpKind::Undo { target_seq: 3 }, None);
        assert_eq!(log.refs_now().get("main"), Some(&commit("b")));
    }

    #[test]
    fn expire_respects_the_floor_and_is_idempotent() {
        let mut log = OpLog::new();
        for c in ["a", "b", "c", "d"] {
            log.set_ref("main", Some(commit(c)), None);
        }
        assert_eq!(log.expire(3, 1).to, 1);
        let again = log.expire(1, u64::MAX);
        assert_eq!((again.from, again.to, again.folded), (1, 1, 0));
        // Asking past the end folds everything; the refs survive.
        let all = log.expire(u64::MAX, u64::MAX);
        assert_eq!(all.to, 4);
        assert!(log.operations().is_empty());
        assert_eq!(log.refs_now().get("main"), Some(&commit("d")));
        assert_eq!(log.next_seq(), 4);
    }

    #[test]
    fn when_a_published_ref_was_set_survives_expiry() {
        let name = "git/published/pr";
        let mut log = OpLog::new();
        log.set_ref("main", Some(commit("a")), None);
        log.set_ref(name, Some(commit("a")), None);
        log.set_ref(name, Some(commit("b")), None);
        assert_eq!(log.set_at(name), Some(2));
        log.undo().unwrap();
        assert_eq!(log.set_at(name), Some(1), "an undone set does not count");
        log.expire(u64::MAX, u64::MAX);
        assert_eq!(log.set_at(name), Some(1));
        assert_eq!(log.set_at("main"), None, "only published refs are noted");
        // A second expiry carries it on, and clearing the ref ends it.
        let seq = log.set_ref("main", Some(commit("c")), None).seq;
        log.expire(u64::MAX, u64::MAX);
        assert_eq!((log.set_at(name), log.first_seq()), (Some(1), seq + 1));
        log.set_ref(name, None, None);
        assert_eq!(log.set_at(name), None);
    }

    #[test]
    fn undo_stops_at_the_horizon() {
        let mut log = OpLog::new();
        log.set_ref("main", Some(commit("a")), None);
        log.set_ref("main", Some(commit("b")), None);
        log.expire(1, u64::MAX);
        log.undo().unwrap();
        assert_eq!(log.refs_now().get("main"), Some(&commit("a")));
        // Undoing the undo is a redo; the folded #0 is out of reach.
        log.undo().unwrap();
        assert_eq!(log.refs_now().get("main"), Some(&commit("b")));
        log.undo().unwrap();
        log.undo().unwrap();
        assert_eq!(log.refs_now().get("main"), Some(&commit("b")));
        let mut empty = OpLog::new();
        empty.set_ref("main", Some(commit("a")), None);
        empty.expire(u64::MAX, u64::MAX);
        assert!(matches!(empty.undo(), Err(WorkError::NothingToUndo)));
    }

    #[test]
    fn expire_keeps_the_authoring_base_of_live_changes() {
        let mut log = OpLog::new();
        log.set_ref("reconciled/trunk", Some(commit("t0")), None); // #0
        snapshot(&mut log, "ws/a", "a1"); // #1: authored against t0
        log.set_ref("reconciled/trunk", Some(commit("t1")), None); // #2
        snapshot(&mut log, "ws/gone", "g1"); // #3
        log.set_ref("ws/gone", None, None); // #4: no ref any more
        snapshot(&mut log, "ws/a", "a2"); // #5
        let base = match log.authored_refs("ws/a") {
            AuthoredBase::At(refs) => refs,
            other => panic!("{other:?}"),
        };
        log.expire(5, u64::MAX);
        let cp = log.checkpoint().unwrap();
        assert_eq!(cp.authored.get("ws/a"), Some(&1));
        assert_eq!(cp.first.get("ws/a"), Some(&commit("a1")));
        assert_eq!(cp.first.get("ws/gone"), None);
        // A change with no ref at the horizon keeps its first seq but no view:
        // if it came back, its base would read as expired, not as a later
        // snapshot.
        assert_eq!(cp.authored.get("ws/gone"), Some(&3));
        assert_eq!(log.authored_refs("ws/gone"), AuthoredBase::Expired);
        assert_eq!(log.authored_refs("ws/a"), AuthoredBase::At(base.clone()));
        assert_eq!(
            base.get("reconciled/trunk"),
            Some(&commit("t0")),
            "the base is trunk as the change was authored"
        );
        assert_eq!(log.authored_refs("ws/never"), AuthoredBase::Unrecorded);
        // A second expiry keeps the base it already had.
        log.expire(u64::MAX, u64::MAX);
        assert_eq!(log.authored_refs("ws/a"), AuthoredBase::At(base));
    }

    #[test]
    fn an_undone_first_snapshot_is_not_replaced_by_a_later_one() {
        let mut log = OpLog::new();
        log.set_ref("reconciled/trunk", Some(commit("t0")), None); // #0
        snapshot(&mut log, "ws/c", "c1"); // #1
        log.undo().unwrap(); // #2 undoes #1: ws/c has no ref
        log.set_ref("reconciled/trunk", Some(commit("t1")), None); // #3
        snapshot(&mut log, "ws/c", "c2"); // #4
        let t0: BTreeMap<String, CommitId> = [("reconciled/trunk".to_owned(), commit("t0"))]
            .into_iter()
            .collect();
        assert_eq!(log.authored_refs("ws/c"), AuthoredBase::At(t0));
        log.expire(4, u64::MAX);
        // Never the t1 view a "first kept snapshot" would give.
        assert_eq!(log.authored_refs("ws/c"), AuthoredBase::Expired);
    }

    #[test]
    fn a_checkpoint_without_its_view_reports_expired() {
        let mut log = OpLog::new();
        snapshot(&mut log, "ws/a", "a1");
        log.expire(1, u64::MAX);
        let mut cp = log.checkpoint().unwrap().clone();
        cp.views.clear();
        let broken = OpLog {
            checkpoint: Some(cp),
            ops: Vec::new(),
        };
        assert_eq!(broken.authored_refs("ws/a"), AuthoredBase::Expired);
    }

    #[test]
    fn an_expired_log_round_trips_through_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oplog.jsonl");
        let mut log = OpLog::new();
        snapshot(&mut log, "ws/a", "a1");
        log.set_ref("main", Some(commit("m")), None);
        log.set_ref("main", Some(commit("n")), None);
        log.expire(2, u64::MAX);
        log.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("{\"checkpoint\":"));
        let back = OpLog::load(&path).unwrap();
        assert_eq!(back.checkpoint(), log.checkpoint());
        assert_eq!(back.operations(), log.operations());
        assert_eq!(back.refs_now(), log.refs_now());
    }

    #[test]
    fn load_refuses_gaps_and_undos_across_the_horizon() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oplog.jsonl");
        let mut log = OpLog::new();
        log.set_ref("main", Some(commit("a")), None);
        log.set_ref("main", Some(commit("b")), None);
        log.set_ref("main", Some(commit("c")), None);
        log.expire(1, u64::MAX);
        let mut gap = log.clone();
        gap.ops.remove(0);
        gap.save(&path).unwrap();
        assert!(matches!(OpLog::load(&path), Err(WorkError::Decode(_))));
        let mut crossing = log;
        crossing.append(OpKind::Undo { target_seq: 0 }, None);
        crossing.save(&path).unwrap();
        assert!(matches!(OpLog::load(&path), Err(WorkError::Decode(_))));
    }

    #[test]
    fn get_finds_kept_operations_by_seq() {
        let mut log = OpLog::new();
        for c in ["a", "b", "c"] {
            log.set_ref("main", Some(commit(c)), None);
        }
        log.expire(1, u64::MAX);
        assert!(log.get(0).is_none());
        assert_eq!(log.get(2).map(|op| op.seq), Some(2));
        assert!(log.get(3).is_none());
    }

    proptest::proptest! {
        /// H1 against the shipping code: for random logs of ref moves and
        /// undos, expiring at any horizon leaves `refs_now` and every
        /// `refs_at` from the horizon on unchanged, and the kept log behaves
        /// the same under further undos.
        #[test]
        fn expire_changes_no_kept_answer(
            steps in proptest::collection::vec((0u8..4, 0u8..3, 0u8..5), 1..40),
            horizon in 0u64..45,
            more_undos in 0usize..4,
        ) {
            let mut log = OpLog::new();
            for (kind, name, val) in steps {
                let name = format!("r{name}");
                match kind {
                    0 => { log.set_ref(name, None, None); }
                    1 => { let _ = log.undo(); }
                    _ => { log.set_ref(name, Some(commit(&format!("c{val}"))), None); }
                }
            }
            let mut full = log.clone();
            let stats = log.expire(horizon, u64::MAX);
            proptest::prop_assert!(stats.to <= horizon.max(stats.from));
            proptest::prop_assert_eq!(log.refs_now(), full.refs_now());
            for seq in stats.to.saturating_sub(1)..full.next_seq() {
                if stats.to == 0 && seq == 0 && full.next_seq() == 0 { continue; }
                proptest::prop_assert_eq!(log.refs_at(seq), full.refs_at(seq));
            }
            for _ in 0..more_undos {
                let kept = log.undo().map(|op| op.kind.clone());
                if let Ok(OpKind::Undo { target_seq }) = kept {
                    full.append(OpKind::Undo { target_seq }, None);
                    proptest::prop_assert_eq!(log.refs_now(), full.refs_now());
                }
            }
        }
    }

    #[test]
    fn a_step_is_undone_and_redone_whole() {
        let mut log = OpLog::new();
        log.set_ref("a", Some(commit("1")), None);
        let first = log.next_seq();
        log.set_ref("public/trunk/a", Some(commit("1")), None);
        log.set_ref("reconciled/trunk", Some(commit("1")), None);
        log.close_step(first);
        let landed = log.refs_now();

        let undo = log.next_seq();
        assert_eq!(log.undo_step().unwrap(), [2, 1]);
        log.close_step(undo);
        assert_eq!(log.refs_now().into_keys().collect::<Vec<_>>(), ["a"]);
        log.undo_step().unwrap();
        assert_eq!(log.refs_now(), landed);
    }

    #[test]
    fn undo_to_refuses_operations_the_log_does_not_have() {
        let mut log = OpLog::new();
        for tree in ["1", "2", "3"] {
            log.set_ref("a", Some(commit(tree)), None);
        }
        assert!(matches!(log.undo_to(3), Err(WorkError::NoSuchOperation(3))));
        assert_eq!(log.undo_to(2).unwrap(), Vec::<u64>::new());
        log.expire(2, u64::MAX);
        assert!(log.undo_to(0).is_err());
        assert_eq!(log.undo_to(1).unwrap(), [2]);
        assert_eq!(log.refs_now()["a"], commit("2"));
    }

    #[test]
    fn the_horizon_does_not_cut_a_step_in_two() {
        let mut log = OpLog::new();
        log.set_ref("a", Some(commit("1")), None);
        log.set_ref("b", Some(commit("1")), None);
        log.set_ref("c", Some(commit("1")), None);
        log.close_step(1);
        assert_eq!(safe_horizon(log.operations(), 2), 1);
        assert_eq!(safe_horizon(log.operations(), 1), 1);
        assert_eq!(safe_horizon(log.operations(), 3), 3);
    }
}
