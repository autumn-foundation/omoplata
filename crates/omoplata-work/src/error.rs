//! Error type for the working-model layer.

/// Errors raised by the operation log and the revset engine.
///
/// Every fallible operation in this crate returns [`WorkError`]; there is no
/// `unwrap`/`expect`/`panic` in non-test code, so a caller can always recover.
#[derive(Debug, thiserror::Error)]
pub enum WorkError {
    /// [`undo`](crate::OpLog::undo) was called but no operation remains to be
    /// undone — every prior operation has already been inverted.
    #[error("nothing to undo: the operation log has no un-undone operation")]
    NothingToUndo,

    /// A revset expression referenced a ref name that does not resolve to a
    /// commit in the current context.
    #[error("unknown ref: {0}")]
    UnknownRef(String),

    /// A revset expression could not be tokenized or parsed.
    #[error("revset parse error: {0}")]
    Parse(String),

    /// The op-log file could not be read or written.
    #[error("operation-log I/O error at {path}: {source}")]
    Io {
        /// The path that was being read or written.
        path: std::path::PathBuf,
        /// The underlying I/O error.
        #[source]
        source: std::io::Error,
    },

    /// A line of the persisted op log could not be decoded as an [`Operation`].
    ///
    /// [`Operation`]: crate::Operation
    #[error("failed to decode operation log entry: {0}")]
    Decode(String),

    /// The object store failed while loading or storing a change's content
    /// during an auto-rebase.
    #[error(transparent)]
    Store(#[from] omoplata_store::StoreError),

    /// The change graph rejected a supersession or revision update during an
    /// auto-rebase (e.g. a public change, or an orphaned/cyclic edge — I6).
    #[error(transparent)]
    Identity(#[from] omoplata_identity::IdentityError),

    /// A commit's stored content could not be interpreted as a text document:
    /// its id was malformed, the object was not a blob, or its bytes were not
    /// valid UTF-8.
    #[error("invalid change content: {0}")]
    Content(String),

    /// A file with recorded conflicts was edited into something whose markers no
    /// longer form blocks, so it is neither resolved nor still conflicted.
    #[error(
        "{path}: conflict markers are incomplete; finish resolving the conflict \
         (remove every marker line of it) or restore its markers"
    )]
    HalfResolved {
        /// Tree-relative path of the file.
        path: String,
    },

    /// [`add`](crate::WorkspaceRegistry::add) was asked to register a workspace
    /// whose name is already taken.
    #[error("a workspace named {0:?} already exists")]
    WorkspaceExists(String),

    /// A workspace name did not resolve to a registered workspace.
    #[error("unknown workspace: {0:?}")]
    UnknownWorkspace(String),

    /// A change ID was unknown or not found in the stack/graph.
    #[error("unknown change: {0}")]
    UnknownChange(String),

    /// [`OpLog::undo_to`](crate::OpLog::undo_to) was given an operation the log
    /// does not have (any more).
    #[error("no operation #{0} in the log")]
    NoSuchOperation(u64),

    /// A submission was not approved and cannot be landed.
    #[error("submission {0} is not approved")]
    SubmissionNotApproved(String),

    /// A submission is approved, but not enough for the queue's approval
    /// policy: too few distinct reviewers, or a named reviewer missing
    /// (ADR-0015).
    #[error("submission {submission} is not approved enough for queue {queue}: {shortfall}")]
    ApprovalPolicyUnmet {
        /// The submission id.
        submission: String,
        /// The queue whose policy is unmet.
        queue: String,
        /// What is missing, in words.
        shortfall: String,
    },

    /// [`ReviewerKeyring::add`](crate::ReviewerKeyring::add) was asked to
    /// trust a key that already speaks for another reviewer (ADR-0018).
    #[error(
        "key {key} is already trusted for reviewer {reviewer:?}; one key speaks for one reviewer"
    )]
    KeyTrustedForOther {
        /// The key.
        key: String,
        /// The reviewer it is already trusted for.
        reviewer: String,
    },

    /// [`add`](crate::QueueRegistry::add) was asked to register a queue whose
    /// name is already taken.
    #[error("a queue named {0:?} already exists")]
    QueueExists(String),

    /// A queue name was not a single ref segment (ADR-0022): it was empty,
    /// `.`/`..`, or contained `/`, `\\`, whitespace or a control character.
    #[error("invalid queue name {0:?}: a queue name is one ref segment with no '/' or whitespace")]
    InvalidQueueName(String),

    /// A queue name did not resolve to a registered queue (and was not the
    /// implicit `trunk`).
    #[error("unknown queue: {0:?}")]
    UnknownQueue(String),

    /// A submission was enqueued into a landing queue it is already waiting
    /// in (ADR-0020, Q2).
    #[error("submission {submission} is already queued in {queue:?} (entry #{seq})")]
    AlreadyQueued {
        /// The submission.
        submission: String,
        /// The queue it is waiting in.
        queue: String,
        /// The existing entry's sequence number.
        seq: u64,
    },

    /// A push would move the tip of a change that belongs to a submission
    /// waiting in a landing queue (ADR-0026, W1). Withdraw the entry first.
    #[error(
        "push refused: change {change} belongs to submission {submission}, waiting in \
         {queue:?} as entry #{seq}; its tip cannot move until it leaves the queue \
         (withdraw it with `omo queue dequeue {submission} --queue {queue}`)"
    )]
    QueuedTipFrozen {
        /// The change whose tip would move.
        change: String,
        /// The waiting submission it belongs to.
        submission: String,
        /// The queue that submission waits in.
        queue: String,
        /// That entry's sequence number.
        seq: u64,
    },

    /// A push carried a different record for a submission that is waiting in
    /// a landing queue (ADR-0026, W6). Withdraw the entry first.
    #[error(
        "push refused: submission {submission} is waiting in {queue:?} as entry #{seq} \
         under a different record; withdraw it with \
         `omo queue dequeue {submission} --queue {queue}` before pushing a new one"
    )]
    QueuedSubmissionChanged {
        /// The submission.
        submission: String,
        /// The queue it waits in.
        queue: String,
        /// That entry's sequence number.
        seq: u64,
    },

    /// A submission was withdrawn from a landing queue it is not waiting in
    /// (ADR-0020).
    #[error("submission {submission} is not queued in {queue:?}")]
    NotQueued {
        /// The submission.
        submission: String,
        /// The queue named.
        queue: String,
    },

    /// A remote with the requested name is already registered (ADR-0010).
    #[error("a remote named {0:?} already exists")]
    RemoteExists(String),

    /// No remote with the requested name is registered (ADR-0010).
    #[error("unknown remote: {0:?}")]
    UnknownRemote(String),

    /// The submission's content carries unresolved conflict values and the
    /// target queue's policy refuses them (ADR-0009).
    #[error(
        "queue {queue:?} refuses to land content carrying {count} unresolved \
         conflict value(s); resolve them first or land into a queue with \
         allow_carried"
    )]
    QueueCarriedRefused {
        /// The refusing queue.
        queue: String,
        /// How many conflict values the content carries.
        count: usize,
    },

    /// The target queue's P9 validator did not pass (ADR-0009).
    #[error("queue {queue:?} validation gate failed: {reason}")]
    QueueValidationFailed {
        /// The refusing queue.
        queue: String,
        /// Why the gate failed.
        reason: String,
    },

    /// Two submissions in a batch overlap (§5.10 Tier-0, ADR-0016): both
    /// changed a common definition (or a whole non-Rust file) on lines whose
    /// edits do not commute, so they cannot batch — land them separately
    /// (they will serialize).
    #[error(
        "submissions {a} and {b} overlap on {} path(s) ({}); overlapping \
         changes serialize — land them separately",
        paths.len(),
        paths.join(", ")
    )]
    BatchOverlap {
        /// One submission of the overlapping pair.
        a: String,
        /// The other submission.
        b: String,
        /// The colliding paths, each `path` or `path (definition)`, with the
        /// first overlapping base line when line edits were compared.
        paths: Vec<String>,
    },

    /// A [`switch`](crate::materialize) would overwrite uncommitted changes in a
    /// workspace's working directory (a dirty working copy). Commit first, or
    /// pass `--force`.
    #[error(
        "workspace {workspace:?} has uncommitted changes (working copy {current} \
         != tip {expected}); commit first or pass --force"
    )]
    DirtyWorkingCopy {
        /// The workspace whose working copy is dirty.
        workspace: String,
        /// The current working-copy snapshot commit id.
        current: String,
        /// The tip the switch was measured against.
        expected: String,
    },
}
