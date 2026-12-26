//! omoplata's working-model layer (design doc §7 crate #4, `omoplata-work`).
//!
//! This crate is the "glue around the verified core" (§7): it wires the object
//! store and the identity graphs into a mutable repository state, and records
//! every mutation in a **bi-temporal operation log**. Two design-doc surfaces
//! live here:
//!
//! * The **operation log** ([`oplog`]) — §5.6, principle **P4**, invariant
//!   **I7**. The repository's mutable state is a set of refs
//!   (`name -> `[`CommitId`]); every mutation is an [`Operation`] with a
//!   monotonic **transaction time**. Undo is an *inverse operation, not history
//!   erasure* — the log never shrinks and never lies about what was believed.
//!   [`OpLog::refs_at`] answers the transaction-time query at the heart of
//!   Thesis claim 3 ("what did we think the history was … as of last Tuesday").
//!
//! * The **auto-rebase engine** ([`RebaseEngine`], reduction **R4**) — §5.3 +
//!   §5.4 + §5.6. It ties the object store, the verified rebase algebra, the
//!   change graph, and the op log together so a change auto-rebases onto an
//!   advancing base, recording each rebase as an [`OpKind::Rebase`] op
//!   (transaction time) *and* a supersession edge (valid time). Conflicts are
//!   carried as **values**, never blocking. [`RebaseEngine::history`] exposes the
//!   two axes as one jointly-queryable surface.
//!
//! * **Stacks** ([`stack`]) and the **saved change graph** ([`SavedGraph`]) —
//!   §5.9, ADR-0035. A workspace's chain of changes, the rules of the verbs that
//!   rewrite it, and every change's parent and revisions as a fold of the op log.
//!
//! * The **revset** engine ([`revset`]) — §5.8, the `RV` node of the §4
//!   architecture. A small revision-set query language over commits and refs:
//!   `a & b`, `a | b`, `~a`, parentheses, the functions `all()` / `heads()` /
//!   `draft()` / `public()`, bare ref names, and `id:<hex>` literals.
//!
//! # Bi-temporality (Thesis claim 3)
//!
//! > *"History is bi-temporal and queryable. The repository records both what
//! > was true (valid time: the commit graph, supersession of changes) and what
//! > was believed (transaction time: the operation log)."*
//!
//! Valid time is owned by `omoplata-identity` (the change graph); this crate
//! owns the transaction-time axis. [`OpLog::refs_at`] makes "what was believed
//! as of transaction time *t*" a first-class query.
//!
//! # Verification status
//!
//! As elsewhere in the workspace, Verus is not available in this environment,
//! so invariant **I7** ("every operation has an inverse; `undo ∘ op ≡ identity`
//! on repository state") is encoded as `// PROOF OBLIGATION (I7)` comments plus
//! executable unit tests. No `unwrap`/`expect`/`panic` appears in non-test code.

mod autorebase;
mod change_graph;
mod changes;
mod error;
mod file_kind;
mod gc;
mod ignore_rules;
mod keyring;
mod landed_ref;
mod landing;
mod oplog;
mod prior_conflicts;
mod provenance;
mod push_admission;
mod queue;
mod relanding;
mod remote;
mod revset;
pub mod stack;
pub mod stats;
mod store_check;
mod tree_files;
mod workspace;

pub use autorebase::{ChangeHistory, RebaseEngine, RebaseOutcome, RebaseRecord, StackItem};
pub use change_graph::{ChangeNode, FoldedInto, LandedAs, Revision, RevisionKind, SavedGraph};
pub use changes::{
    diff_trees, tree_paths, workspace_changes, FileChange, FileVersion, WorkspaceChanges,
};
pub use error::WorkError;
pub use gc::{collect_garbage, mark, roots, scan_ids, GcReport};
pub use keyring::{AttestedReviewers, ReviewerKeyring};
pub use landed_ref::{
    find_landing, is_valid_queue_name, landed_on, legacy_refs_captured_by, legacy_trunk_ref,
    migrate_captured_legacy_refs, parse_landed_ref, queue_ref, validate_queue_name, LandedRef,
    Landing, RefLayout, MIGRATION_NOTE, PUBLIC_PREFIX, TRUNK,
};
pub use landing::{
    is_landed_at_tip, queued_tips, EntryOutcome, EntrySeq, LandingQueue, PendingEntry,
    ProcessedEntry, HISTORY_LIMIT,
};
pub use oplog::{
    safe_horizon, AuthoredBase, ChangeStart, Checkpoint, ExpireStats, OpKind, OpLog, Operation,
    PUBLISHED_PREFIX,
};
pub use prior_conflicts::PriorConflicts;
pub use provenance::{
    load_provenance, provenance_dir, save_provenance, value_key, ConflictProvenance, LegacyValues,
};
pub use push_admission::{admit_push, PushAdmission};
pub use queue::{
    land_batch_in_queue, land_submission, land_submission_in_queue, line_edit, rust_support,
    ApprovalShortfall, BatchGates, LandResult, QueueGates, QueuePolicy, QueueRegistry,
    WHOLE_FILE_SUPPORT,
};
pub use relanding::{
    change_origin, copied_from, deleted_paths, trivial_merge, ChangeBase, ChangeOrigin,
};
pub use remote::{copy_closure, Remote, RemoteRegistry};
pub use revset::{eval, parse, query, MapContext, RevExpr, RevsetContext};
pub use stack::{Blocked, StackEntry, StackVerb, Version};
pub use store_check::{check_store, StoreCheck};
pub use tree_files::{
    build_tree, flatten_tree, flatten_values, read_term, read_terms, term_object, TreeFile,
    TreeFiles,
};
pub use workspace::{
    auto_snapshot, checkout, is_dirty, materialize, snapshot, snapshot_workspace, Workspace,
    WorkspaceRegistry,
};
